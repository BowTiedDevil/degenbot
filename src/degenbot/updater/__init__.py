"""Pool-updater surface — the single stable home for pool-updater ops and types.

Everything a driver needs from the Rust pool-updater machinery:

- :func:`run_pool_update` — drives the forward per-pool catch-up (Rust core)
- :func:`verify_liquidity_map` — verify a pool's committed decoded liquidity
  against on-chain truth (keyed by ``family`` + the pool's address / hub id)
- :class:`V2PoolRowInput` / :class:`V3PoolRowInput` / :class:`V4PoolRowInput`
  — pool registration inputs
- :class:`CancelHandle` — an async cancellation token for ``run_pool_update`` /
  ``run_aave_update``

:func:`run_pool_update` returns the run's report dict. Its ``status`` key is
``"completed"`` when the run reached ``to_block`` and ``"cancelled"`` when
``cancel_handle`` stopped it at a chunk boundary — a cooperative cancel is a
terminal outcome carried by the returned report (``committed_through`` is the
last durable chunk end, ``0`` when nothing committed), never a raised
exception.

``to_block=None`` selects the finalized-bounded default target
`min(finalized, latest - 64)`, never the bare chain tip; a target above that
ceiling, an endpoint that cannot answer `finalized`, and a coordination refusal
all raise ``ValueError`` instead of falling back to a different range.

The re-exports are **direct aliases** of the ``degenbot._ffi`` pyclasses and
functions — never Python subclasses: the Rust engine constructs and consumes
these pyclasses directly, so subclassing would break type identity at the FFI
boundary. This package is the single home — ``degenbot.db`` no longer claims
the row-input/event types.
"""

from degenbot._ffi.cancel import CancelHandle
from degenbot._ffi.db import V2PoolRowInput, V3PoolRowInput, V4PoolRowInput
from degenbot._ffi.pool import run_pool_update, verify_liquidity_map

__all__ = [
    "CancelHandle",
    "V2PoolRowInput",
    "V3PoolRowInput",
    "V4PoolRowInput",
    "run_pool_update",
    "verify_liquidity_map",
]
