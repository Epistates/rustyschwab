"""The strategy runner on live data: paper sessions fill against streamed
quotes, live sessions send real orders and read their fills, and the
recorder writes the stream into the cache."""

from __future__ import annotations

import asyncio
import time
from datetime import datetime, timedelta, timezone
from decimal import Decimal
from pathlib import Path
from typing import Any, Callable

import pytest
from conftest import ACCOUNT_HASH, MockSchwab, Reply
from test_stream import Streamer, advertise, streamer  # noqa: F401  (fixture)

import rustyschwab
from rustyschwab import HistoryStore, orders
from rustyschwab.trader import Context, Event, Simulation, Trader

ACCOUNT_PATH = f"/trader/v1/accounts/{ACCOUNT_HASH}"


def now_ms() -> int:
    return int(time.time() * 1000)


def hours_around_now() -> dict[str, Any]:
    """An equity session that opened an hour ago and closes in an hour."""
    now = datetime.now(timezone.utc)
    stamp = lambda moment: moment.isoformat(timespec="seconds")  # noqa: E731
    return {
        "equity": {
            "EQ": {
                "date": now.date().isoformat(),
                "marketType": "EQUITY",
                "product": "EQ",
                "isOpen": True,
                "sessionHours": {
                    "regularMarket": [
                        {
                            "start": stamp(now - timedelta(hours=1)),
                            "end": stamp(now + timedelta(hours=1)),
                        }
                    ]
                },
            }
        }
    }


def quote(bid: float, ask: float, size: int = 500) -> dict[str, Any]:
    return {
        "data": [
            {
                "service": "LEVELONE_EQUITIES",
                "command": "SUBS",
                "timestamp": now_ms(),
                "content": [
                    {"key": "AAPL", "1": bid, "2": ask, "4": size, "5": size, "34": now_ms()}
                ],
            }
        ]
    }


def candle(close: float) -> dict[str, Any]:
    minute = now_ms() // 60_000 * 60_000 - 60_000
    return {
        "data": [
            {
                "service": "CHART_EQUITY",
                "command": "SUBS",
                "timestamp": now_ms(),
                "content": [
                    {
                        "key": "AAPL",
                        "seq": 1,
                        "1": 1,
                        "2": close,
                        "3": close + 0.1,
                        "4": close - 0.1,
                        "5": close,
                        "6": 1000,
                        "7": minute,
                        "8": minute // 86_400_000,
                    }
                ],
            }
        ]
    }


