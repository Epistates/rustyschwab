"""Internal timestamp parsing and conversion helpers shared across subpackages."""

from __future__ import annotations

import math
import re
from datetime import date, datetime, timedelta, timezone
from typing import Any

_EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
_COMPACT_OFFSET = re.compile(r"^(.+[T ][0-9:.]+)([+-]\d{2})(\d{2})$")
_FRACTION = re.compile(r"([T ][0-9]{2}:[0-9]{2}:[0-9]{2})\.(\d+)")


def _normalize_fraction(match: re.Match[str]) -> str:
    prefix, frac = match.groups()
    return f"{prefix}.{frac[:6].ljust(6, '0')}"


def parse_iso(text: object, *, assume_utc: bool = True) -> datetime | None:
    """Parse an ISO-8601 timestamp string into a timezone-aware ``datetime``."""
    if not isinstance(text, str):
        return None
    raw = text.strip()
    if not raw:
        return None
    if raw.endswith(("Z", "z")):
        normalized = raw[:-1] + "+00:00"
    else:
        normalized = _COMPACT_OFFSET.sub(r"\1\2:\3", raw)
    normalized = _FRACTION.sub(_normalize_fraction, normalized)
    try:
        moment = datetime.fromisoformat(normalized)
    except ValueError:
        return None
    if moment.tzinfo is None:
        if not assume_utc:
            return None
        moment = moment.replace(tzinfo=timezone.utc)
    return moment


def _epoch_delta_ms(moment: datetime) -> int:
    return (moment.astimezone(timezone.utc) - _EPOCH) // timedelta(milliseconds=1)


def epoch_ms(value: datetime | date | int | float | str | None, *, default_now: bool = False) -> int:
    """Convert a datetime, date, epoch numeric, or ISO string to epoch milliseconds."""
    if isinstance(value, datetime):
        moment = value if value.tzinfo is not None else value.replace(tzinfo=timezone.utc)
        return _epoch_delta_ms(moment)
    if isinstance(value, date):
        return _epoch_delta_ms(datetime(value.year, value.month, value.day, tzinfo=timezone.utc))
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if isinstance(value, float) and not math.isfinite(value):
            raise ValueError(f"invalid non-finite epoch timestamp {value!r}")
        return int(value)
    if isinstance(value, str):
        moment_opt = parse_iso(value, assume_utc=True)
        if moment_opt is not None:
            return _epoch_delta_ms(moment_opt)
        stripped = value.strip()
        try:
            numeric = float(stripped)
        except ValueError:
            pass
        else:
            if math.isfinite(numeric):
                return int(numeric)
        raise ValueError(f"invalid timestamp string {value!r}")
    if value is None:
        if default_now:
            return _epoch_delta_ms(datetime.now(timezone.utc))
        raise ValueError("timestamp cannot be None")
    raise TypeError(f"unsupported timestamp type {type(value).__name__}")


def datetime_to_ns(moment: datetime) -> int:
    """Exact epoch nanoseconds for a ``datetime`` (naive values assumed UTC)."""
    aware = moment if moment.tzinfo is not None else moment.replace(tzinfo=timezone.utc)
    delta = aware.astimezone(timezone.utc) - _EPOCH
    return (delta.days * 86_400 + delta.seconds) * 1_000_000_000 + delta.microseconds * 1_000


def time_to_ns(value: Any) -> int | None:
    """Epoch nanoseconds for a Schwab ISO timestamp, or ``None`` if invalid."""
    moment = parse_iso(value, assume_utc=True)
    if moment is None:
        return None
    return datetime_to_ns(moment)
