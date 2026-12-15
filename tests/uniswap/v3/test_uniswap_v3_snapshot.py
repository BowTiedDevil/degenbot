"""V3 liquidity-snapshot read-surface tests over the database source.

The file- and directory-backed JSON snapshot sources were removed: they were
Python-only, with no Rust counterpart (ADR-005 feature parity). The facade's
drain-on-read / merge / event semantics are pinned hermetically by
``tests/uniswap/test_snapshot_facade_semantics.py``; what remains here is the
database source wiring (which routes through the Rust ``degenbot-db`` core
crate) and its read surface.

The database is seeded hermetically from python through the ``degenbot.db``
write seam (exchange upsert -> pool chunk -> liquidity rows -> ready per-pool
cursor): no RPC, no fork, and no shipped database file. The first write op
creates and migrates the schema at the given path; the ready pool cursor
supplies the derived ``newest_block`` anchor the snapshot initializer requires.
"""

from collections.abc import Callable, Iterator
from pathlib import Path

import pytest

from degenbot.checksum_cache import get_checksum_address
from degenbot.constants import ZERO_ADDRESS
from degenbot.db import db_apply_v3_pool_chunk
from degenbot.uniswap.v3_snapshot import DatabaseSnapshot, UniswapV3LiquiditySnapshot
from tests.helpers.database import (
    seed_active_exchange,
    seed_liquidity_positions,
    sqlite_connection,
)
from tests.helpers.fake_head_node import FakeHeadNode
from tests.helpers.seam import V3PoolRowInput

CHAIN_ID = 8453
POOL_ADDRESS = get_checksum_address("0xe13514aacc27a3dfd2ae0db6ada4ef7658c1e435")
TOKEN0_ADDRESS = get_checksum_address("0x4200000000000000000000000000000000000006")
TOKEN1_ADDRESS = get_checksum_address("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913")
FACTORY_ADDRESS = get_checksum_address("0x248ab47bdb8174285daca662ac4fc41e71660cc5")
SEED_BLOCK = 1_000


def _mark_pool_cursor_ready(database_path: Path, pool_address: str, block: int) -> None:
    """Mark a seeded V3 pool ready at ``block`` with complete cursor evidence."""
    marker = f"0x{'11' * 32}"
    with sqlite_connection(database_path) as connection:
        connection.execute(
            "INSERT OR REPLACE INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             SELECT 'pool', id, exchange_id, 'ready', ?, ?, ?, ? \
             FROM pools WHERE address = ? AND chain = ?",
            (block, marker, block, marker, pool_address, CHAIN_ID),
        )


def _seed_exchange(database_path: Path) -> int:
    """Create the schema at the path and an activated cold-boot exchange row."""
    return seed_active_exchange(
        database_path,
        chain_id=CHAIN_ID,
        name="uniswap_v3",
        factory=FACTORY_ADDRESS,
    ).id


def _seed_pool(database_path: Path, exchange_id: int) -> None:
    """Land one V3 pool row as the exchange's first chunk, at ``SEED_BLOCK``."""
    db_apply_v3_pool_chunk(
        database_path=str(database_path),
        chain_id=CHAIN_ID,
        kind="uniswap_v3",
        exchange_id=exchange_id,
        fee_denominator=10000,
        first_block=1,
        terminal_block=SEED_BLOCK,
        rows=[V3PoolRowInput(POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60)],
    )
    # One in-range position (-120..120, 10**18): the two boundary ticks the
    # seeded map carries (gross = the position's liquidity, net = the signed
    # delta at each boundary).
    seed_liquidity_positions(
        database_path,
        [(-120, 10**18, 10**18), (120, -(10**18), 10**18)],
        chain_id=CHAIN_ID,
        pool_address=POOL_ADDRESS,
        stamp=(SEED_BLOCK, 0),
    )
    _mark_pool_cursor_ready(database_path, POOL_ADDRESS, SEED_BLOCK)


@pytest.fixture
def seeded_v3_database(tmp_path: Path) -> Path:
    database_path = tmp_path / "seeded_v3.sqlite3"
    _seed_pool(database_path, _seed_exchange(database_path))
    return database_path


@pytest.fixture
def empty_v3_database(tmp_path: Path) -> Path:
    """A ready V3 snapshot with no liquidity rows (maps miss for any pool)."""
    database_path = tmp_path / "empty_v3.sqlite3"
    exchange_id = _seed_exchange(database_path)
    db_apply_v3_pool_chunk(
        database_path=str(database_path),
        chain_id=CHAIN_ID,
        kind="uniswap_v3",
        exchange_id=exchange_id,
        fee_denominator=10000,
        first_block=1,
        terminal_block=SEED_BLOCK,
        rows=[V3PoolRowInput(POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60)],
    )
    _mark_pool_cursor_ready(database_path, POOL_ADDRESS, SEED_BLOCK)
    return database_path


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The endpoint the source's lazily-opened handle observes its chain on."""
    fake = FakeHeadNode(chain_id=CHAIN_ID)
    try:
        yield fake
    finally:
        fake.close()


@pytest.fixture
def governed(governed_holder: Callable[[dict[str, str]], None], node: FakeHeadNode) -> None:
    """Govern the suite's config holder onto the fake endpoint."""
    governed_holder({f"DEGENBOT_RPC_CHAINID_{CHAIN_ID}": node.url})


@pytest.fixture
def base_snapshot_from_database(
    governed: None, seeded_v3_database: Path
) -> Iterator[UniswapV3LiquiditySnapshot]:
    source = DatabaseSnapshot(chain_id=CHAIN_ID, database_path=seeded_v3_database)
    try:
        yield UniswapV3LiquiditySnapshot(source=source)
    finally:
        source.close()


def test_fetch_pool_from_database_snapshot(
    base_snapshot_from_database: UniswapV3LiquiditySnapshot,
):
    assert base_snapshot_from_database.tick_bitmap(POOL_ADDRESS) is not None
    assert base_snapshot_from_database.tick_data(POOL_ADDRESS) is not None
    assert POOL_ADDRESS in base_snapshot_from_database.pools


def test_liquidity_map_is_none_for_missing_pools(governed: None, empty_v3_database: Path):
    source = DatabaseSnapshot(chain_id=CHAIN_ID, database_path=empty_v3_database)
    try:
        snapshot = UniswapV3LiquiditySnapshot(source=source)
        assert snapshot.tick_bitmap(ZERO_ADDRESS) is None
        assert snapshot.tick_data(ZERO_ADDRESS) is None
    finally:
        source.close()