async def until(check: Callable[[], bool], timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while not check():
        if time.monotonic() > deadline:
            raise AssertionError("condition not met in time")
        await asyncio.sleep(0.05)


class BuyOnFirstCandle:
    def __init__(self) -> None:
        self.events: list[Event] = []

    def __call__(self, tc: Context, events: list[Event]) -> None:
        self.events.extend(events)
        if any(e["type"] == "candle" for e in events) and "buy" not in tc.orders:
            tc.order(orders.equity_buy_market("AAPL", 5, tag="buy"))


async def test_a_paper_session_fills_against_streamed_quotes(
    client: rustyschwab.Client, server: MockSchwab, streamer: Streamer, tmp_path: Path
) -> None:
    advertise(server, streamer.url)
    server.on("GET", "/marketdata/v1/markets", hours_around_now())
    hour = now_ms() // 60_000 * 60_000 - 3_600_000
    warm = [
        {
            "datetime": hour - i * 60_000,
            "open": 189.0,
            "high": 189.2,
            "low": 188.9,
            "close": 189.1,
            "volume": 100,
        }
        for i in (2, 1, 0)
    ]
    server.on(
        "GET", "/marketdata/v1/pricehistory", {"symbol": "AAPL", "empty": False, "candles": warm}
    )
    strategy = BuyOnFirstCandle()
    session = Trader(client, cache=tmp_path / "history.sqlite3").paper(
        strategy,
        ["AAPL"],
        cash=10_000,
        warmup_days=1,
        simulation=Simulation(regular_hours_only=False),
    )
    task = asyncio.create_task(session.run())
    await until(lambda: len(streamer.sent("ADD")) + len(streamer.sent("SUBS")) >= 2)
    await asyncio.sleep(0.3)  # the venue's session opens from the calendar
    # The warm-up bars are history, not events: the strategy has not run.
    assert session.tc is not None and len(session.tc.candles["AAPL"]) == 3
    assert strategy.events == []

    await streamer.push(quote(189.50, 189.52))
    await streamer.push(candle(189.51))
    await until(lambda: session.tc is not None and "buy" in session.tc.orders)
    await asyncio.sleep(0.35)  # past the venue's execution latency
    await streamer.push(quote(189.54, 189.56))
    await until(lambda: session.tc is not None and session.tc.orders["buy"].status == "FILLED")
    page = session.snapshot().to_html(tmp_path / "live.html", refresh_seconds=5).read_text()
    assert 'http-equiv="refresh" content="5"' in page

    session.stop()
    result = await asyncio.wait_for(task, 10)
    assert len(result.candles["AAPL"]) == 4
    assert result.mode == "paper"
    (fill,) = result.fills
    assert fill["quantity"] == 5 and str(fill["price"]) == "189.56"
    assert result.orders["buy"].fills == [fill]
    assert result.stats["trades"]["round_trips"] == 0
    assert "Paper AAPL" in result.report()


async def test_a_live_session_sends_orders_and_reads_their_fills(
    client: rustyschwab.Client, server: MockSchwab, streamer: Streamer, tmp_path: Path
) -> None:
    advertise(server, streamer.url)
    server.on(
        "GET",
        ACCOUNT_PATH,
        {
            "securitiesAccount": {
                "type": "CASH",
                "accountNumber": "123",
                "currentBalances": {"cashAvailableForTrading": 5000, "cashBalance": 5000},
                "positions": [],
            }
        },
    )
    server.on(
        "POST",
        f"{ACCOUNT_PATH}/orders",
        status=201,
        headers={"Location": f"{server.url}{ACCOUNT_PATH}/orders/777"},
    )
    filled_at = datetime.now(timezone.utc).isoformat()
    server.on(
        "GET",
        f"{ACCOUNT_PATH}/orders/777",
        {
            "orderId": 777,
            "status": "FILLED",
            "filledQuantity": 5,
            "orderLegCollection": [
                {"instruction": "BUY", "quantity": 5, "instrument": {"symbol": "AAPL"}}
            ],
            "orderActivityCollection": [
                {
                    "activityType": "EXECUTION",
                    "executionType": "FILL",
                    "activityId": 1,
                    "executionLegs": [{"quantity": 5, "price": 190.01, "time": filled_at}],
                }
            ],
        },
    )
    strategy = BuyOnFirstCandle()
    session = Trader(client, cache=tmp_path / "history.sqlite3").live(
        strategy, ["AAPL"], account_hash=ACCOUNT_HASH, poll_seconds=0.2
    )
    task = asyncio.create_task(session.run())
    await until(lambda: len(streamer.sent("ADD")) + len(streamer.sent("SUBS")) >= 2)
    await streamer.push(candle(190.0))
    await until(lambda: session.tc is not None and session.tc.orders.get("buy") is not None)
    await until(lambda: session.tc is not None and session.tc.orders["buy"].status == "FILLED")

    session.stop()
    result = await asyncio.wait_for(task, 10)
    (fill,) = result.fills
    assert str(fill["price"]) == "190.01" and fill["order_id"] == "777"
    (sent,) = server.calls("POST", f"{ACCOUNT_PATH}/orders")
    assert sent.json()["tag"] == "buy"
    services = {r["service"] for r in streamer.requests}
    assert "ACCT_ACTIVITY" in services


async def test_the_recorder_writes_quotes_and_candles(
    client: rustyschwab.Client, server: MockSchwab, streamer: Streamer, tmp_path: Path
) -> None:
    advertise(server, streamer.url)
    trader = Trader(client, cache=tmp_path / "history.sqlite3")
    task = asyncio.create_task(trader.record(["AAPL"], market_hours=False))
    await until(lambda: len(streamer.sent("ADD")) + len(streamer.sent("SUBS")) >= 2)
    await streamer.push(quote(10.0, 10.01))
    await streamer.push(candle(10.0))
    store: HistoryStore = await trader.store()
    start, end = now_ms() - 3_600_000, now_ms() + 60_000
    for _ in range(100):
        recorded = await store.recorded("LEVELONE_EQUITIES", ["AAPL"], start, end)
        candles = await store.candles("AAPL", start, end)
        if recorded and candles:
            break
        await asyncio.sleep(0.05)
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)
    assert recorded[0]["payload"]["bidPrice"] == 10.0
    assert candles[0]["close"] == 10.0


