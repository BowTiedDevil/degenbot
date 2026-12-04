"""Arbitrage path construction + solver integration.

The Rust-backed symbols this domain owns — the ``ArbitrageEngine`` pyclass,
the ``PathCompositionView`` a path candidate is evaluated through, the
session-phase/end folds, and the ``solve_balancer_weighted_basket`` pyfunction
— are re-exported here (bridged from ``_ffi``) so consumers import them from
this domain package rather than reaching into ``_ffi`` (ADR-013: the Pydantic
barrier — ``_ffi`` only in ``__init__.py``).

The engine-facing orchestrator (:mod:`.engine_registry`) and path policies
(:mod:`.policy`) are intentionally NOT re-exported here: they import concrete
pool classes that need full pool package init before they load. Import them
directly from their submodules:

    from degenbot.arbitrage.engine_registry import EngineRegistry
    from degenbot.arbitrage.policy import PathPolicy, ...
"""

from degenbot._ffi import (
    ArbitrageEngine,
    PathCompositionView,
    RegistrationLifecycle,
    RetryPolicy,
    session_end_rank,
    session_phase_next,
    solve_balancer_weighted_basket,
)

__all__ = (
    "ArbitrageEngine",
    "PathCompositionView",
    "RegistrationLifecycle",
    "RetryPolicy",
    "session_end_rank",
    "session_phase_next",
    "solve_balancer_weighted_basket",
)
