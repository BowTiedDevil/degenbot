"""Marker-free read-model seeding shared by the DB fixture generators.

These helpers write token/pool/detail/identity rows through direct SQLite, like
the Python test topology fixtures. They never write legacy exchange liquidity
markers: pool discovery and progress are coordinator-only in Rust/CLI.
"""

from __future__ import annotations

from degenbot.checksum_cache import get_checksum_address

CURSOR_HASH = "0x" + "11" * 32


def _token_id(connection, chain_id: int, address: str) -> int:
    canonical = get_checksum_address(address)
    row = connection.execute(
        "SELECT id FROM erc20_tokens WHERE chain = ? AND address = ? COLLATE NOCASE",
        (chain_id, canonical),
    ).fetchone()
    if row is not None:
        return int(row[0])
    inserted = connection.execute(
        "INSERT INTO erc20_tokens (chain, address) VALUES (?, ?) RETURNING id",
        (chain_id, canonical),
    ).fetchone()
    return int(inserted[0])


def _pool_id(
    connection,
    *,
    chain_id: int,
    exchange_id: int,
    kind: str,
    address: str,
    token0: str,
    token1: str,
) -> int:
    canonical = get_checksum_address(address)
    row = connection.execute(
        "SELECT id FROM pools WHERE chain = ? AND address = ? COLLATE NOCASE",
        (chain_id, canonical),
    ).fetchone()
    if row is not None:
        return int(row[0])
    token0_id = _token_id(connection, chain_id, token0)
    token1_id = _token_id(connection, chain_id, token1)
    inserted = connection.execute(
        "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) "
        "VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
        (canonical, chain_id, kind, token0_id, token1_id, exchange_id),
    ).fetchone()
    return int(inserted[0])


def insert_v2_pool(
    connection,
    *,
    chain_id: int,
    exchange_id: int,
    kind: str,
    address: str,
    token0: str,
    token1: str,
    fee_token0: int,
    fee_token1: int,
    fee_denominator: int,
    stable: bool | None = None,
) -> int:
    pool_id = _pool_id(
        connection,
        chain_id=chain_id,
        exchange_id=exchange_id,
        kind=kind,
        address=address,
        token0=token0,
        token1=token1,
    )
    table = f"{kind}_pools"
    if kind == "aerodrome_v2":
        if stable is None:
            msg = "aerodrome_v2 detail requires stable"
            raise ValueError(msg)
        connection.execute(
            f"INSERT INTO {table} (pool_id, fee_token0, fee_token1, fee_denominator, stable) "
            "VALUES (?, ?, ?, ?, ?) ON CONFLICT(pool_id) DO UPDATE SET "
            "fee_token0 = excluded.fee_token0, fee_token1 = excluded.fee_token1, "
            "fee_denominator = excluded.fee_denominator, stable = excluded.stable",
            (pool_id, fee_token0, fee_token1, fee_denominator, int(stable)),
        )
    else:
        connection.execute(
            f"INSERT INTO {table} (pool_id, fee_token0, fee_token1, fee_denominator) "
            "VALUES (?, ?, ?, ?) ON CONFLICT(pool_id) DO UPDATE SET "
            "fee_token0 = excluded.fee_token0, fee_token1 = excluded.fee_token1, "
            "fee_denominator = excluded.fee_denominator",
            (pool_id, fee_token0, fee_token1, fee_denominator),
        )
    return pool_id


def insert_v3_pool(
    connection,
    *,
    chain_id: int,
    exchange_id: int,
    kind: str,
    address: str,
    token0: str,
    token1: str,
    fee: int,
    tick_spacing: int,
    fee_denominator: int,
) -> int:
    pool_id = _pool_id(
        connection,
        chain_id=chain_id,
        exchange_id=exchange_id,
        kind=kind,
        address=address,
        token0=token0,
        token1=token1,
    )
    table = f"{kind}_pools"
    connection.execute(
        f"INSERT INTO {table} "
        "(pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) "
        "VALUES (?, ?, ?, ?, ?) ON CONFLICT(pool_id) DO UPDATE SET "
        "tick_spacing = excluded.tick_spacing, fee_token0 = excluded.fee_token0, "
        "fee_token1 = excluded.fee_token1, fee_denominator = excluded.fee_denominator",
        (pool_id, tick_spacing, fee, fee, fee_denominator),
    )
    return pool_id


def insert_v4_pool(
    connection,
    *,
    chain_id: int,
    manager_id: int,
    pool_hash: str,
    hooks: str,
    currency0: str,
    currency1: str,
    fee: int,
    fee_denominator: int,
    tick_spacing: int,
) -> int:
    currency0_id = _token_id(connection, chain_id, currency0)
    currency1_id = _token_id(connection, chain_id, currency1)
    inserted = connection.execute(
        "INSERT INTO managed_pools (kind, manager_id) VALUES ('uniswap_v4', ?) RETURNING id",
        (manager_id,),
    ).fetchone()
    managed_id = int(inserted[0])
    canonical_hash = pool_hash.lower()
    connection.execute(
        "INSERT INTO managed_pool_identities (managed_pool_id, manager_id, pool_hash) "
        "VALUES (?, ?, ?)",
        (managed_id, manager_id, canonical_hash),
    )
    connection.execute(
        "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, "
        "currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) "
        "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        (
            managed_id,
            canonical_hash,
            get_checksum_address(hooks),
            currency0_id,
            currency1_id,
            fee,
            fee,
            fee_denominator,
            tick_spacing,
        ),
    )
    return managed_id


def mark_pool_cursor_ready(
    connection,
    *,
    exchange_id: int,
    subject_kind: str,
    subject_id: int,
    block: int,
) -> None:
    connection.execute(
        "INSERT OR REPLACE INTO pool_sync_cursors "
        "(subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, "
        "synced_through_block, synced_through_hash) "
        "VALUES (?, ?, ?, 'ready', ?, ?, ?, ?)",
        (
            subject_kind,
            subject_id,
            exchange_id,
            block,
            CURSOR_HASH,
            block,
            CURSOR_HASH,
        ),
    )
