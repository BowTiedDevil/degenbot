"""Parity + delegation tests for the V3/V4 snapshot DB seam.

Driven by the frozen ``parity_expected.json` oracle (dumped from the prior
legacy reader-backed ``DatabaseSnapshot``) + the committed ``parity.db`
fixture: the Rust-backed ``DatabaseSnapshot`` produces identical liquidity
results to the frozen legacy reader oracle. Plus round-trip tests pinning that
each PUBLIC read answers from the ONE engine aggregate it is declared against,
by value: a door re-pointed at another family's read changes the value or the
key shape, never just a call name.

The engine handle acquires its single chain observation over the endpoint it is
handed before it opens ``SQLite``, so a local fake endpoint answers the head
pair and the whole module stays offline. The observation tests assert that
acquisition happens before the database is opened and that every later read
answers from the observation the handle already holds.
"""

import json
import pathlib
import shutil
from collections.abc import Callable, Iterator

import pytest

from degenbot.checksum_cache import get_checksum_address
from degenbot.db import DatabaseSnapshot as EngineSnapshot
from degenbot.uniswap.v3_snapshot import DatabaseSnapshot as V3DatabaseSnapshot
from degenbot.uniswap.v4_snapshot import DatabaseSnapshot as V4DatabaseSnapshot
from tests.helpers.database import (
    seed_liquidity_positions,
    seed_v3_topology,
    sqlite_connection,
)
from tests.helpers.fake_head_node import FakeHeadNode

FIXTURE_DIR = pathlib.Path("rust/crates/foundation/degenbot-db/tests/fixtures")
DB_PATH = FIXTURE_DIR / "parity.db"
EXPECTED_PATH = FIXTURE_DIR / "parity_expected.json"
CHAIN = 8453


def _expected() -> dict:
    return json.loads(EXPECTED_PATH.read_text())


def _rpc_env(node: FakeHeadNode) -> dict[str, str]:
    return {f"DEGENBOT_RPC_CHAINID_{node.chain_id}": node.url}


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The endpoint the engine handle's one chain observation is minted from."""
    fake = FakeHeadNode(chain_id=CHAIN)
    try:
        yield fake
    finally:
        fake.close()


@pytest.fixture
def database(tmp_path: pathlib.Path) -> pathlib.Path:
    """A writable copy of the frozen fixture.

    A read session takes shared maintenance participation, which creates a lock
    file beside the database, so the committed fixture itself is never touched.
    The copy's Discovered cursors are stamped ready at the oracle's expected
    newest-block values so the derived per-pool anchor matches the frozen
    oracle without rewriting the committed fixture.
    """
    copy = tmp_path / DB_PATH.name
    shutil.copyfile(DB_PATH, copy)
    expected = _expected()
    marker = f"0x{'11' * 32}"
    with sqlite_connection(copy) as connection:
        connection.execute(
            "INSERT OR REPLACE INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             SELECT 'pool', p.id, p.exchange_id, 'ready', ?, ?, ?, ? \
             FROM pools p JOIN exchanges e ON e.id = p.exchange_id WHERE e.chain_id = ?",
            (
                expected["v3_newest_block"],
                marker,
                expected["v3_newest_block"],
                marker,
                CHAIN,
            ),
        )
        connection.execute(
            "INSERT OR REPLACE INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             SELECT 'managed_pool', mp.id, pm.exchange_id, 'ready', ?, ?, ?, ? \
             FROM managed_pools mp \
             JOIN pool_managers pm ON pm.id = mp.manager_id \
             JOIN exchanges e ON e.id = pm.exchange_id WHERE e.chain_id = ?",
            (
                expected["v4_newest_block"],
                marker,
                expected["v4_newest_block"],
                marker,
                CHAIN,
            ),
        )
    return copy


def _mark_pool_cursor_ready(
    database_path: pathlib.Path,
    *,
    chain_id: int = CHAIN,
    pool_address: str,
    block: int,
    synced_through: int | None = None,
) -> None:
    """Mark one V3 pool's per-pool cursor ready with complete coverage evidence."""
    marker = f"0x{'22' * 32}"
    synced = block if synced_through is None else synced_through
    with sqlite_connection(database_path) as connection:
        connection.execute(
            "INSERT OR REPLACE INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             SELECT 'pool', id, exchange_id, 'ready', ?, ?, ?, ? \
             FROM pools WHERE address = ? AND chain = ?",
            (block, marker, synced, marker, pool_address, chain_id),
        )


