"""Typed decode of the crawl's receipt-kind wire vocabulary.

The core's ``bot_core::registration_ledger::RegistrationUnitOutcome::KINDS`` is
the source of truth: every receipt the crawl emits carries one of those labels
as its ``kind``, minted by ``CrawlReceipt::kind``. This module is the single home
for decoding that wire into the driver's own types, so a kind the core adds (or
a misspelling) is refused by name instead of falling through a string chain as
if the receipt carried no kind at all.

The cadence consumer never branches on a raw string. It asks the decoded kind's
:func:`receipt_disposition`, which is total over :class:`ReceiptKind`: a kind
this driver has no arm for is a type error here, not silence there.
"""

from __future__ import annotations

from enum import StrEnum
from typing import TYPE_CHECKING

from degenbot.exceptions.base import DegenbotValueError

if TYPE_CHECKING:
    from collections.abc import Mapping
    from typing import Any


class ReceiptKind(StrEnum):
    """The receipt's kind vocabulary, in the core's declaration order."""

    SKIP = "skip"
    REJECT = "reject"
    CAP = "cap"
    REGISTER_FAIL = "register-fail"
    REGISTERED = "registered"


class ReceiptDisposition(StrEnum):
    """What the cadence consumer does when one receipt kind arrives.

    Four dispositions, one per thing a receipt can mean to a cadence: announce a
    bounded number of transient failures, latch the terminal cap stop, move the
    registration anchor, or nothing at all — the skip and reject counters are the
    engine's fold, which the progress line already renders.
    """

    ANNOUNCE_REGISTER_FAIL = "announce-register-fail"
    STOP = "stop"
    ANCHOR = "anchor"
    FOLD_ONLY = "fold-only"


def decode_receipt_kind(raw: Mapping[str, Any], /) -> ReceiptKind:
    """Decode one receipt's wire ``kind``.

    Returns:
        The typed kind.

    Raises:
        DegenbotValueError: When the receipt carries no ``kind``, or names one
            the core's vocabulary does not contain — wire drift, loud.

    """
    try:
        label = raw["kind"]
    except KeyError as e:
        raise DegenbotValueError(
            message=f"Crawl receipt carries no kind: {raw!r}",
        ) from e
    try:
        return ReceiptKind(label)
    except ValueError as e:
        raise DegenbotValueError(
            message=f"Unrecognized crawl receipt kind: {label!r}",
        ) from e


def receipt_disposition(kind: ReceiptKind) -> ReceiptDisposition:
    """Decode what the cadence consumer does with one receipt kind.

    Returns:
        The kind's disposition.

    """
    match kind:
        case ReceiptKind.REGISTER_FAIL:
            return ReceiptDisposition.ANNOUNCE_REGISTER_FAIL
        case ReceiptKind.CAP:
            return ReceiptDisposition.STOP
        case ReceiptKind.REGISTERED:
            return ReceiptDisposition.ANCHOR
        case ReceiptKind.SKIP | ReceiptKind.REJECT:
            return ReceiptDisposition.FOLD_ONLY
