"""Rust-backed database row types + operations — the stable mirror home for ``_ffi.db``.

Re-exports the Rust-backed database surface from the ``degenbot._ffi.db``
submodule. Importers should use::

    from degenbot.db import db_backup_database

    (the pool-updater row-input/event types now live exclusively in
    ``degenbot.updater``)

rather than reaching into ``degenbot._ffi`` directly — this path is stable
across future Rust reshuffles, and lets the Rust crate structure
(``degenbot-db``) show through to Python.

The functions are thin PyO3 wrappers over the pure-Rust ``degenbot-db``
core crate; the ``db_`` prefix is retained on the submodule names (unlike
the math submodules which dropped their prefix) because ``db_`` is a clear
functional namespace marker for the ~45 database operations.

Pool progress is coordinator-only: the Rust ``degenbot-pool-updater``
coordinator (driven from Rust/CLI) owns discovery and per-pool cursor/coverage/
receipt/scan-frontier writes. No Python pool-chunk, exchange-marker, or
pool-run write door remains; Python fixtures seed read-only topology rows
directly and never advance exchange liquidity markers.

Exchange and pool-manager configuration goes through ``ExchangeConfigWriter``,
the one participant-guarded write capability over those rows: it owns its database
handle and the shared maintenance hold for its lifetime, writes each operation in
one transaction, and leaves every exchange it creates or activates resumable
(ADR-111 D3, ADR-112 D9). ``activate`` / ``deactivate_named`` are the atomic
doors over an ``ExchangeActivationSeed`` and answer in the typed
``ExchangeActivation`` / ``ExchangeDeactivation`` outcomes; ``upsert_exchange``
pre-registers an inactive exchange, and ``upsert_pool_manager`` is the independent
V4 topology write and the explicit repair path.

The classes are ADR-005 ``Py*`` aliases / ``*Row``/``*RowInput`` types.

This is the sole Python database mirror: it owns the Rust-backed row types and
operations, while the pure-Rust ``degenbot-db`` crate owns the schema and
upgrades it at open (ADR-052).
"""

from degenbot._ffi import Erc20TokenRow
from degenbot._ffi.db import (
    CollateralPositionData,
    DatabaseChainReader,
    DatabasePositionQuery,
    DatabaseSnapshot,
    DebtPositionData,
    DiscoveryPoolRow,
    ExchangeActivation,
    ExchangeActivationSeed,
    ExchangeConfigWriter,
    ExchangeDeactivation,
    ExchangeRow,
    LiquidityPoolRow,
    PoolManagerRegistration,
    PoolManagerRow,
    UserPositionSummary,
    analyze_aave_user_position,
    db_backup_database,
    db_compact_database,
    db_heal_database,
    db_inspect_schema_state,
    db_schema_version,
    db_upgrade_database,
)

__all__ = [
    "CollateralPositionData",
    "DatabaseChainReader",
    "DatabasePositionQuery",
    "DatabaseSnapshot",
    "DebtPositionData",
    "DiscoveryPoolRow",
    "Erc20TokenRow",
    "ExchangeActivation",
    "ExchangeActivationSeed",
    "ExchangeConfigWriter",
    "ExchangeDeactivation",
    "ExchangeRow",
    "LiquidityPoolRow",
    "PoolManagerRegistration",
    "PoolManagerRow",
    "UserPositionSummary",
    "analyze_aave_user_position",
    "db_backup_database",
    "db_compact_database",
    "db_heal_database",
    "db_inspect_schema_state",
    "db_schema_version",
    "db_upgrade_database",
]