@pytest.fixture
def governed(
    governed_holder: Callable[[dict[str, str]], None],
    node: FakeHeadNode,
) -> None:
    """Govern the suite's config holder onto the fake endpoint."""
    governed_holder(_rpc_env(node))


@pytest.fixture
def engine(node: FakeHeadNode, database: pathlib.Path) -> EngineSnapshot:
    return EngineSnapshot(chain_id=CHAIN, database_path=str(database), rpc_url=node.url)


@pytest.fixture
def v3_snapshot(governed: None, database: pathlib.Path) -> Iterator[V3DatabaseSnapshot]:
    snapshot = V3DatabaseSnapshot(chain_id=CHAIN, database_path=database)
    try:
        yield snapshot
    finally:
        snapshot.close()


@pytest.fixture
def v4_snapshot(governed: None, database: pathlib.Path) -> Iterator[V4DatabaseSnapshot]:
    snapshot = V4DatabaseSnapshot(chain_id=CHAIN, database_path=database)
    try:
        yield snapshot
    finally:
        snapshot.close()


# ── parity: Rust-backed reads == frozen legacy reader oracle ─────────


class TestV3SnapshotParity:
    """V3 DatabaseSnapshot (Rust-backed) matches the frozen legacy reader oracle."""

    def test_get_newest_block(self, v3_snapshot: V3DatabaseSnapshot) -> None:
        """get_newest_block matches the oracle."""
        assert v3_snapshot.get_newest_block() == _expected()["v3_newest_block"]

    def test_get_pools(self, v3_snapshot: V3DatabaseSnapshot) -> None:
        """get_pools matches the oracle."""
        assert v3_snapshot.get_pools() == set(_expected()["v3_pools"])

    def test_get_all_liquidity_maps(self, v3_snapshot: V3DatabaseSnapshot) -> None:
        """get_all_liquidity_maps matches the oracle tick tuples."""
        oracle = _expected()["v3_all_liquidity_maps"]
        rust = v3_snapshot.get_all_liquidity_maps()
        # Both keyed by address; compare the per-tick (gross, net) int tuples.
        assert set(rust) == set(oracle)
        for addr, ticks in oracle.items():
            assert {int(t): tuple(map(int, v)) for t, v in ticks.items()} == rust[addr]

    def test_get_liquidity_map_match_oracle(self, v3_snapshot: V3DatabaseSnapshot) -> None:
        """get_liquidity_map returns pydantic LiquidityAtTick rows matching the oracle."""
        oracle = _expected()["v3_liquidity_map"]
        if oracle is None:
            pytest.skip("oracle has no V3 liquidity map")
        addr = _expected()["v3_pool_address"]
        result = v3_snapshot.get_liquidity_map(addr)
        assert result is not None
        # The word-VALUE machinery is retired: the DB stores no per-word bitmap
        # (the ``initialization_maps`` tables are dropped), so the seam emits a
        # WORD-KEY set that is empty for every DB-backed pool.
        assert result["tick_bitmap"] == set()
        # The tick values are pydantic models (attribute access) — proves the
        # seam wraps into LiquidityAtTick(**entry).
        for tick, entry in result["tick_data"].items():
            exp = oracle["tick_data"][str(tick)]
            assert int(entry.liquidity_gross) == int(exp["liquidity_gross"])
            assert int(entry.liquidity_net) == int(exp["liquidity_net"])

    def test_ticks_carry_the_pool_s_own_update_block(
        self, engine: EngineSnapshot, v3_snapshot: V3DatabaseSnapshot
    ) -> None:
        """Every tick is stamped from the pool snapshot's own update block."""
        addr = _expected()["v3_pool_address"]
        update_block = engine.get_pool_snapshot_v3(addr)["update_block"]
        result = v3_snapshot.get_liquidity_map(addr)
        assert result is not None
        assert {entry.block for entry in result["tick_data"].values()} == {update_block}


