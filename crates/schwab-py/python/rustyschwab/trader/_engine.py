"""The loop shared by every mode: wake the strategy, send what it placed, and
keep its orders, fills and account in step with the venue."""

from __future__ import annotations

import asyncio
import time
from decimal import Decimal
from typing import TYPE_CHECKING, Any, Iterable, Iterator, Mapping, Protocol

from ..errors import SchwabError, SubmissionUnknown
from ._context import OPEN_STATUSES, Context, Event, Fill, Strategy, TrackedOrder, call_hook, call_strategy, log

if TYPE_CHECKING:
    from .._native import Client, PaperBroker


def dec(value: Any) -> Decimal:
    parsed = value if isinstance(value, Decimal) else Decimal(str(value))
    if not parsed.is_finite():
        raise ValueError(f"expected finite decimal, got {value!r}")
    return parsed


class Venue(Protocol):
    """Where orders go and where the account lives."""

    async def submit(self, order: Mapping[str, Any]) -> str | None:
        """Send an order; its broker order ID, or ``None`` if not yet known."""

    async def cancel(self, order_id: str) -> None: ...

    async def sync(self, tc: Context, runner: Runner) -> None:
        """Refresh the account and the open orders' outcomes."""


class Runner:
    """Drives one strategy against one venue."""

    def __init__(self, strategy: Strategy, tc: Context, venue: Venue) -> None:
        self.strategy = strategy
        self.tc = tc
        self.venue = venue
        self.by_order_id: dict[str, TrackedOrder] = {}
        #: Orders sent and not yet finished, by broker order ID.
        self.open: dict[str, TrackedOrder] = {}
        #: Every fill, in time order, for the performance report.
        self.fills: list[Fill] = []
        #: ``(at_ms, equity)`` after every wake.
        self.equity: list[tuple[int, Decimal]] = []
        self._unreported: list[Fill] = []

    async def start(self, *, send: bool = True) -> None:
        """Run ``on_start``. With ``send=False`` what it places waits for the
        first wake, when the venue has a market to accept it against."""
        await call_hook(self.strategy, "on_start", self.tc)
        if send:
            await self.flush()

    async def stop(self) -> None:
        await call_hook(self.strategy, "on_stop", self.tc)
        await self.flush()

    async def wake(self, events: list[Event]) -> bool:
        """Deliver ``events`` (and any fills since the last wake), then send
        what the strategy placed. Whether anything was sent."""
        pending, self._unreported = self._unreported, []
        delivered: list[Event] = [*pending, *events]
        delivered.sort(key=lambda event: event["time"])
        self.tc._ingest(events)
        if delivered:
            await call_strategy(self.strategy, self.tc, delivered)
        return await self.flush()

    async def flush(self) -> bool:
        """Send queued placements and cancels in the order they were made.
        Whether there were any."""
        actions = self.tc._take_actions()
        for action in actions:
            tracked = self.tc.orders[action.tag]
            if action.kind == "cancel":
                await self._cancel(tracked)
            elif tracked.status == "PENDING":
                await self._place(tracked)
        return bool(actions)

    def settle(self, tracked: TrackedOrder, status: str, at_ms: int) -> None:
        """Record an order's status from the venue."""
        tracked.status = status
        tracked.updated_at = at_ms
        if not tracked.is_open and tracked.order_id is not None:
            self.open.pop(tracked.order_id, None)

    async def _place(self, tracked: TrackedOrder) -> None:
        try:
            order_id = await self.venue.submit(tracked.order)
        except SubmissionUnknown as error:
            tracked.status = "UNKNOWN"
            tracked.reason = str(error)
            log.warning("order %s: outcome unknown (%s); reconciling", tracked.tag, error)
            return
        except (SchwabError, ValueError) as error:
            tracked.status = "REJECTED"
            tracked.reason = str(error)
            log.info("order %s rejected: %s", tracked.tag, error)
            return
        tracked.updated_at = self.tc.now
        if order_id is None:
            tracked.status = "UNKNOWN"
            return
        self.bind(tracked, order_id)
        tracked.status = "WORKING"

    async def _cancel(self, tracked: TrackedOrder) -> None:
        if tracked.status == "PENDING":
            tracked.status = "CANCELED"
            tracked.reason = "withdrawn before it was sent"
            return
        if tracked.order_id is None or not tracked.is_open:
            return
        try:
            await self.venue.cancel(tracked.order_id)
        except SchwabError as error:
            log.info("cancel of %s refused: %s", tracked.tag, error)
            return
        if tracked.status == "WORKING":
            tracked.status = "PENDING_CANCEL"

    def bind(self, tracked: TrackedOrder, order_id: str) -> None:
        tracked.order_id = order_id
        self.by_order_id[order_id] = tracked
        self.open[order_id] = tracked

    async def record_fills(self, fills: Iterable[Fill]) -> list[Fill]:
        """Apply new fills to their orders and queue them for the next wake."""
        new = []
        for fill in fills:
            tracked = self.tc.orders.get(fill["tag"])
            if tracked is None:
                continue
            tracked.record_fill(fill)
            if not tracked.is_open and tracked.order_id is not None:
                self.open.pop(tracked.order_id, None)
            self.fills.append(fill)
            self._unreported.append(fill)
            new.append(fill)
            await call_hook(self.strategy, "on_fill", self.tc, fill)
        return new

    def fill_for(
        self, order_id: str, at_ms: int, quantity: Any, price: Any, fee: Any = 0
    ) -> Fill | None:
        tracked = self.by_order_id.get(order_id)
        if tracked is None:
            return None
        return {
            "type": "fill",
            "symbol": tracked.symbol,
            "time": int(at_ms),
            "tag": tracked.tag,
            "order_id": order_id,
            "side": tracked.instruction,
            "quantity": dec(quantity),
            "price": dec(price),
            "fee": dec(fee),
        }

    def mark_equity(self) -> None:
        point = (self.tc.now, self.tc.equity())
        if self.equity and self.equity[-1][0] == point[0]:
            self.equity[-1] = point
        else:
            self.equity.append(point)