async def test_live_session_waits_grace_polls_for_delayed_order_activity(
    client: rustyschwab.Client, server: MockSchwab, streamer: Streamer, tmp_path: Path
) -> None:
    advertise(server, streamer.url)
    server.on("GET", "/marketdata/v1/markets", hours_around_now())
    server.on(
        "GET",
        ACCOUNT_PATH,
        {
            "securitiesAccount": {
                "type": "CASH",
                "accountNumber": "123",
                "currentBalances": {"cashAvailableForTrading": 5000, "cashBalance": 5000},
                "positions": [],
            }
        },
    )
    server.on(
        "POST",
        f"{ACCOUNT_PATH}/orders",
        status=201,
        headers={"Location": f"{server.url}{ACCOUNT_PATH}/orders/778"},
    )
    filled_at = datetime.now(timezone.utc).isoformat()
    polls = 0

    def delayed_order(_request: Any) -> Reply:
        nonlocal polls
        polls += 1
        activities = (
            []
            if polls == 1
            else [
                {
                    "activityType": "EXECUTION",
                    "executionType": "FILL",
                    "activityId": 9,
                    "executionLegs": [{"quantity": 5, "price": 191.25, "time": filled_at}],
                }
            ]
        )
        return Reply(
            body={
                "orderId": 778,
                "status": "FILLED",
                "filledQuantity": 5,
                "orderLegCollection": [
                    {"instruction": "BUY", "quantity": 5, "instrument": {"symbol": "AAPL"}}
                ],
                "orderActivityCollection": activities,
            }
        )

    # First poll sees FILLED without orderActivityCollection; second poll carries the execution leg.
    server.on_call("GET", f"{ACCOUNT_PATH}/orders/778", delayed_order)
    strategy = BuyOnFirstCandle()
    session = Trader(client, cache=tmp_path / "history.sqlite3").live(
        strategy, ["AAPL"], account_hash=ACCOUNT_HASH, poll_seconds=0.1
    )
    task = asyncio.create_task(session.run())
    await until(lambda: len(streamer.sent("ADD")) + len(streamer.sent("SUBS")) >= 2)
    await streamer.push(candle(191.0))
    await until(lambda: session.tc is not None and session.tc.orders.get("buy") is not None)
    await until(lambda: session.tc is not None and session.tc.orders["buy"].status == "FILLED")

    session.stop()
    result = await asyncio.wait_for(task, 10)
    (fill,) = result.fills
    assert str(fill["price"]) == "191.25" and fill["order_id"] == "778"


def test_quote_feed_ignores_non_bbo_deltas_and_stamps_quote_time() -> None:
    from rustyschwab.trader._session import _QuoteFeed

    feed = _QuoteFeed(Decimal(1))
    first = feed.update(
        "AAPL",
        1_700_000_000_500,
        {
            "bidPrice": 190.0,
            "askPrice": 190.1,
            "bidSize": 10,
            "askSize": 5,
            "quoteTime": 1_700_000_000_123,
        },
    )
    assert first is not None
    assert first["source_at_ms"] == 1_700_000_000_123

    # Volume-only delta does not re-emit the unchanged quote or advance its timestamp.
    assert feed.update("AAPL", 1_700_000_009_999, {"totalVolume": 99_999}) is None
    # Identical BBO values do not re-emit either.
    assert feed.update("AAPL", 1_700_000_010_000, {"bidPrice": 190.0}) is None
    # Changed BBO emits with the new quoteTime.
    changed = feed.update(
        "AAPL",
        1_700_000_020_500,
        {"bidPrice": 190.05, "quoteTime": 1_700_000_020_100},
    )
    assert changed is not None
    assert changed["bid"] == "190.05"
    assert changed["source_at_ms"] == 1_700_000_020_100