class TestV4SnapshotParity:
    """V4 DatabaseSnapshot (Rust-backed) matches the frozen legacy reader oracle."""

    def test_get_newest_block(self, v4_snapshot: V4DatabaseSnapshot) -> None:
        """get_newest_block matches the oracle."""
        assert v4_snapshot.get_newest_block() == _expected()["v4_newest_block"]

    def test_get_pools(self, v4_snapshot: V4DatabaseSnapshot) -> None:
        """get_pools matches the oracle."""
        assert v4_snapshot.get_pools() == set(_expected()["v4_pools"])

    def test_get_all_liquidity_maps(self, v4_snapshot: V4DatabaseSnapshot) -> None:
        """get_all_liquidity_maps matches the oracle tick tuples."""
        oracle_entries = _expected()["v4_all_liquidity_maps"]
        rust = v4_snapshot.get_all_liquidity_maps()
        rust_keys = set(rust)  # (pm_addr, pool_hash)
        for entry in oracle_entries:
            key = (entry["pool_manager"], entry["pool_hash"])
            assert key in rust_keys, f"missing V4 all-maps key {key}"
            rust_ticks = rust[key]
            assert {int(t): tuple(map(int, v)) for t, v in entry["ticks"].items()} == rust_ticks

    def test_get_liquidity_map_carries_the_pool_s_own_update_block(
        self, engine: EngineSnapshot, v4_snapshot: V4DatabaseSnapshot
    ) -> None:
        """The V4 pool's map is stamped from its own update block."""
        manager = _expected()["v4_pool_manager"]
        pool_hash = _expected()["v4_pool_hash"]
        update_block = engine.get_pool_snapshot_v4(manager, pool_hash)["update_block"]
        result = v4_snapshot.get_liquidity_map(manager, pool_hash)
        assert result is not None
        assert result["tick_bitmap"] == set()
        assert {entry.block for entry in result["tick_data"].values()} == {update_block}


# ── delegation: each public read round-trips its engine aggregate ──────────


class TestSnapshotDelegation:
    """The Python DatabaseSnapshot answers from the engine's own aggregates.

    The family declares its Rust doors once (``DatabaseSnapshotSeams``), so the
    public read and the engine's aggregate are the two sides of one delegation:
    equality proves the declared door is the family's AND pins what the facade
    adds on top (V3's checksum normalization of stored pool keys).
    """

    def test_get_newest_block_round_trips_the_chain_aggregate(
        self, v3_snapshot: V3DatabaseSnapshot, engine: EngineSnapshot
    ) -> None:
        """get_newest_block returns the chain aggregate's newest-block arm."""
        newest = engine.get_chain_snapshot_v3()["newest_block"]
        assert newest is not None, "the fixture holds a V3 update block"
        assert v3_snapshot.get_newest_block() == newest

    def test_get_pools_round_trips_the_chain_aggregate(
        self, v3_snapshot: V3DatabaseSnapshot, engine: EngineSnapshot
    ) -> None:
        """get_pools returns the chain aggregate's pool set, checksum-normalized."""
        pools = engine.get_chain_snapshot_v3()["pools"]
        assert pools, "the fixture holds V3 pools; an empty read proves nothing"
        assert v3_snapshot.get_pools() == {get_checksum_address(pool) for pool in pools}

    def test_get_all_liquidity_maps_round_trips_the_bulk_aggregate(
        self, v3_snapshot: V3DatabaseSnapshot, engine: EngineSnapshot
    ) -> None:
        """get_all_liquidity_maps returns the bulk aggregate's maps."""
        assert (
            v3_snapshot.get_all_liquidity_maps()
            == engine.get_chain_liquidity_snapshot_v3()["liquidity_maps"]
        )

    def test_the_metadata_door_carries_no_maps(self, engine: EngineSnapshot) -> None:
        """The cheap chain door answers the clock and membership only."""
        metadata = engine.get_chain_snapshot_v3()
        bulk = engine.get_chain_liquidity_snapshot_v3()

        assert set(metadata) == {"newest_block", "pools"}
        assert set(bulk) == {"chain_id", "liquidity_maps"}
        assert bulk["chain_id"] == CHAIN

    def test_get_liquidity_map_round_trips_the_pool_aggregate(
        self, v3_snapshot: V3DatabaseSnapshot, engine: EngineSnapshot
    ) -> None:
        """get_liquidity_map stamps the pool aggregate's own update block."""
        addr = _expected()["v3_pool_address"]
        pool = engine.get_pool_snapshot_v3(addr)
        assert pool is not None
        result = v3_snapshot.get_liquidity_map(addr)
        assert result is not None
        assert {
            tick: (int(entry.liquidity_gross), int(entry.liquidity_net))
            for tick, entry in result["tick_data"].items()
        } == {
            int(tick): (int(value["liquidity_gross"]), int(value["liquidity_net"]))
            for tick, value in pool["tick_data"].items()
        }
        assert {entry.block for entry in result["tick_data"].values()} == {pool["update_block"]}