class PaperVenue:
    """The SDK's paper venue: backtests and paper trading on live data."""

    def __init__(
        self, broker: PaperBroker, account: str, *, carry_day_orders: bool = False
    ) -> None:
        self.broker = broker
        self.account = account
        self._carry_day_orders = carry_day_orders
        self._carried_day_orders: set[str] = set()
        self._clock_tasks: set[asyncio.Task[None]] = set()

    async def submit(self, order: Mapping[str, Any]) -> str | None:
        payload: Mapping[str, Any] = order
        carry = self._carry_day_orders and order.get("duration") in (None, "DAY")
        if carry:
            # Multi-bar daily/weekly/monthly replays open a new session per bar;
            # carrying DAY orders as GOOD_TILL_CANCEL allows orders placed at
            # bar close to execute against the next bar, after which the
            # backtest loop cancels them via `expire_carried`.
            payload = {**order, "duration": "GOOD_TILL_CANCEL"}
        submitted = await self.broker.place_order(self.account, payload)
        order_id = submitted["order_id"]
        if carry and order_id is not None:
            self._carried_day_orders.add(order_id)
        return order_id

    async def expire_carried(self, due: set[str], runner: Runner) -> None:
        """Cancel carried DAY orders that did not fill during their target bar."""
        for order_id in due:
            self._carried_day_orders.discard(order_id)
            tracked = runner.open.get(order_id)
            if tracked is None or not tracked.is_open:
                continue
            try:
                await self.cancel(order_id)
            except SchwabError as error:
                log.info("expiring carried DAY order %s refused: %s", tracked.tag, error)
                continue
            if tracked.status == "WORKING":
                tracked.status = "PENDING_CANCEL"

    def _schedule_cancel_clock(self) -> None:
        if self.broker.config.get("clock") != "wall":
            return
        latency_ms = int(self.broker.config.get("cancel_latency_ms") or 0)
        delay = max(latency_ms, 0) / 1000.0 + 0.005

        async def advance() -> None:
            try:
                await asyncio.sleep(delay)
                await self.broker.append_live({"kind": "clock"})
            except asyncio.CancelledError:
                raise
            except (SchwabError, RuntimeError):
                pass

        task = asyncio.get_running_loop().create_task(advance(), name="rustyschwab-paper-clock")
        self._clock_tasks.add(task)
        task.add_done_callback(self._clock_tasks.discard)

    async def cancel(self, order_id: str) -> None:
        await self.broker.cancel_order(self.account, order_id)
        self._schedule_cancel_clock()

    async def close(self) -> None:
        tasks = list(self._clock_tasks)
        self._clock_tasks.clear()
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def fills_from(self, runner: Runner, results: Iterable[Mapping[str, Any]]) -> int:
        """Record the fills in event results; how many there were."""
        fills = []
        for result in results:
            for raw in result.get("fills") or ():
                fill = runner.fill_for(
                    str(raw["order_id"]), raw["at_ms"], raw["quantity"], raw["price"], raw["fee"]
                )
                if fill is not None:
                    fills.append(fill)
        await runner.record_fills(fills)
        return len(fills)

    async def sync(self, tc: Context, runner: Runner) -> None:
        snapshot = await self.broker.snapshot(self.account)
        ledger = snapshot["ledger"]
        tc.cash = dec(snapshot["available_cash"])
        tc._ledger_cash = dec(ledger["cash"])
        tc._liquidation_value = None
        tc._liquidation_marks = {}
        tc.positions = {
            symbol: dec(position["quantity"])
            for symbol, position in (ledger.get("positions") or {}).items()
            if dec(position["quantity"]) != 0
        }
        tc.now = max(tc.now, int(snapshot["at_ms"]))
        working = {str(order["order_id"]): order for order in snapshot.get("working_orders") or ()}
        for order_id, tracked in list(runner.open.items()):
            if order_id in working:
                runner.settle(tracked, str(working[order_id]["status"]), tc.now)
            else:
                record = await self.broker.order(self.account, order_id)
                runner.settle(tracked, str(record["status"]), tc.now)


