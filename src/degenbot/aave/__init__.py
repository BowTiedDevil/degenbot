"""Aave V3 lending market models, operations, and updater.

Bridges two Rust crates:
- ``degenbot-price`` — the Aave price oracle (``AavePriceOracle``)
- ``degenbot-aave-updater`` — the Aave V3 updater loop + verification
  (``run_aave_update``, ``activate_aave_market``, etc.)

The updater functions are thin PyO3 wrappers over the pure-Rust
``degenbot-aave-updater`` core crate. ``CancelHandle`` is re-exported via
``degenbot.updater``.

The Python enrichment/processing pipeline is GONE: the Rust ``degenbot-aave``
crate owns the full RPC fetch + decode + apply + verify loop end-to-end (git
history carries the deleted modules). The ``analysis/`` read-back package is a
thin driver shell over the same Rust core's position-analysis math, and the
Aave math primitives live in that crate's ``wad_ray_math`` /
``percentage_math`` modules, which own the deployed rounding semantics.

:func:`verify_all_positions_on_chain` is the family's read-only ad-hoc check —
the Aave sibling of :func:`degenbot.updater.verify_liquidity_map` (ADR-111
D13/Q31): committed positions, stkAAVE balances, and GHO discounts compared
against chain truth, returning the named divergences (empty = GREEN) and
writing nothing. :func:`verify_touched_positions_on_chain` is the same check
narrowed to the users one chunk touched.

The re-exports are **direct aliases** of the ``degenbot._ffi.aave`` functions —
never Python wrappers or subclasses: the Rust engine constructs and consumes
these seams directly, so subclassing would break type identity at the FFI
boundary (the same rule ``degenbot.updater`` states for the pool family).
"""

from degenbot._ffi.aave import (
    activate_aave_market,
    cleanup_zero_balance_positions,
    deactivate_aave_market,
    run_aave_update,
    verify_all_positions_on_chain,
    verify_touched_positions_on_chain,
)
from degenbot._ffi.price import AavePriceOracle

__all__ = [
    "AavePriceOracle",
    "activate_aave_market",
    "cleanup_zero_balance_positions",
    "deactivate_aave_market",
    "run_aave_update",
    "verify_all_positions_on_chain",
    "verify_touched_positions_on_chain",
]
