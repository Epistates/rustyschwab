"""Schwab symbols and Nautilus instrument IDs.

Schwab names an option with the OCC symbol: the root padded with spaces to six
characters, then ``YYMMDD``, ``C`` or ``P`` and the strike times 1000 in eight
digits (``"AAPL  251219C00150000"``). The adapter keeps that padded form as the
instrument's ``raw_symbol``, which is what goes back to Schwab, and drops the
padding for the Nautilus ``InstrumentId`` (``AAPL251219C00150000.SCHWAB``) so
the ID has no spaces in it. The two forms convert both ways without a lookup.
Equity symbols (``AAPL``, ``BRK/B``) are the same in both.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from datetime import date
from decimal import Decimal

from nautilus_trader.model.identifiers import InstrumentId, Symbol

from .. import _native
from ..errors import ValidationError
from .constants import SCHWAB_VENUE

_TAIL_LENGTH = 15
_ROOT_WIDTH = 6
_PADDED_OPTION = re.compile(r"^([A-Za-z0-9]{1,6})( *)(\d{6}[CP]\d{8})$")


@dataclass(frozen=True)
class OptionSymbol:
    """The parts of an OCC option symbol."""

    root: str
    expiry: date
    is_call: bool
    strike: Decimal

    def to_schwab(self) -> str:
        """The padded OCC symbol Schwab uses."""
        return _native.option_symbol(
            self.root,
            self.expiry,
            "CALL" if self.is_call else "PUT",
            self.strike,
        )


def compact_symbol(symbol: str) -> str:
    """The Schwab symbol with canonical OCC option root padding removed.

    Only trailing ASCII space padding between a 1-6 character root and the
    15-character OCC suffix is stripped; arbitrary internal whitespace is left
    untouched so malformed symbols are rejected rather than collapsed.
    """
    stripped = symbol.strip()
    match = _PADDED_OPTION.match(stripped)
    if match is not None:
        root, padding, tail = match.groups()
        if len(padding) == 0 or len(root) + len(padding) == _ROOT_WIDTH:
            return f"{root}{tail}"
    return stripped


def parse_option_symbol(symbol: str) -> OptionSymbol | None:
    """Split an OCC symbol (padded or compact); ``None`` if it is not one."""
    compact = compact_symbol(symbol)
    if len(compact) <= _TAIL_LENGTH:
        return None
    root, tail = compact[:-_TAIL_LENGTH], compact[-_TAIL_LENGTH:]
    if any(ch.isspace() for ch in root):
        return None
    padded = f"{root.ljust(_ROOT_WIDTH)}{tail}"
    try:
        parts = _native.parse_option_symbol(padded)
    except ValidationError:
        return None
    return OptionSymbol(
        parts["underlying"],
        date.fromisoformat(parts["expiration"]),
        parts["put_call"] == "CALL",
        Decimal(parts["strike"]),
    )


def is_option_symbol(symbol: str) -> bool:
    return parse_option_symbol(symbol) is not None


def to_schwab_symbol(symbol: str) -> str:
    """The symbol to send to Schwab for a compact or padded one."""
    parsed = parse_option_symbol(symbol)
    return parsed.to_schwab() if parsed is not None else symbol


def instrument_id_for(schwab_symbol: str) -> InstrumentId:
    """The Nautilus instrument ID for a symbol as Schwab reports it."""
    return InstrumentId(Symbol(compact_symbol(schwab_symbol)), SCHWAB_VENUE)