# ── the per-pool update-block correction ───────────────────────────────────

SECOND_POOL_ADDRESS = get_checksum_address("0x" + "cf" * 20)
TOKEN0_ADDRESS = get_checksum_address("0x4200000000000000000000000000000000000006")
TOKEN1_ADDRESS = get_checksum_address("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913")
FACTORY_ADDRESS = get_checksum_address("0x248ab47bdb8174285daca662ac4fc41e71660cc5")
FIRST_POOL_ADDRESS = get_checksum_address("0xe13514aacc27a3dfd2ae0db6ada4ef7658c1e435")
EXCHANGE_BLOCK = 9_000
FIRST_POOL_BLOCK = 1_000
SECOND_POOL_BLOCK = 5_000


@pytest.fixture
def two_pool_database(tmp_path: pathlib.Path) -> pathlib.Path:
    """Two V3 pools at different update blocks, landed as one backfill chunk.

    The fixture marks both per-pool cursors ready at the chunk's terminal synced
    coverage after landing the rows, so the derived family anchor matches the
    exchange terminal block.
    """
    database_path = tmp_path / "two_pools.sqlite3"
    seed_v3_topology(
        database_path,
        [
            (FIRST_POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60),
            (SECOND_POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60),
        ],
        chain_id=CHAIN,
        exchange_name="uniswap_v3",
        fee_denominator=10000,
        factory=FACTORY_ADDRESS,
    )
    seed_liquidity_positions(
        database_path,
        [(-120, 10**18, 10**18), (120, -(10**18), 10**18)],
        chain_id=CHAIN,
        pool_address=FIRST_POOL_ADDRESS,
        stamp=(FIRST_POOL_BLOCK, 0),
    )
    seed_liquidity_positions(
        database_path,
        [(-60, 10**17, 10**17), (60, -(10**17), 10**17)],
        chain_id=CHAIN,
        pool_address=SECOND_POOL_ADDRESS,
        stamp=(SECOND_POOL_BLOCK, 0),
    )
    _mark_pool_cursor_ready(
        database_path,
        pool_address=FIRST_POOL_ADDRESS,
        block=FIRST_POOL_BLOCK,
        synced_through=EXCHANGE_BLOCK,
    )
    _mark_pool_cursor_ready(
        database_path,
        pool_address=SECOND_POOL_ADDRESS,
        block=SECOND_POOL_BLOCK,
        synced_through=EXCHANGE_BLOCK,
    )
    return database_path


