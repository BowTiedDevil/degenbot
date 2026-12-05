"""The crawl receipt's kind vocabulary is the core's, and drift is loud.

The Rust ``RegistrationUnitOutcome::KINDS`` array is the single source of that
vocabulary (its own ``kinds_are_the_core_vocabulary`` test pins the order); the
driver's :class:`~degenbot.runner.crawl_receipts.ReceiptKind` mirrors it, so the
two pins read as one wire contract. A kind outside it is refused by name rather
than falling through the cadence loop as if the receipt carried no kind.
"""

from __future__ import annotations

import pytest

from degenbot.exceptions import DegenbotValueError
from degenbot.runner.crawl_receipts import ReceiptKind, decode_receipt_kind


def test_receipt_kinds_are_the_core_vocabulary() -> None:
    """The driver's enum is the core's KINDS, in declaration order."""
    assert tuple(ReceiptKind) == (
        "skip",
        "reject",
        "cap",
        "register-fail",
        "registered",
    )


def test_an_unknown_kind_is_refused_by_its_own_value() -> None:
    """A misspelling is wire drift, and the refusal names the offending value."""
    with pytest.raises(DegenbotValueError, match="'skipped'"):
        decode_receipt_kind({"kind": "skipped"})


def test_a_receipt_without_a_kind_is_refused() -> None:
    """A receipt that names no kind is refused, never read as an empty kind."""
    with pytest.raises(DegenbotValueError, match="carries no kind"):
        decode_receipt_kind({"seq": 0})