async def test_session_run_and_record_reject_naive_until(
    client: rustyschwab.Client, tmp_path: Path
) -> None:
    naive = datetime(2026, 12, 14, 15, 0)
    trader = Trader(client, cache=tmp_path / "h.sqlite3")
    session = trader.paper(BuyOnFirstCandle(), ["AAPL"])
    with pytest.raises(ValueError, match="timezone-aware"):
        await session.run(until=naive)
    with pytest.raises(ValueError, match="timezone-aware"):
        await trader.record(["AAPL"], until=naive)


async def test_session_run_cleans_up_temp_dir_on_setup_failure(
    client: rustyschwab.Client, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    import tempfile

    created: list[Path] = []
    real_mkdtemp = tempfile.mkdtemp

    def tracking_mkdtemp(*args: Any, **kwargs: Any) -> str:
        path = Path(real_mkdtemp(*args, dir=tmp_path, **kwargs))
        created.append(path)
        return str(path)

    monkeypatch.setattr(tempfile, "mkdtemp", tracking_mkdtemp)
    trader = Trader(client, cache=tmp_path / "h.sqlite3")
    # Invalid fee causes PaperBroker.open to fail during setup.
    session = trader.paper(
        BuyOnFirstCandle(),
        ["AAPL"],
        simulation=Simulation(fee_bps="-1"),
    )
    with pytest.raises(Exception):
        await session.run()
    assert len(created) == 1
    assert not created[0].exists()


def test_quote_feed_guards_zero_quote_time() -> None:
    from rustyschwab.trader._session import _QuoteFeed

    feed = _QuoteFeed(Decimal(1))
    quote_msg = feed.update(
        "AAPL",
        1_700_000_000_500,
        {"bidPrice": 100.0, "askPrice": 100.1, "bidSize": 5, "askSize": 5, "quoteTime": 0},
    )
    assert quote_msg is not None
    assert quote_msg["source_at_ms"] == 1_700_000_000_500


async def test_session_handle_state_gap_clears_quote_cache_and_disconnects_paper(
    client: rustyschwab.Client, tmp_path: Path
) -> None:
    from rustyschwab.trader._context import Context
    from rustyschwab.trader._engine import PaperVenue, Runner
    from rustyschwab.trader._session import _QuoteFeed

    sent_events: list[dict[str, Any]] = []

    class FakeBroker:
        config = {"clock": "replay"}

        async def append_live(self, event: dict[str, Any]) -> dict[str, Any]:
            sent_events.append(event)
            return {"fills": []}

    session = Trader(client, cache=tmp_path / "gap.sqlite3").paper(BuyOnFirstCandle(), ["AAPL"])
    tc = Context("paper", ("AAPL",), Decimal(1000))
    venue = PaperVenue(FakeBroker(), "paper-strategy")  # type: ignore[arg-type]
    runner = Runner(BuyOnFirstCandle(), tc, venue)
    feed = _QuoteFeed(Decimal(1))
    feed.update("AAPL", 1_700_000_000_500, {"bidPrice": 100.0, "askPrice": 100.1, "bidSize": 5, "askSize": 5})
    assert "AAPL" in feed.book
    lock = asyncio.Lock()

    await session._handle(
        {"type": "state", "ready": True, "generation": 1, "lost_messages": 0},
        tc, runner, venue, venue.broker, feed, lock,  # type: ignore[arg-type]
    )
    assert "AAPL" in feed.book and sent_events == []

    await session._handle(
        {"type": "state", "ready": True, "generation": 2, "lost_messages": 3},
        tc, runner, venue, venue.broker, feed, lock,  # type: ignore[arg-type]
    )
    assert feed.book == {}
    assert sent_events == [{"kind": "disconnect"}]


async def test_paper_venue_cancel_schedules_clock_in_wall_mode() -> None:
    from rustyschwab.trader._engine import PaperVenue

    events: list[dict[str, Any]] = []

    class FakeBroker:
        config = {"clock": "wall", "cancel_latency_ms": 10}

        async def cancel_order(self, _account: str, _order_id: str) -> None:
            return None

        async def append_live(self, event: dict[str, Any]) -> dict[str, Any]:
            events.append(event)
            return {"fills": []}

    venue = PaperVenue(FakeBroker(), "paper-test")  # type: ignore[arg-type]
    await venue.cancel("1")
    await asyncio.sleep(0.05)
    assert events == [{"kind": "clock"}]
    await venue.close()