class LiveVenue:
    """A Schwab account, through the SDK's journaled order path."""

    # How long an order Schwab reports FILLED is polled for execution legs it
    # has not published yet before it is settled without them. Timed, not
    # counted, so a burst of account-activity syncs cannot use it up at once.
    _FILL_GRACE_SECONDS = 10.0
    # The most order reads one sync has in flight at once.
    _MAX_CONCURRENT_READS = 8

    def __init__(
        self,
        client: Client,
        account_hash: str,
        *,
        sync_existing_orders: bool = False,
    ) -> None:
        self.client = client
        self.account_hash = account_hash
        self._sync_existing_orders = sync_existing_orders
        self._initialized = False
        self._seen: set[str] = set()
        self._seen_by_order: dict[str, set[str]] = {}
        self._fill_grace: dict[str, float] = {}

    async def submit(self, order: Mapping[str, Any]) -> str | None:
        submitted = await self.client.place_order(self.account_hash, order)
        return submitted["order_id"]

    async def cancel(self, order_id: str) -> None:
        await self.client.cancel_order(self.account_hash, order_id)

    async def _discover_open_orders(self, tc: Context, runner: Runner) -> None:
        from datetime import datetime, timedelta, timezone

        now = datetime.now(timezone.utc)
        orders = await self.client.account_orders(
            self.account_hash,
            {
                "fromEnteredTime": (now - timedelta(days=59)).isoformat(),
                "toEnteredTime": now.isoformat(),
            },
        )
        for order in orders:
            status = str(order.get("status") or "")
            order_id_raw = order.get("orderId")
            if status not in OPEN_STATUSES or order_id_raw is None:
                continue
            order_id = str(order_id_raw)
            if order_id in runner.by_order_id:
                continue
            legs = list(order.get("orderLegCollection") or ())
            if len(legs) != 1:
                continue
            leg = legs[0]
            symbol = str((leg.get("instrument") or {}).get("symbol") or "")
            instruction = str(leg.get("instruction") or "")
            qty = leg.get("quantity")
            if not symbol or not instruction or qty is None:
                continue
            tag = str(order.get("tag") or f"broker-{order_id}")
            if tag in tc.orders:
                continue
            seen_legs = list(self._execution_legs(order_id, order))
            sum_of_seen = sum((dec(leg["quantity"]) for _, leg in seen_legs), Decimal(0))
            reported_filled = dec(order.get("filledQuantity") or 0)
            tracked = TrackedOrder(
                tag=tag,
                symbol=symbol,
                instruction=instruction,
                quantity=dec(qty),
                order=dict(order),
                placed_at=_epoch_ms(order.get("enteredTime")),
                status=status,
                order_id=order_id,
                filled_quantity=max(reported_filled, sum_of_seen),
                updated_at=_epoch_ms(order.get("enteredTime")),
            )
            # Its fills so far are in `filled_quantity`: they happened before
            # this session and are not new to it.
            keys = {key for key, _ in seen_legs}
            self._seen.update(keys)
            if keys:
                self._seen_by_order.setdefault(order_id, set()).update(keys)
            tc.orders[tag] = tracked
            runner.bind(tracked, order_id)

    async def sync(self, tc: Context, runner: Runner) -> None:
        account = await self.client.account(self.account_hash, include_positions=True)
        apply_account(tc, account)
        if not self._initialized:
            # Marked done only once discovery succeeds, so a failed read of
            # the account's orders is tried again on the next sync.
            if self._sync_existing_orders:
                await self._discover_open_orders(tc, runner)
            self._initialized = True
        polled: list[tuple[TrackedOrder, str]] = []
        for tracked in list(tc.orders.values()):
            if not tracked.is_open or tracked.status == "PENDING":
                continue
            if tracked.order_id is None:
                await self._find(tracked, runner)
                if tracked.order_id is None:
                    continue
            polled.append((tracked, tracked.order_id))
        # The reads go out together, so a sync costs about one round trip
        # however many orders are open, and the caller's lock is held that
        # long. They are applied one at a time, in order; one that failed is
        # skipped and its error raised once the others are applied.
        limit = asyncio.Semaphore(self._MAX_CONCURRENT_READS)

        async def read(order_id: str) -> Mapping[str, Any]:
            async with limit:
                return await self.client.order(self.account_hash, order_id)

        reads = await asyncio.gather(
            *(read(order_id) for _, order_id in polled), return_exceptions=True
        )
        failure: Exception | None = None
        for (tracked, order_id), order in zip(polled, reads, strict=True):
            if isinstance(order, BaseException):
                if not isinstance(order, Exception):
                    raise order
                failure = failure or order
                continue
            fills = self._new_fills(runner, order_id, order)
            fills.sort(key=lambda fill: fill["time"])
            await runner.record_fills(fills)
            status = str(order.get("status") or tracked.status)
            reported_filled = (
                dec(order["filledQuantity"])
                if order.get("filledQuantity") is not None
                else Decimal(0)
            )
            # Schwab can report FILLED before orderActivityCollection carries
            # every execution leg. While the legs read so far fall short of
            # the filled quantity, keep polling for up to _FILL_GRACE_SECONDS
            # before settling the order without the rest.
            if status == "FILLED" and reported_filled > tracked.filled_quantity:
                first = self._fill_grace.setdefault(order_id, time.monotonic())
                if time.monotonic() - first < self._FILL_GRACE_SECONDS:
                    continue
            self._fill_grace.pop(order_id, None)
            tracked.reason = order.get("statusDescription") or tracked.reason
            runner.settle(tracked, status, tc.now)
            if not tracked.is_open:
                for key in self._seen_by_order.pop(order_id, ()):
                    self._seen.discard(key)
        if failure is not None:
            raise failure

    async def _find(self, tracked: TrackedOrder, runner: Runner) -> None:
        """Look an order whose ID never came back up by its tag."""
        from datetime import datetime, timedelta, timezone

        placed = datetime.fromtimestamp(tracked.placed_at / 1000, timezone.utc)
        orders = await self.client.account_orders(
            self.account_hash,
            {
                "fromEnteredTime": (placed - timedelta(minutes=5)).isoformat(),
                "toEnteredTime": datetime.now(timezone.utc).isoformat(),
            },
        )
        for order in orders:
            if order.get("tag") == tracked.tag and order.get("orderId") is not None:
                runner.bind(tracked, str(order["orderId"]))
                status = str(order.get("status") or "WORKING")
                # Keep non-open matches working until `sync` fetches their order details and fills.
                tracked.status = status if status in OPEN_STATUSES else "WORKING"
                return

    @staticmethod
    def _execution_legs(
        order_id: str, order: Mapping[str, Any]
    ) -> Iterator[tuple[str, Mapping[str, Any]]]:
        """Each fill leg of `order` with quantity and price, and its key."""
        for index, activity in enumerate(order.get("orderActivityCollection") or ()):
            if activity.get("activityType") != "EXECUTION":
                continue
            if activity.get("executionType", "FILL") != "FILL":
                continue
            base = activity.get("activityId")
            if base is None:
                base = index
            for leg_index, leg in enumerate(activity.get("executionLegs") or ()):
                if leg.get("quantity") is None or leg.get("price") is None:
                    continue
                leg_key = leg.get("legId")
                if leg_key is None:
                    leg_key = leg_index
                yield f"{order_id}:{base}:{leg_key}", leg

    def _new_fills(self, runner: Runner, order_id: str, order: Mapping[str, Any]) -> list[Fill]:
        out = []
        for key, leg in self._execution_legs(order_id, order):
            if key in self._seen:
                continue
            self._seen.add(key)
            self._seen_by_order.setdefault(order_id, set()).add(key)
            fill = runner.fill_for(
                order_id, _epoch_ms(leg.get("time")), leg["quantity"], leg["price"]
            )
            if fill is not None:
                out.append(fill)
        return out


