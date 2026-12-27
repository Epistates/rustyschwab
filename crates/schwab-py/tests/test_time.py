"""Tests for timestamp parsing and conversion helpers in ``rustyschwab._time``."""

from __future__ import annotations

from datetime import date, datetime, timezone

import pytest

from rustyschwab._time import epoch_ms, parse_iso, time_to_ns


def test_parse_iso_supports_compact_offsets_and_z_suffix() -> None:
    expected = datetime(2025, 1, 15, 14, 30, 0, tzinfo=timezone.utc)
    assert parse_iso("2025-01-15T14:30:00Z") == expected
    assert parse_iso("2025-01-15T14:30:00+0000") == expected
    assert parse_iso("2025-01-15T09:30:00-0500") == expected
    assert parse_iso("2025-01-15T14:30:00", assume_utc=False) is None
    assert parse_iso("2025-01-15T14:30:00", assume_utc=True) == expected
    assert parse_iso("") is None
    assert parse_iso(None) is None


def test_epoch_ms_handles_strings_dates_and_errors() -> None:
    assert epoch_ms("2025-01-15T09:30:00-0500") == 1_736_951_400_000
    assert epoch_ms("1736951400000") == 1_736_951_400_000
    assert epoch_ms(date(2025, 1, 15)) == 1_736_899_200_000
    assert epoch_ms(None, default_now=True) > 1_700_000_000_000
    with pytest.raises(ValueError, match="None"):
        epoch_ms(None)
    with pytest.raises(ValueError, match="invalid"):
        epoch_ms("not-a-timestamp")
    with pytest.raises(ValueError, match="non-finite"):
        epoch_ms(float("nan"))


def test_time_to_ns_handles_pre_1970_dates_exactly() -> None:
    ns = time_to_ns("1969-12-31T23:59:59.500+0000")
    assert ns == -500_000_000
    assert time_to_ns("2025-01-15T14:30:00.250+0000") == 1_736_951_400_250_000_000


def test_parse_iso_normalizes_fractional_seconds_to_microseconds() -> None:
    base = datetime(2025, 1, 15, 14, 30, 0, tzinfo=timezone.utc)
    assert parse_iso("2025-01-15T14:30:00.1Z") == base.replace(microsecond=100_000)
    assert parse_iso("2025-01-15T14:30:00.12+0000") == base.replace(microsecond=120_000)
    assert parse_iso("2025-01-15T14:30:00.12345Z") == base.replace(microsecond=123_450)
    assert parse_iso("2025-01-15T14:30:00.123456789+00:00") == base.replace(microsecond=123_456)
