"""The SIGINT handler restore every cockpit suite applies (autouse).

A session can bind SIGINT to its engine close, and a test that drives start()
and run() directly (without the async-context teardown) never unbinds it, so the
handler would outlive the test and pollute a later getsignal assertion. One
implementation, applied per module by importing this fixture.
"""

from __future__ import annotations

import signal
from typing import TYPE_CHECKING

import pytest

if TYPE_CHECKING:
    from collections.abc import Iterator


def restore_sigint() -> None:
    """Return the process SIGINT handler to its default disposition."""
    signal.signal(signal.SIGINT, signal.SIG_DFL)


@pytest.fixture(autouse=True)
def restore_sigint_autouse() -> Iterator[None]:
    """Restore the default SIGINT handler after each test in this module."""
    yield
    restore_sigint()
