"""How the live venue reads orders and fills from Schwab: orders already
working when a session starts, fills Schwab publishes late, and an account
read that fails."""

from __future__ import annotations

from decimal import Decimal
from typing import Any

import pytest

from rustyschwab.errors import SchwabError
from rustyschwab.trader._context import Context
from rustyschwab.trader._engine import LiveVenue, Runner, apply_account


def leg(activity_id: int, quantity: int, price: str = "10") -> dict[str, Any]:
    return {
        "activityType": "EXECUTION",
        "executionType": "FILL",
        "activityId": activity_id,
        "executionLegs": [
            {"quantity": quantity, "price": price, "time": "2026-12-14T14:01:00+0000"}
        ],
    }


def order(status: str, filled: int, legs: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "orderId": 111,
        "status": status,
        "tag": "mine",
        "enteredTime": "2026-12-14T14:00:00+0000",
        "filledQuantity": filled,
        "orderLegCollection": [
            {"instruction": "BUY", "quantity": 100, "instrument": {"symbol": "AAPL"}}
        ],
        "orderActivityCollection": legs,
    }


class FakeClient:
    def __init__(self, current: dict[str, Any]) -> None:
        self.current = current
        self.list_failures = 0

    async def account(self, _hash: str, include_positions: bool = True) -> dict[str, Any]:
        return {"securitiesAccount": {"positions": [], "currentBalances": {"cashBalance": 0}}}

    async def account_orders(self, _hash: str, _params: Any) -> list[dict[str, Any]]:
        if self.list_failures:
            self.list_failures -= 1
            raise SchwabError("orders unavailable")
        return [self.current]

    async def order(self, _hash: str, _order_id: str) -> dict[str, Any]:
        return self.current


class Strategy:
    pass


def session(client: FakeClient) -> tuple[Context, LiveVenue, Runner]:
    tc = Context("live", ("AAPL",), Decimal(0))
    venue = LiveVenue(client, "h", sync_existing_orders=True)  # type: ignore[arg-type]
    return tc, venue, Runner(Strategy(), tc, venue)  # type: ignore[arg-type]


async def test_an_order_partly_filled_before_the_session_is_not_filled_again() -> None:
    client = FakeClient(order("WORKING", 50, [leg(9, 50)]))
    tc, venue, runner = session(client)
    await venue.sync(tc, runner)
    tracked = tc.orders["mine"]
    assert tracked.filled_quantity == 50 and tracked.remaining == 50
    assert runner.fills == []
    # Its next fill is new.
    client.current = order("FILLED", 100, [leg(9, 50), leg(10, 50, "11")])
    await venue.sync(tc, runner)
    (fill,) = runner.fills
    assert str(fill["price"]) == "11"
    assert tracked.filled_quantity == 100 and tracked.status == "FILLED"


async def test_a_filled_order_waits_for_legs_it_does_not_have_yet() -> None:
    client = FakeClient(order("WORKING", 0, []))
    tc, venue, runner = session(client)
    await venue.sync(tc, runner)
    # FILLED for 100 with one leg of 50 published so far: not settled yet.
    client.current = order("FILLED", 100, [leg(9, 50)])
    await venue.sync(tc, runner)
    tracked = tc.orders["mine"]
    assert tracked.is_open and tracked.filled_quantity == 50
    client.current = order("FILLED", 100, [leg(9, 50), leg(10, 50)])
    await venue.sync(tc, runner)
    assert tracked.status == "FILLED" and tracked.filled_quantity == 100
    assert len(runner.fills) == 2


async def test_a_failed_read_of_open_orders_is_tried_again() -> None:
    client = FakeClient(order("WORKING", 0, []))
    client.list_failures = 1
    tc, venue, runner = session(client)
    with pytest.raises(SchwabError):
        await venue.sync(tc, runner)
    assert "mine" not in tc.orders
    await venue.sync(tc, runner)
    assert "mine" in tc.orders


def test_the_account_marks_only_what_market_data_does_not() -> None:
    tc = Context("live", ("AAPL",), Decimal(0))
    tc._ingest([{"type": "quote", "symbol": "AAPL", "last": 200}])
    account = {
        "securitiesAccount": {
            "currentBalances": {"cashBalance": 0},
            "positions": [
                {"instrument": {"symbol": "AAPL"}, "longQuantity": 10, "marketValue": 1900},
                {"instrument": {"symbol": "MSFT"}, "longQuantity": 2, "marketValue": 800},
            ],
        }
    }
    apply_account(tc, account)
    assert tc._marks == {"AAPL": Decimal(200), "MSFT": Decimal(400)}
    account["securitiesAccount"]["positions"][1]["marketValue"] = 820  # type: ignore[index]
    apply_account(tc, account)
    assert tc._marks["MSFT"] == Decimal(410)