class TestPerPoolUpdateBlock:
    """Each pool's ticks carry that pool's own block, never one global stamp."""

    def test_two_pools_at_different_blocks_are_not_stamped_with_one_global_value(
        self, governed: None, two_pool_database: pathlib.Path
    ) -> None:
        with V3DatabaseSnapshot(chain_id=CHAIN, database_path=two_pool_database) as snapshot:
            assert snapshot.get_newest_block() == EXCHANGE_BLOCK, (
                "the derived family anchor is the minimum ready per-pool synced coverage"
            )
            first = snapshot.get_liquidity_map(FIRST_POOL_ADDRESS)
            second = snapshot.get_liquidity_map(SECOND_POOL_ADDRESS)

        assert first is not None
        assert second is not None
        assert {entry.block for entry in first["tick_data"].values()} == {FIRST_POOL_BLOCK}
        assert {entry.block for entry in second["tick_data"].values()} == {SECOND_POOL_BLOCK}
        assert EXCHANGE_BLOCK not in {entry.block for entry in first["tick_data"].values()}

    def test_metadata_reads_never_scan_the_liquidity_rows(
        self, governed: None, two_pool_database: pathlib.Path
    ) -> None:
        """A tick that cannot decode fails the bulk read and only the bulk read.

        The metadata tables stay valid, so a clock or membership read that
        answered anyway would prove it consumed a liquidity row it should never
        have touched — the mainnet scan this split exists to avoid.
        """
        with sqlite_connection(two_pool_database) as connection:
            connection.execute(
                "INSERT INTO liquidity_positions "
                "(id, pool_id, tick, liquidity_net, liquidity_gross) VALUES "
                "(99, (SELECT id FROM pools WHERE address = ?), 'not-a-tick', '1', '1')",
                (FIRST_POOL_ADDRESS,),
            )

        with V3DatabaseSnapshot(chain_id=CHAIN, database_path=two_pool_database) as snapshot:
            assert snapshot.get_newest_block() == EXCHANGE_BLOCK
            assert snapshot.get_pools() == {FIRST_POOL_ADDRESS, SECOND_POOL_ADDRESS}
            # The refused accessor's wording is the Rust seam's own; this case
            # pins the refusal type.
            with pytest.raises(ValueError):  # ruff: ignore[pytest-raises-too-broad]
                snapshot.get_all_liquidity_maps()

    def test_the_engine_pool_snapshot_is_the_map_and_its_own_block(
        self, node: FakeHeadNode, two_pool_database: pathlib.Path
    ) -> None:
        engine = EngineSnapshot(
            chain_id=CHAIN, database_path=str(two_pool_database), rpc_url=node.url
        )
        first = engine.get_pool_snapshot_v3(FIRST_POOL_ADDRESS)
        second = engine.get_pool_snapshot_v3(SECOND_POOL_ADDRESS)
        missing = engine.get_pool_snapshot_v3(get_checksum_address("0x" + "77" * 20))

        assert first is not None
        assert second is not None
        assert first["update_block"] == FIRST_POOL_BLOCK
        assert second["update_block"] == SECOND_POOL_BLOCK
        assert first["tick_data"].keys() == {-120, 120}
        assert missing is None

    def test_the_engine_handle_reads_only_its_own_chain_s_rows(
        self, node: FakeHeadNode, tmp_path: pathlib.Path
    ) -> None:
        """One pool address stored on two chains answers per the handle's chain."""
        database_path = tmp_path / "two_chains.sqlite3"
        other_chain = 10
        for chain, factory_block, stamp, ticks in (
            (CHAIN, 100, 1_000, [(-120, 10**18, 10**18), (120, -(10**18), 10**18)]),
            (other_chain, 700, 5_000, [(-60, 10**17, 10**17), (60, -(10**17), 10**17)]),
        ):
            seed_v3_topology(
                database_path,
                [(FIRST_POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60)],
                chain_id=chain,
                exchange_name="uniswap_v3",
                fee_denominator=10000,
                factory=FACTORY_ADDRESS,
            )
            seed_liquidity_positions(
                database_path,
                ticks,
                chain_id=chain,
                pool_address=FIRST_POOL_ADDRESS,
                stamp=(stamp, 0),
            )
            _mark_pool_cursor_ready(
                database_path,
                chain_id=chain,
                pool_address=FIRST_POOL_ADDRESS,
                block=factory_block,
                synced_through=factory_block,
            )

        mainnet = EngineSnapshot(chain_id=CHAIN, database_path=str(database_path), rpc_url=node.url)
        other = EngineSnapshot(
            chain_id=other_chain, database_path=str(database_path), rpc_url=node.url
        )
        absent = EngineSnapshot(chain_id=42_161, database_path=str(database_path), rpc_url=node.url)

        mainnet_pool = mainnet.get_pool_snapshot_v3(FIRST_POOL_ADDRESS)
        other_pool = other.get_pool_snapshot_v3(FIRST_POOL_ADDRESS)
        assert mainnet_pool is not None
        assert other_pool is not None
        assert mainnet_pool["update_block"] == 1_000
        assert other_pool["update_block"] == 5_000
        assert absent.get_pool_snapshot_v3(FIRST_POOL_ADDRESS) is None, (
            "a chain holding no such pool misses instead of falling through"
        )
        assert mainnet.get_chain_snapshot_v3()["newest_block"] == 100
        assert other.get_chain_snapshot_v3()["newest_block"] == 700

    def test_an_unstamped_pool_with_initialized_ticks_refuses(
        self, node: FakeHeadNode, tmp_path: pathlib.Path
    ) -> None:
        """Initialized ticks without their own stamp refuse, never fold to a global block."""
        database_path = tmp_path / "unstamped_ticks.sqlite3"
        seed_v3_topology(
            database_path,
            [(FIRST_POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60)],
            chain_id=CHAIN,
            exchange_name="uniswap_v3",
            fee_denominator=10000,
            factory=FACTORY_ADDRESS,
        )
        seed_liquidity_positions(
            database_path,
            [(-120, 10**18, 10**18)],
            chain_id=CHAIN,
            pool_address=FIRST_POOL_ADDRESS,
        )

        engine = EngineSnapshot(chain_id=CHAIN, database_path=str(database_path), rpc_url=node.url)

        with pytest.raises(
            ValueError,
            match="has initialized liquidity ticks but no liquidity_update_block stamp",
        ):
            engine.get_pool_snapshot_v3(FIRST_POOL_ADDRESS)
        assert engine.get_chain_snapshot_v3()["newest_block"] is None, (
            "no ready per-pool cursor => the derived family anchor is None"
        )

    def test_a_ticks_free_unstamped_pool_reports_no_update_block(
        self, node: FakeHeadNode, tmp_path: pathlib.Path
    ) -> None:
        """A pool with no initialized ticks and no stamp is valid: None, never a global block."""
        database_path = tmp_path / "unstamped_empty.sqlite3"
        seed_v3_topology(
            database_path,
            [(FIRST_POOL_ADDRESS, TOKEN0_ADDRESS, TOKEN1_ADDRESS, 3000, 60)],
            chain_id=CHAIN,
            exchange_name="uniswap_v3",
            fee_denominator=10000,
            factory=FACTORY_ADDRESS,
        )

        engine = EngineSnapshot(chain_id=CHAIN, database_path=str(database_path), rpc_url=node.url)

        snapshot = engine.get_pool_snapshot_v3(FIRST_POOL_ADDRESS)
        assert snapshot is not None
        assert snapshot["tick_data"] == {}
        assert snapshot["update_block"] is None
        assert engine.get_chain_snapshot_v3()["newest_block"] is None, (
            "no ready per-pool cursor => the derived family anchor is None"
        )