from .._time import epoch_ms as _shared_epoch_ms


def _epoch_ms(value: Any) -> int:
    return _shared_epoch_ms(value, default_now=True)


def apply_account(tc: Context, account: Mapping[str, Any]) -> None:
    """Cash and positions from Schwab's account JSON.

    Spendable cash is ``cashAvailableForTrading`` for a cash account and
    ``availableFunds`` for margin; positions net long against short.
    """
    securities = account.get("securitiesAccount") or account
    balances = securities.get("currentBalances") or {}
    margin = securities.get("type") == "MARGIN"
    names = (
        ("availableFunds", "cashAvailableForTrading")
        if margin
        else (
            "cashAvailableForTrading",
            "availableFunds",
        )
    )
    for name in names:
        if balances.get(name) is not None:
            tc.cash = dec(balances[name])
            break
    cash_fields = ("cashBalance", "marginBalance", "shortBalance")
    if any(balances.get(name) is not None for name in cash_fields):
        tc._ledger_cash = sum(
            (dec(balances[name]) for name in cash_fields if balances.get(name) is not None),
            Decimal(0),
        )
    positions: dict[str, Decimal] = {}
    for position in securities.get("positions") or ():
        instrument = position.get("instrument") or {}
        symbol = instrument.get("symbol")
        if not symbol:
            continue
        sym = str(symbol)
        raw_mult = instrument.get("multiplier")
        if raw_mult is not None and dec(raw_mult) > 0:
            mult = dec(raw_mult)
        elif instrument.get("assetType") == "OPTION":
            mult = Decimal(100)
        else:
            mult = Decimal(1)
        tc._multipliers[sym] = mult
        quantity = dec(position.get("longQuantity") or 0) - dec(position.get("shortQuantity") or 0)
        if quantity:
            positions[sym] = positions.get(sym, Decimal(0)) + quantity
        # The account's valuation marks a position the strategy gets no
        # market data for, and is refreshed on every sync; a symbol marked by
        # a candle or trade keeps that fresher price.
        if (
            position.get("marketValue") is not None
            and quantity
            and sym not in tc._market_marked
        ):
            tc._marks[sym] = abs(dec(position["marketValue"]) / (quantity * mult))
    if balances.get("liquidationValue") is not None:
        tc._liquidation_value = dec(balances["liquidationValue"])
        tc._liquidation_marks = dict(tc._marks)
    else:
        tc._liquidation_value = None
        tc._liquidation_marks = {}
    tc.positions = positions