class ManyOrders(FakeClient):
    """Three working orders whose reads wait for one another, the second of
    which fails."""

    def __init__(self) -> None:
        super().__init__(order("WORKING", 0, []))
        self.in_flight = 0
        self.most_in_flight = 0
        self.orders = []
        for n in (1, 2, 3):
            o = order("WORKING", 0, [])
            o["orderId"], o["tag"] = n, f"t{n}"
            self.orders.append(o)

    async def account_orders(self, _hash: str, _params: Any) -> list[dict[str, Any]]:
        return self.orders

    async def order(self, _hash: str, order_id: str) -> dict[str, Any]:
        import asyncio

        self.in_flight += 1
        self.most_in_flight = max(self.most_in_flight, self.in_flight)
        await asyncio.sleep(0.01)
        self.in_flight -= 1
        if order_id == "2":
            raise SchwabError("order unavailable")
        o = dict(self.orders[int(order_id) - 1])
        o["status"] = "CANCELED"
        return o


async def test_open_orders_are_read_together_and_one_failure_does_not_stop_the_rest() -> None:
    client = ManyOrders()
    tc, venue, runner = session(client)
    with pytest.raises(SchwabError, match="order unavailable"):
        await venue.sync(tc, runner)
    assert client.most_in_flight == 3
    assert tc.orders["t1"].status == "CANCELED"
    assert tc.orders["t2"].status == "WORKING"
    assert tc.orders["t3"].status == "CANCELED"


def test_option_contract_multiplier_applied_in_equity() -> None:
    tc = Context("live", ("AAPL  261218C00200000",), Decimal(0))
    account = {
        "securitiesAccount": {
            "currentBalances": {"cashBalance": 1000},
            "positions": [
                {
                    "instrument": {"symbol": "AAPL  261218C00200000", "assetType": "OPTION"},
                    "longQuantity": 2,
                    "marketValue": 1000,  # 2 * $5.00 * 100
                },
                {
                    "instrument": {
                        "symbol": "MINI  261218C00200000",
                        "assetType": "OPTION",
                        "multiplier": 10,
                    },
                    "longQuantity": 3,
                    "marketValue": 60,  # 3 * $2.00 * 10
                },
            ],
        }
    }
    apply_account(tc, account)
    assert tc._marks["AAPL  261218C00200000"] == Decimal(5)
    assert tc._marks["MINI  261218C00200000"] == Decimal(2)
    assert tc.equity() == Decimal(2060)

    # Live quote updates preserve the contract multiplier instead of undervaluing by 100x.
    tc._ingest([{"type": "quote", "symbol": "AAPL  261218C00200000", "last": 6.5}])
    assert tc.equity() == Decimal(2360)


async def test_cancelled_error_is_immediately_reraised_by_sync() -> None:
    import asyncio

    class CancellingClient(FakeClient):
        async def order(self, _hash: str, _order_id: str) -> dict[str, Any]:
            raise asyncio.CancelledError()

    client = CancellingClient(order("WORKING", 0, []))
    tc, venue, runner = session(client)
    with pytest.raises(asyncio.CancelledError):
        await venue.sync(tc, runner)


async def test_discover_open_orders_uses_max_of_reported_and_seen_fills() -> None:
    # Reported filledQuantity lags behind the execution legs already present.
    client = FakeClient(order("WORKING", 20, [leg(1, 20), leg(2, 30)]))
    tc, venue, runner = session(client)
    await venue.sync(tc, runner)
    assert tc.orders["mine"].filled_quantity == Decimal(50)


async def test_settled_seen_keys_are_evicted_after_fill_grace() -> None:
    client = FakeClient(order("WORKING", 0, []))
    tc, venue, runner = session(client)
    await venue.sync(tc, runner)
    client.current = order("FILLED", 100, [leg(9, 100)])
    await venue.sync(tc, runner)
    assert tc.orders["mine"].status == "FILLED"
    assert venue._seen == set()
    assert venue._seen_by_order == {}


def test_execution_legs_prefer_leg_id_over_list_index() -> None:
    sample = {
        "orderActivityCollection": [
            {
                "activityType": "EXECUTION",
                "executionType": "FILL",
                "activityId": 42,
                "executionLegs": [
                    {"legId": 0, "quantity": 5, "price": "10"},
                    {"legId": 7, "quantity": 5, "price": "11"},
                    {"quantity": 1, "price": "12"},
                ],
            }
        ]
    }
    keys = [k for k, _ in LiveVenue._execution_legs("99", sample)]
    assert keys == ["99:42:0", "99:42:7", "99:42:2"]


def test_context_order_deep_copies_nested_payload() -> None:
    tc = Context("live", ("AAPL",), Decimal(1000))
    payload: dict[str, Any] = {
        "orderType": "LIMIT",
        "orderLegCollection": [
            {"instruction": "BUY", "quantity": 1, "instrument": {"symbol": "AAPL"}}
        ],
    }
    tag = tc.order(payload)
    payload["orderLegCollection"][0]["quantity"] = 999
    assert tc.orders[tag].order["orderLegCollection"][0]["quantity"] == 1