# ── the one observation: acquired once, before the database opens ─────────


class TestObservation:
    """The engine handle's one observation is acquired outside the database."""

    def test_construction_acquires_the_head_pair(
        self, node: FakeHeadNode, database: pathlib.Path
    ) -> None:
        """Construction reads the latest/finalized pair before answering reads."""
        engine = EngineSnapshot(chain_id=CHAIN, database_path=str(database), rpc_url=node.url)

        assert sorted(node.tag_reads) == ["finalized", "latest"]
        assert engine.get_chain_snapshot_v3()["newest_block"] is not None

    def test_aggregate_calls_reuse_the_observation(
        self, node: FakeHeadNode, engine: EngineSnapshot
    ) -> None:
        """Repeated aggregate calls issue no further RPC."""
        reads_at_construction = list(node.tag_reads)

        engine.get_chain_snapshot_v3()
        engine.get_pool_snapshot_v3(_expected()["v3_pool_address"])
        engine.get_chain_snapshot_v4()
        engine.get_chain_liquidity_snapshot_v4()
        engine.get_pool_snapshot_v4(_expected()["v4_pool_manager"], _expected()["v4_pool_hash"])

        assert node.tag_reads == reads_at_construction

    def test_observation_acquisition_precedes_the_database_open(
        self, node: FakeHeadNode, tmp_path: pathlib.Path
    ) -> None:
        """The endpoint is read before any SQLite connection exists.

        A database path SQLite cannot open still reports the open failure -- the
        observation it guards was already acquired -- while an unreachable
        endpoint over the same path reports the observation failure, so the
        acquisition is provably the first of the two.
        """
        with pytest.raises(ValueError, match="cannot open database at"):
            EngineSnapshot(chain_id=CHAIN, database_path=str(tmp_path), rpc_url=node.url)
        assert node.tag_reads, "the observation was acquired before the open refused"

        # The case pins that the refusal is NOT the open failure, so no single
        # message pattern can express it.
        with pytest.raises(ValueError) as unreachable:  # ruff: ignore[pytest-raises-too-broad]
            EngineSnapshot(
                chain_id=CHAIN, database_path=str(tmp_path), rpc_url="http://127.0.0.1:1"
            )
        assert "cannot open database at" not in str(unreachable.value)

    def test_the_python_handle_stays_lazy_until_its_first_read(
        self, node: FakeHeadNode, governed: None, database: pathlib.Path
    ) -> None:
        """The public constructor defers the handle, and with it the observation."""
        snapshot = V3DatabaseSnapshot(chain_id=CHAIN, database_path=database)
        try:
            assert node.tag_reads == [], "construction alone opens no handle"
            newest = snapshot.get_newest_block()
            assert sorted(node.tag_reads) == ["finalized", "latest"]
            snapshot.get_all_liquidity_maps()
            snapshot.get_pools()
            assert sorted(node.tag_reads) == ["finalized", "latest"], (
                "the handle reuses its observation for every later read"
            )
            assert newest == _expected()["v3_newest_block"]
        finally:
            snapshot.close()
