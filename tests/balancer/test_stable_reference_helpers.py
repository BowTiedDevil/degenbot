"""Balancer stable reference helpers use the deployed invariant.

The monorepo-only _calculate_invariant is retained for the frozen snapshot row;
join/exit/rate helpers must not call it.
"""

from __future__ import annotations

import sys
from pathlib import Path

from tests.repo_script import load_script

_REPO_ROOT = Path(__file__).resolve().parents[2]
_ORACLES = _REPO_ROOT / "scripts" / "oracles"
_SCRIPT = _ORACLES / "balancer_stable_math_reference.py"


def _module():
    if str(_ORACLES) not in sys.path:
        sys.path.insert(0, str(_ORACLES))
    return load_script("balancer_stable_math_reference", _SCRIPT)


def test_join_exit_and_rate_helpers_use_the_deployed_invariant(monkeypatch) -> None:
    math = _module()

    def forbidden(*args, **kwargs):
        del args, kwargs
        msg = "the monorepo invariant must not be the helper default"
        raise AssertionError(msg)

    monkeypatch.setattr(math, "_calculate_invariant", forbidden)
    amp = 200_000
    balances = [10**24, 10**24]
    invariant = 2 * 10**24
    supply = 2 * 10**24
    fee = 10**16

    assert math._get_rate(balances, amp, supply) > 0
    assert (
        math._calc_bpt_out_given_exact_tokens_in(
            amp, balances, [10**18, 10**18], supply, invariant, fee
        )
        > 0
    )
    assert (
        math._calc_bpt_in_given_exact_tokens_out(
            amp, balances, [10**18, 10**18], supply, invariant, fee
        )
        > 0
    )


def test_swap_math_never_mutates_the_callers_balance_vector(monkeypatch) -> None:
    """A revert inside the solve leaves the caller's balances unchanged."""
    math = _module()
    amp = 200_000
    fee = 10**16
    balances = [10**24, 10**24]
    invariant = 2 * 10**24
    supply = 2 * 10**24
    original = list(balances)

    out = math._calc_out_given_in(amp, balances, 0, 1, 10**18, invariant)
    assert out > 0
    assert balances == original
    given = math._calc_in_given_out(amp, balances, 0, 1, 10**18, invariant)
    assert given > 0
    assert balances == original

    def fail(*args, **kwargs):
        del args, kwargs
        raise math.EVMRevertError(error="forced non-convergence")

    monkeypatch.setattr(math, "_get_token_balance_given_invariant_and_all_other_balances", fail)
    for fn in (
        lambda: math._calc_out_given_in(amp, balances, 0, 1, 10**18, invariant),
        lambda: math._calc_in_given_out(amp, balances, 0, 1, 10**18, invariant),
    ):
        try:
            fn()
        except math.EVMRevertError:
            pass
        else:
            msg = "the forced failure must propagate"
            raise AssertionError(msg)
        assert balances == original, "a reverted call must not shift the caller's balances"
    _ = fee, supply
