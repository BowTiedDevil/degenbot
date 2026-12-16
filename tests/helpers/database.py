"""Small Rust-owned database fixture helpers for Python tests."""

from __future__ import annotations

import sqlite3
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING

from degenbot.checksum_cache import get_checksum_address
from degenbot.db import (
    ExchangeActivationSeed,
    ExchangeConfigWriter,
    ExchangeRow,
    db_upgrade_database,
)

if TYPE_CHECKING:
    from collections.abc import Sequence

ZERO_ADDRESS = "0x0000000000000000000000000000000000000000"
RUST_STAMP_TABLE = "_degenbot_db_schema_version"
RUST_V23_BASELINE_DDL = (
    Path(__file__).resolve().parents[2] / "rust/crates/foundation/degenbot-db/src/v1_baseline.sql"
)


@contextmanager
def sqlite_connection(database_path: Path):
    """Own one sqlite connection, commit on success, and always close it."""
    connection = sqlite3.connect(database_path)
    try:
        with connection:
            yield connection
    finally:
        connection.close()


def create_v23_rust_owned_database(database_path: Path) -> None:
    """Create a genuine v23 Rust-owned fixture from the frozen baseline DDL.

    Rolling the v24 target head stamp backwards produces a malformed shape, not
    a v23 file; upgrades must start from the released shape they claim to
    migrate.
    """
    database_path.parent.mkdir(parents=True, exist_ok=True)
    ddl = RUST_V23_BASELINE_DDL.read_text(encoding="utf-8")
    with sqlite_connection(database_path) as connection:
        connection.executescript(ddl)
        connection.execute(f"CREATE TABLE {RUST_STAMP_TABLE} (schema_version INTEGER NOT NULL)")
        connection.execute(
            f"INSERT INTO {RUST_STAMP_TABLE} (schema_version) VALUES (23)"  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query
        )


def seed_active_exchange(
    database_path: Path,
    *,
    chain_id: int = 1,
    name: str,
    factory: str = ZERO_ADDRESS,
) -> ExchangeRow:
    """Get-or-create a configuration-only exchange row and activate it.

    The row comes from ``upsert_exchange`` — the independent pre-registration
    door, and the one that answers with the ``ExchangeRow`` callers here
    hydrate objects with — while the flag moves through the atomic
    ``activate``. The capability's hold is released before returning, because a
    later maintenance operation in the same process is refused while it lives.
    Returns the activated row.
    """
    writer = ExchangeConfigWriter(str(database_path))
    exchange = writer.upsert_exchange(
        chain_id=chain_id,
        name=name,
        factory=factory,
        deployer=None,
    )
    writer.activate(
        ExchangeActivationSeed(chain_id=chain_id, name=name, factory=factory, deployer=None)
    )
    del writer
    return exchange


def _get_or_create_token(connection: sqlite3.Connection, chain_id: int, address: str) -> int:
    """Resolve one token row id in the fixture database without touching cursors."""
    address = get_checksum_address(address)
    row = connection.execute(
        "SELECT id FROM erc20_tokens WHERE chain = ? AND address = ? COLLATE NOCASE",
        (chain_id, address),
    ).fetchone()
    if row is not None:
        return int(row[0])
    inserted = connection.execute(
        "INSERT INTO erc20_tokens (chain, address) VALUES (?, ?) RETURNING id",
        (chain_id, address),
    ).fetchone()
    return int(inserted[0])


def _get_or_create_pool(
    connection: sqlite3.Connection,
    *,
    chain_id: int,
    kind: str,
    exchange_id: int,
    pool_address: str,
    token0_address: str,
    token1_address: str,
) -> int:
    """Resolve one V2/V3 base ``pools`` row id without touching exchange markers."""
    pool_address = get_checksum_address(pool_address)
    token0_id = _get_or_create_token(connection, chain_id, token0_address)
    token1_id = _get_or_create_token(connection, chain_id, token1_address)
    row = connection.execute(
        "SELECT id FROM pools WHERE chain = ? AND address = ? COLLATE NOCASE",
        (chain_id, pool_address),
    ).fetchone()
    if row is not None:
        return int(row[0])
    inserted = connection.execute(
        "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) "
        "VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
        (pool_address, chain_id, kind, token0_id, token1_id, exchange_id),
    ).fetchone()
    return int(inserted[0])


