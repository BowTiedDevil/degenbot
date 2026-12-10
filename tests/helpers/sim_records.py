"""Record-dict factories for the dispatch/simulator seams.

The PyO3 result types are too heavy to instantiate without a full simulate
round-trip, so tests build the plain-dict shapes the Python side reads:
the inline-sim payload row (the engine's result-channel field set) and the
failure record (the shape ``outcome.failures()`` emits).

A factory here builds the FULL shape — every key the Rust serializer
(``simulation::render``) sets, with an absent value as ``None`` rather than an
omitted key. The key sets beside them are the shape's one Python-side home: a
record asserted against them cannot pass while a serializer drops a key, and a
row built without one is visibly partial rather than plausible.
"""

from __future__ import annotations

from typing import Any

#: The failure record's keys — ``sim_failure_to_dict`` sets all twelve on every
#: arm (a bucket that carries no capital deficit still reports
#: ``zero_capital: None``).
FAILURE_RECORD_KEYS: frozenset[str] = frozenset({
    "candidate",
    "bucket",
    "fail_index",
    "revert_data",
    "reverting_frame",
    "captured_swaps",
    "log_hook_firings",
    "reverted_swaps",
    "call_trace",
    "optimal_input",
    "hop_outputs",
    "zero_capital",
})

#: The keys a present ``reverting_frame`` carries — ``pool_id`` is ``None`` when
#: the frame names no pool (an executor/EOA frame), never absent.
REVERTING_FRAME_KEYS: frozenset[str] = frozenset({
    "depth",
    "target",
    "selector",
    "revert_data",
    "pool_id",
    "label",
    "outcome_kind",
    "gas_used",
})

#: The keys one captured-swap row carries (``captured_swaps`` / ``reverted_swaps``).
CAPTURED_SWAP_KEYS: frozenset[str] = frozenset({
    "family",
    "emitter",
    "amount0",
    "amount1",
    "sqrt_price_x96",
    "liquidity",
    "tick",
})


def inline_sim_payload(
    pid: int,
    *,
    net: int = 500_000_000_000,
    failure: dict[str, Any] | None = None,
    deployment_id: int = 1,
) -> dict[str, Any]:
    """One inline-sim payload row (the engine's result-channel field set).

    ``deployment_id`` defaults to the built-in deployment a production session
    simulates at; a test overrides it to mint a foreign-deployment row.
    """
    return {
        "candidate": {"path_id": pid, "deployment_id": deployment_id},
        "gross_profit": 600_000_000_000,
        "net_profit": net,
        "gas_used": 300_000,
        "priority_fee": 2,
        "base_fee_next": 30,
        "execute_calldata": b"\xab\x58\x98\xe8\x01",
        "access_list": None,
        "captured_swaps": [],
        "hop_count": 2,
        "failure": failure,
    }


def captured_swap(**overrides: object) -> dict[str, object]:
    """One captured-swap row (the full seven-key shape).

    ``overrides`` names the fields a case varies; every unvaried key keeps its
    recorded value, so a row is never partial.
    """
    base: dict[str, object] = {
        "family": "v2",
        "emitter": "0x" + "aa" * 20,
        "amount0": -1000,
        "amount1": 3000,
        # A V2 row states amounts only: the post-swap scalars are ABSENT on the
        # wire (null), never a 0 a consumer could read as a measurement.
        "sqrt_price_x96": None,
        "liquidity": None,
        "tick": None,
    }
    base.update(overrides)
    return base


def reverting_frame(**overrides: object) -> dict[str, object]:
    """A present ``reverting_frame`` (the full eight-key shape).

    The frame names the contract that reverted, so ``pool_id`` is a key on
    every frame: ``None`` when the frame is no pool.
    """
    base: dict[str, object] = {
        "depth": 2,
        "target": "0x" + "aa" * 20,
        "selector": "0xdeadbeef",
        "revert_data": "0xcafebabe",
        "pool_id": None,
        "label": "unknown:0xcafebabe",
        "outcome_kind": "revert",
        "gas_used": 21_000,
    }
    base.update(overrides)
    return base


def failure_record(**overrides: object) -> dict[str, object]:
    """A failure-record dict (the full twelve-key shape ``outcome.failures()`` emits).

    ``overrides`` names the fields a case varies; every unvaried key keeps its
    recorded value, so the record is never partial. A test that needs a record
    without a figure passes that figure's value — the shape stays whole.
    """
    base: dict[str, object] = {
        "candidate": {"path_id": 7, "deployment_id": 1},
        "bucket": "unknown:0xcafebabe",
        "fail_index": 3,
        "revert_data": "0xcafebabe",
        "reverting_frame": None,
        "captured_swaps": [captured_swap()],
        "log_hook_firings": None,
        "reverted_swaps": None,
        "call_trace": None,
        "optimal_input": 1000,
        "hop_outputs": [3000],
        "zero_capital": None,
    }
    base.update(overrides)
    return base
