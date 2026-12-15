"""Tests for path-explicit Rust-backed database snapshots.

The source opens its Rust handle lazily, and that handle acquires one chain
observation over the chain's configured endpoint before it opens ``SQLite``.
A local fake endpoint answers the head pair, so the module stays offline; the
explicit path stays the authority for the handle's database.
"""

import pathlib
from collections.abc import Callable, Iterator

import pytest

from degenbot.checksum_cache import get_checksum_address
from degenbot.db import db_apply_v3_pool_chunk, db_upgrade_database
from degenbot.uniswap.v3_snapshot import DatabaseSnapshot as V3DatabaseSnapshot
from degenbot.uniswap.v4_snapshot import DatabaseSnapshot as V4DatabaseSnapshot
from tests.helpers.database import seed_active_exchange, sqlite_connection
from tests.helpers.fake_head_node import FakeHeadNode
from tests.helpers.seam import V3PoolRowInput

CHAIN = 1
EXCHANGE_BLOCK = 18_000_000
POOL_ADDRESS = get_checksum_address("0x" + "11" * 20)
TOKEN0_ADDRESS = get_checksum_address("0x" + "22" * 20)
TOKEN1_ADDRESS = get_checksum_address("0x" + "33" * 20)


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The endpoint the lazily-opened handle's observation is minted from."""
    fake = FakeHeadNode(chain_id=CHAIN)
    try:
        yield fake
    finally:
        fake.close()


@pytest.fixture
def governed(governed_holder: Callable[[dict[str, str]], None], node: FakeHeadNode) -> None:
    """Govern the suite's config holder onto the fake endpoint."""
    governed_holder({f"DEGENBOT_RPC_CHAINID_{CHAIN}": node.url})


def _create_database_with_exchange(db_path: pathlib.Path) -> None:
    """Create one ready V3 snapshot anchored at ``EXCHANGE_BLOCK``.

    A per-pool ready cursor is the truthful derived ``newest_block`` source;
    the exchange marker alone no longer supplies a snapshot anchor.
    """
    db_upgrade_database(str(db_path))
    exchange_id = seed_active_exchange(
        db_path,
        chain_id=CHAIN,
        name="uniswap_v3",
        factory="0x1F98431c8aD98523631AE4a59f267346ea31F984",
    ).id
    db_apply_v3_pool_chunk(
        database_path=str(db_path),
        chain_id=CHAIN,
        kind="uniswap_v3",
        exchange_id=exchange_id,
        fee_denominator=10000,
        first_block=1,
        terminal_block=EXCHANGE_BLOCK,
        rows=[
            V3PoolRowInput(
                POOL_ADDRESS,
                TOKEN0_ADDRESS,
                TOKEN1_ADDRESS,
                3000,
                60,
            )
        ],
    )
    marker = f"0x{'44' * 32}"
    with sqlite_connection(db_path) as connection:
        connection.execute(
            "INSERT OR REPLACE INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             SELECT 'pool', id, exchange_id, 'ready', ?, ?, ?, ? \
             FROM pools WHERE address = ? AND chain = ?",
            (EXCHANGE_BLOCK, marker, EXCHANGE_BLOCK, marker, POOL_ADDRESS, CHAIN),
        )


class TestV3DatabaseSnapshotExplicitPath:
    def test_constructor_retains_explicit_path(self, tmp_path: pathlib.Path) -> None:
        db_path = tmp_path / "test.db"

        snapshot = V3DatabaseSnapshot(chain_id=CHAIN, database_path=db_path)

        assert snapshot.database_path == db_path
        assert snapshot.chain_id == CHAIN

    def test_context_manager_releases_rust_handle(
        self, governed: None, tmp_path: pathlib.Path
    ) -> None:
        db_path = tmp_path / "test.db"
        _create_database_with_exchange(db_path)

        snapshot = V3DatabaseSnapshot(chain_id=CHAIN, database_path=db_path)
        with snapshot as entered:
            assert entered is snapshot
            assert entered.get_newest_block() == EXCHANGE_BLOCK

        with pytest.raises(RuntimeError, match="closed"):
            snapshot.get_newest_block()
        snapshot.close()

    def test_get_newest_block_reads_via_rust_seam(
        self, governed: None, tmp_path: pathlib.Path
    ) -> None:
        db_path = tmp_path / "test.db"
        _create_database_with_exchange(db_path)

        with V3DatabaseSnapshot(chain_id=CHAIN, database_path=db_path) as snapshot:
            assert snapshot.get_newest_block() == EXCHANGE_BLOCK


class TestV4DatabaseSnapshotExplicitPath:
    def test_constructor_retains_explicit_path(self, tmp_path: pathlib.Path) -> None:
        db_path = tmp_path / "test.db"

        snapshot = V4DatabaseSnapshot(chain_id=CHAIN, database_path=db_path)

        assert snapshot.database_path == db_path
        assert snapshot.chain_id == CHAIN