def seed_v2_topology(
    database_path: Path,
    pools: Sequence[tuple[str, str, str]],
    *,
    chain_id: int = 1,
    exchange_name: str = "test",
    fee_token0: int = 3,
    fee_token1: int = 3,
    fee_denominator: int = 1000,
    kind: str = "uniswap_v2",
    stable: bool = False,
    factory: str = ZERO_ADDRESS,
) -> None:
    """Seed V2 token/pool rows for tests on a configuration-only exchange.

    The fixture writes the same read-model tables the coordinator's apply
    produces; no Python path advances pool liquidity cursors.
    """
    db_upgrade_database(str(database_path))
    exchange_id = seed_active_exchange(
        database_path,
        chain_id=chain_id,
        name=exchange_name,
        factory=factory,
    ).id
    detail_table = f"{kind}_pools"
    with sqlite_connection(database_path) as connection:
        for pool_address, token0, token1 in pools:
            pool_id = _get_or_create_pool(
                connection,
                chain_id=chain_id,
                kind=kind,
                exchange_id=exchange_id,
                pool_address=pool_address,
                token0_address=token0,
                token1_address=token1,
            )
            if kind == "aerodrome_v2":
                connection.execute(
                    f"INSERT INTO {detail_table} "  # ruff: ignore[hardcoded-sql-expression] -- internal fixture table selected from fixed kind map; no user input
                    "(pool_id, fee_token0, fee_token1, fee_denominator, stable) "
                    "VALUES (?, ?, ?, ?, ?) "
                    "ON CONFLICT(pool_id) DO UPDATE SET fee_token0 = excluded.fee_token0, "
                    "fee_token1 = excluded.fee_token1, fee_denominator = excluded.fee_denominator, "
                    "stable = excluded.stable",
                    (pool_id, fee_token0, fee_token1, fee_denominator, int(stable)),
                )
            else:
                connection.execute(
                    f"INSERT INTO {detail_table} "  # ruff: ignore[hardcoded-sql-expression] -- internal fixture table selected from fixed kind map; no user input
                    "(pool_id, fee_token0, fee_token1, fee_denominator) "
                    "VALUES (?, ?, ?, ?) "
                    "ON CONFLICT(pool_id) DO UPDATE SET fee_token0 = excluded.fee_token0, "
                    "fee_token1 = excluded.fee_token1, fee_denominator = excluded.fee_denominator",
                    (pool_id, fee_token0, fee_token1, fee_denominator),
                )


def seed_v3_topology(
    database_path: Path,
    pools: Sequence[tuple[str, str, str, int, int]],
    *,
    chain_id: int = 1,
    exchange_name: str = "uniswap_v3",
    fee_denominator: int = 1_000_000,
    kind: str = "uniswap_v3",
    factory: str = ZERO_ADDRESS,
) -> None:
    """Seed V3 token/pool rows for tests on a configuration-only exchange.

    ``pools`` rows are ``(address, token0, token1, fee, tick_spacing)``.
    Callers may compose mixed V2 + V3 + V4 fixtures; each helper writes rows
    only.
    """
    db_upgrade_database(str(database_path))
    exchange_id = seed_active_exchange(
        database_path,
        chain_id=chain_id,
        name=exchange_name,
        factory=factory,
    ).id
    detail_table = f"{kind}_pools"
    with sqlite_connection(database_path) as connection:
        for pool_address, token0, token1, fee, tick_spacing in pools:
            pool_id = _get_or_create_pool(
                connection,
                chain_id=chain_id,
                kind=kind,
                exchange_id=exchange_id,
                pool_address=pool_address,
                token0_address=token0,
                token1_address=token1,
            )
            connection.execute(
                f"INSERT INTO {detail_table} "  # ruff: ignore[hardcoded-sql-expression] -- internal fixture table selected from fixed kind map; no user input
                "(pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) "
                "VALUES (?, ?, ?, ?, ?) "
                "ON CONFLICT(pool_id) DO UPDATE SET tick_spacing = excluded.tick_spacing, "
                "fee_token0 = excluded.fee_token0, fee_token1 = excluded.fee_token1, "
                "fee_denominator = excluded.fee_denominator",
                (pool_id, tick_spacing, fee, fee, fee_denominator),
            )


