"""The SIGINT restore the cockpit suites share, pinned (characterization).

Five arbitrage modules declared their own copy of the same autouse restore: a
session can bind a SIGINT handler, and a test that drives start()/run() directly
never reaches the exit teardown that would unbind it. The restore is one
function; this pins what it does, so the one home carries the claim.
"""

from __future__ import annotations

import signal

from tests.helpers.sigint import restore_sigint


def test_restore_sigint_returns_the_default_handler() -> None:
    previous = signal.getsignal(signal.SIGINT)
    try:
        signal.signal(signal.SIGINT, lambda *_: None)
        restore_sigint()
        assert signal.getsignal(signal.SIGINT) is signal.SIG_DFL
    finally:
        signal.signal(signal.SIGINT, previous)
