"""Pool-updater surface retained for verification and row-input types.

The forward Python pool-run entry is retired: pools are driven by the Rust
coordinator through the CLI. This package keeps `verify_liquidity_map` (the
on-chain spot check), the pool row-input pyclasses, and the shared
`CancelHandle` used by the retained Aave updater.

The re-exports are direct aliases of the `degenbot._ffi` pyclasses/functions,
never Python subclasses, so type identity holds at the FFI boundary.
"""

from degenbot._ffi.cancel import CancelHandle
from degenbot._ffi.db import V2PoolRowInput, V3PoolRowInput, V4PoolRowInput
from degenbot._ffi.pool import verify_liquidity_map

__all__ = [
    "CancelHandle",
    "V2PoolRowInput",
    "V3PoolRowInput",
    "V4PoolRowInput",
    "verify_liquidity_map",
]