def seed_v4_topology(
    database_path: Path,
    pools: Sequence[tuple[str, str, str, str, int]],
    *,
    pool_manager_address: str,
    chain_id: int = 1,
    exchange_name: str = "uniswap_v4",
    fee_denominator: int = 1_000_000,
) -> None:
    """Seed V4 manager/managed-pool rows for tests on a configuration-only exchange.

    ``pools`` rows are ``(pool_hash, currency0, currency1, hooks, fee)``. The
    ``PoolManager`` registration still goes through ``ExchangeConfigWriter``;
    the managed pool and detail rows are written directly as read-model
    fixtures.
    """
    db_upgrade_database(str(database_path))
    exchange_id = seed_active_exchange(
        database_path,
        chain_id=chain_id,
        name=exchange_name,
    ).id
    manager_address = get_checksum_address(pool_manager_address)
    writer = ExchangeConfigWriter(str(database_path))
    writer.upsert_pool_manager(
        address=manager_address,
        chain=chain_id,
        kind="uniswap_v4",
        state_view=None,
        exchange_id=exchange_id,
    )
    del writer
    with sqlite_connection(database_path) as connection:
        manager_row = connection.execute(
            "SELECT id FROM pool_managers WHERE chain = ? AND address = ? COLLATE NOCASE",
            (chain_id, manager_address),
        ).fetchone()
        manager_id = int(manager_row[0])
        for pool_hash, currency0, currency1, hooks, fee in pools:
            currency0_id = _get_or_create_token(connection, chain_id, currency0)
            currency1_id = _get_or_create_token(connection, chain_id, currency1)
            hooks_address = get_checksum_address(hooks)
            managed_id = int(
                connection.execute(
                    "INSERT INTO managed_pools (kind, manager_id) VALUES ('uniswap_v4', ?) "
                    "RETURNING id",
                    (manager_id,),
                ).fetchone()[0]
            )
            canonical_hash = pool_hash.lower()
            connection.execute(
                "INSERT INTO managed_pool_identities (managed_pool_id, manager_id, pool_hash) "
                "VALUES (?, ?, ?) ON CONFLICT(managed_pool_id) DO UPDATE SET "
                "manager_id = excluded.manager_id, pool_hash = excluded.pool_hash",
                (managed_id, manager_id, canonical_hash),
            )
            connection.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, "
                "currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, 60) "
                "ON CONFLICT(managed_pool_id) DO UPDATE SET pool_hash = excluded.pool_hash, "
                "hooks = excluded.hooks, currency0_id = excluded.currency0_id, "
                "currency1_id = excluded.currency1_id, fee_currency0 = excluded.fee_currency0, "
                "fee_currency1 = excluded.fee_currency1, "
                "fee_denominator = excluded.fee_denominator, tick_spacing = excluded.tick_spacing",
                (
                    managed_id,
                    canonical_hash,
                    hooks_address,
                    currency0_id,
                    currency1_id,
                    fee,
                    fee,
                    fee_denominator,
                ),
            )


def seed_liquidity_positions(
    database_path: Path,
    rows: Sequence[tuple[int, int, int]],
    *,
    chain_id: int = 1,
    pool_address: str | None = None,
    pool_hash: str | None = None,
    stamp: tuple[int, int] | None = None,
) -> None:
    """Seed a pool's committed liquidity rows + update marker.

    ``rows`` are ``(tick, liquidity_net, liquidity_gross)`` triples written

    verbatim into the family's position table — the fixture states a KNOWN map,

    it never re-derives one (the apply math is the core's, and a test that

    feeds the core its own output proves nothing). ``stamp`` is the pool's

    ``(liquidity_update_block, liquidity_update_log_index)`` marker, written

    when given.

    Exactly one of ``pool_address`` (V3) / ``pool_hash`` (V4) names the pool.

    """

    if (pool_address is None) == (pool_hash is None):
        msg = "seed_liquidity_positions needs exactly one of pool_address / pool_hash"

        raise ValueError(msg)

    with sqlite_connection(database_path) as connection:
        if pool_address is not None:
            pool_id = connection.execute(
                "SELECT id FROM pools WHERE address = ? AND chain = ?",
                (pool_address, chain_id),
            ).fetchone()[0]

            table, id_column, subclass, subclass_column = (
                "liquidity_positions",
                "pool_id",
                "uniswap_v3_pools",
                "pool_id",
            )

        else:
            pool_id = connection.execute(
                "SELECT managed_pool_id FROM uniswap_v4_pools WHERE pool_hash = ?",
                (pool_hash,),
            ).fetchone()[0]

            table, id_column, subclass, subclass_column = (
                "managed_pool_liquidity_positions",
                "managed_pool_id",
                "uniswap_v4_pools",
                "managed_pool_id",
            )

        connection.executemany(
            f"INSERT INTO {table} ({id_column}, tick, liquidity_net, liquidity_gross) "  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query
            "VALUES (?, ?, ?, ?)",
            [(pool_id, tick, str(net), str(gross)) for tick, net, gross in rows],
        )

        if stamp is not None:
            block, log_index = stamp

            connection.execute(
                f"UPDATE {subclass} SET liquidity_update_block = ?, "  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query
                f"liquidity_update_log_index = ? WHERE {subclass_column} = ?",
                (block, log_index, pool_id),
            )