async def test_runner_place_marks_reconciliation_required_as_rejected_and_unknown_as_unknown() -> None:
    from rustyschwab.errors import ReconciliationRequired, SubmissionUnknown

    class FailingVenue:
        def __init__(self, err: Exception) -> None:
            self.err = err

        async def submit(self, _order: Any) -> str | None:
            raise self.err

        async def cancel(self, _order_id: str) -> None:
            return None

        async def sync(self, _tc: Context, _runner: Runner) -> None:
            return None

    tc = Context("live", ("AAPL",), Decimal(1000))
    runner_rec = Runner(Strategy(), tc, FailingVenue(ReconciliationRequired("resolve first")))  # type: ignore[arg-type]
    tag_rec = tc.order(
        {
            "orderType": "MARKET",
            "orderLegCollection": [
                {"instruction": "BUY", "quantity": 1, "instrument": {"symbol": "AAPL"}}
            ],
        }
    )
    await runner_rec.flush()
    assert tc.orders[tag_rec].status == "REJECTED"

    runner_unk = Runner(Strategy(), tc, FailingVenue(SubmissionUnknown("lost ack")))  # type: ignore[arg-type]
    tag_unk = tc.order(
        {
            "orderType": "MARKET",
            "orderLegCollection": [
                {"instruction": "BUY", "quantity": 1, "instrument": {"symbol": "AAPL"}}
            ],
        }
    )
    await runner_unk.flush()
    assert tc.orders[tag_unk].status == "UNKNOWN"


async def test_live_venue_find_keeps_terminal_order_working_until_fills_fetched() -> None:
    client = FakeClient(order("FILLED", 100, [leg(9, 100, "15.50")]))
    tc, venue, runner = session(client)
    venue._initialized = True
    tag = tc.order(
        {
            "tag": "mine",
            "orderType": "MARKET",
            "orderLegCollection": [
                {"instruction": "BUY", "quantity": 100, "instrument": {"symbol": "AAPL"}}
            ],
        }
    )
    tracked = tc.orders[tag]
    tracked.status = "UNKNOWN"
    tracked.placed_at = 1_797_256_800_000
    await venue.sync(tc, runner)
    assert tracked.order_id == "111"
    assert tracked.status == "FILLED"
    assert tracked.filled_quantity == Decimal(100)
    assert len(runner.fills) == 1


def test_apply_account_live_equity_uses_liquidation_value_and_balance_sum() -> None:
    tc = Context("live", ("AAPL",), Decimal(0))
    apply_account(
        tc,
        {
            "securitiesAccount": {
                "type": "MARGIN",
                "currentBalances": {
                    "cashBalance": 1000,
                    "marginBalance": -200,
                    "shortBalance": 500,
                    "availableFunds": 800,
                },
                "positions": [
                    {"instrument": {"symbol": "AAPL"}, "longQuantity": 10, "marketValue": 1000}
                ],
            }
        },
    )
    assert tc._ledger_cash == Decimal(1300)
    assert tc.equity() == Decimal(2300)

    apply_account(
        tc,
        {
            "securitiesAccount": {
                "type": "MARGIN",
                "currentBalances": {
                    "liquidationValue": 5000,
                    "cashBalance": 1000,
                    "availableFunds": 800,
                },
                "positions": [
                    {"instrument": {"symbol": "AAPL"}, "longQuantity": 10, "marketValue": 1000}
                ],
            }
        },
    )
    assert tc.equity() == Decimal(5000)
    tc._ingest([{"type": "quote", "symbol": "AAPL", "last": 105}])
    assert tc.equity() == Decimal(5050)


def test_dec_rejects_non_finite_and_execution_legs_handle_null_activity_id() -> None:
    from rustyschwab.trader._engine import dec

    for bad in ("NaN", "Infinity", "-Infinity", float("nan"), Decimal("NaN")):
        with pytest.raises(ValueError, match="finite"):
            dec(bad)

    sample = {
        "orderActivityCollection": [
            {
                "activityType": "EXECUTION",
                "executionType": "FILL",
                "activityId": None,
                "executionLegs": [{"quantity": 2, "price": "10"}],
            },
            {
                "activityType": "EXECUTION",
                "executionType": "FILL",
                "activityId": None,
                "executionLegs": [{"quantity": 3, "price": "11"}],
            },
        ]
    }
    keys = [k for k, _ in LiveVenue._execution_legs("99", sample)]
    assert keys == ["99:0:0", "99:1:0"]


def test_context_cancel_withdraws_pending_order_immediately() -> None:
    tc = Context("live", ("AAPL",), Decimal(1000))
    tag = tc.order(
        {
            "orderType": "LIMIT",
            "orderLegCollection": [
                {"instruction": "BUY", "quantity": 5, "instrument": {"symbol": "AAPL"}}
            ],
        }
    )
    assert tc.orders[tag].status == "PENDING"
    assert tc.cancel(tag) is True
    assert tc.orders[tag].status == "CANCELED"
    assert tc.cancel(tag) is False
    assert tc._take_actions() == []
