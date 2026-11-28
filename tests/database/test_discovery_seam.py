"""Python-side parity test for the pool discovery writers seam.

Builds a fresh Alembic-stamped SQLite DB, seeds an exchange + a PoolManager,
then applies a `PoolCreated` event sequence through the Python
`updater/pool_updater_configs.py::update_v2/v3/v4_pools` shells (now delegating to
the Rust `db_upsert_v2/v3/v4_pools` seam) + asserts the resulting
`pools` / per-subclass / `managed_pools` / `uniswap_v4_pools` / `erc20_tokens`
rows + the `ExchangeTable.last_update_block` stamp match the expected
polymorphic-insert state.

The Rust-internal trajectory is pinned by `rust/crates/foundation/degenbot-db/tests/
discovery_parity.rs` (8 tests); this test proves the Python shell decode +
delegation reach the same Rust result end-to-end (the V2/V3 `PoolCreated`
ABI topic/data decode, the V4 `pool_hash`/`hooks` decode, the Aerodrome stable
flag, + the exchange stamp).
"""

from __future__ import annotations

import sqlite3
from typing import TYPE_CHECKING

import pytest

from degenbot.abi import encode as abi_encode
from degenbot.checksum_cache import get_checksum_address
from degenbot.db import (
    DatabaseChainReader,
    ExchangeRow,
    db_advance_pool_cursor,
    db_apply_v2_pool_chunk,
    db_set_exchange_active,
    db_upgrade_database,
    db_upsert_exchange,
    db_upsert_pool_manager,
)
from degenbot.types.rpc_types import LogReceipt
from degenbot.updater import V2PoolRowInput, V3PoolRowInput, V4PoolRowInput
from degenbot.updater.pool_updater_configs import (
    PoolUpdateRequest,
    V2PoolUpdateConfig,
    V3PoolUpdateConfig,
    V4PoolUpdateConfig,
    update_v2_pools,
    update_v3_pools,
    update_v4_pools,
)
from degenbot.utils.bytes import to_bytes
from tests.helpers.database import seed_active_exchange, sqlite_connection
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    import pathlib
    from collections.abc import Callable, Iterator

    from tests.helpers.seam import ChecksummedAddress


CHAIN = 1
UNISWAP_V2_FACTORY: ChecksummedAddress = get_checksum_address("0x" + "f" * 40)
V2_POOL_MANAGER_ADDRESS: ChecksummedAddress = get_checksum_address("0x" + "b" * 40)
V4_POOL_HASH = "0x" + "c" * 64

V2_POOL_CREATED_TOPIC = to_bytes(
    "0x0d3648bd0f6ba80134a33ba9275ac585d9d315f0ad8355cddefde31afa28d0e9",
)
V3_POOL_CREATED_TOPIC = to_bytes(
    "0x783cca1c0412dd0d695e784568c96da2e9c22ff989357a2e8b1d9b2b4e6b7118",
)
V4_POOL_CREATED_TOPIC = to_bytes(
    "0xdd466e674ea557f56295e2d0218a125ea4b4f0f6f3307b95f85e6110838d6438",
)


def _v2_pool_created_log(
    pool_address: ChecksummedAddress,
    token0: ChecksummedAddress,
    token1: ChecksummedAddress,
    *,
    stable: bool = False,
) -> LogReceipt:
    return LogReceipt(  # type: ignore[typeddict-item]
        {
            "blockNumber": 100,
            "logIndex": 0,
            "address": UNISWAP_V2_FACTORY,
            "topics": [
                V2_POOL_CREATED_TOPIC,
                bytes.fromhex(token0[2:].rjust(64, "0")),
                bytes.fromhex(token1[2:].rjust(64, "0")),
                to_bytes(abi_encode(["bool"], [stable])),
            ],
            "data": to_bytes(
                abi_encode(["address", "uint256"], [pool_address, 0]),
            ),
        }
    )


def _v3_pool_created_log(
    pool_address: ChecksummedAddress,
    token0: ChecksummedAddress,
    token1: ChecksummedAddress,
    fee: int,
    tick_spacing: int,
) -> LogReceipt:
    return LogReceipt(  # type: ignore[typeddict-item]
        {
            "blockNumber": 100,
            "logIndex": 1,
            "address": UNISWAP_V2_FACTORY,
            "topics": [
                V3_POOL_CREATED_TOPIC,
                bytes.fromhex(token0[2:].rjust(64, "0")),
                bytes.fromhex(token1[2:].rjust(64, "0")),
                to_bytes(abi_encode(["uint24"], [fee])),
            ],
            # V3 PoolCreated data: (int24 tick_spacing, address pool_address)
            "data": to_bytes(
                abi_encode(["int24", "address"], [tick_spacing, pool_address]),
            ),
        }
    )


def _v4_pool_created_log(
    pool_hash: str,
    currency0: ChecksummedAddress,
    currency1: ChecksummedAddress,
    fee: int,
    tick_spacing: int,
    hooks: ChecksummedAddress,
) -> LogReceipt:
    return LogReceipt(  # type: ignore[typeddict-item]
        {
            "blockNumber": 100,
            "logIndex": 2,
            "address": V2_POOL_MANAGER_ADDRESS,
            "topics": [
                V4_POOL_CREATED_TOPIC,
                to_bytes(bytes.fromhex(pool_hash[2:])),
                bytes.fromhex(currency0[2:].rjust(64, "0")),
                bytes.fromhex(currency1[2:].rjust(64, "0")),
            ],
            # V4 PoolCreated data: (uint24 fee, int24 tick_spacing, address hooks)
            "data": to_bytes(
                abi_encode(["uint24", "int24", "address"], [fee, tick_spacing, hooks]),
            ),
        }
    )


class _StubProvider:
    """Minimal provider shim carrying just `chain_id` (the shells read it)."""

    chain_id = CHAIN


def _events_fn_factory(events: list[LogReceipt]) -> Callable[..., list[LogReceipt]]:
    """Build a `get_events_fn` stub returning `events` (ignores filters)."""

    def _fn(*, provider, start_block, end_block, address, event_hash):
        return events

    return _fn


def _seed_db(db_path: pathlib.Path) -> tuple[int, int]:
    """Create + seed a fresh DB with a V2 exchange + a V4 PoolManager.

    Each exchange is activated at the cold-boot cursor, so the first chunk a
    request lands begins at its own start block. Returns
    `(exchange_id, pool_manager_id)` for the assert phase.
    """
    db_upgrade_database(str(db_path))
    exchange = seed_active_exchange(
        db_path,
        chain_id=CHAIN,
        name="uniswap_v2",
        factory=UNISWAP_V2_FACTORY,
    )
    exchange_v4 = seed_active_exchange(
        db_path,
        chain_id=CHAIN,
        name="uniswap_v4",
        factory=V2_POOL_MANAGER_ADDRESS,
    )
    pool_manager = db_upsert_pool_manager(
        database_path=str(db_path),
        address=V2_POOL_MANAGER_ADDRESS,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=None,
        exchange_id=exchange_v4.id,
    )
    return exchange.id, pool_manager.id


@pytest.fixture
def seeded_db(tmp_path: pathlib.Path) -> pathlib.Path:
    db_path = tmp_path / "discovery.db"
    _seed_db(db_path)
    db_path.chmod(0o644)
    return db_path


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The loopback endpoint an exact-row read acquires its observation from."""
    fake = FakeHeadNode(chain_id=CHAIN)
    try:
        yield fake
    finally:
        fake.close()


def _reader(db_path: pathlib.Path, chain_id: int, node: FakeHeadNode) -> DatabaseChainReader:
    return DatabaseChainReader(str(db_path), chain_id, node.url)


def _seed_exchange(db_path: pathlib.Path, name: str) -> ExchangeRow:
    """Get-or-create + activate a fresh exchange at its cold-boot cursor."""
    return seed_active_exchange(db_path, chain_id=CHAIN, name=name, factory=UNISWAP_V2_FACTORY)


def test_update_v2_pools_shell_routes_through_rust(
    seeded_db: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """The V2 shell decodes a `PoolCreated` event + delegates to the Rust seam;
    the resulting `pools` base + `uniswap_v2_pools` detail rows match the
    expected polymorphic insert."""
    pool_addr = get_checksum_address("0x" + "1" * 40)
    token0 = get_checksum_address("0x" + "a" * 40)
    token1 = get_checksum_address("0x" + "2" * 40)
    events = [_v2_pool_created_log(pool_addr, token0, token1, stable=False)]
    config = V2PoolUpdateConfig(
        name="uniswap_v2",
        event_hash=V2_POOL_CREATED_TOPIC,
        fee_token0=3,
        fee_token1=3,
        fee_denominator=1000,
    )

    exchange = _reader(seeded_db, CHAIN, node).get_exchange_by_name("uniswap_v2")
    assert exchange is not None

    update_v2_pools(
        PoolUpdateRequest(
            provider=_StubProvider(),  # type: ignore[arg-type]
            start_block=100,
            end_block=100,
            exchange=exchange,
            database_path=str(seeded_db),
            config=config,
            get_events_fn=_events_fn_factory(events),
        )
    )

    with sqlite_connection(seeded_db) as connection:
        connection.row_factory = sqlite3.Row
        pool = connection.execute("SELECT * FROM pools").fetchone()
        assert pool is not None
        assert pool["kind"] == "uniswap_v2"
        assert pool["address"] == pool_addr
        assert pool["chain"] == CHAIN
        assert pool["exchange_id"] is not None
        tokens = connection.execute("SELECT id, address FROM erc20_tokens ORDER BY id").fetchall()
        assert [token["address"] for token in tokens] == [token0, token1]
        assert pool["token0_id"] == tokens[0]["id"]
        assert pool["token1_id"] == tokens[1]["id"]


def test_update_v2_aerodrome_stable_flag(seeded_db: pathlib.Path) -> None:
    """Aerodrome-style V2 config (stable flag, no RPC) decodes `stable` from
    topics[3] + the Rust seam writes the `aerodrome_v2_pools.stable` column."""
    pool_addr = get_checksum_address("0x" + "3" * 40)
    token0 = get_checksum_address("0x" + "a" * 40)
    token1 = get_checksum_address("0x" + "2" * 40)
    events = [_v2_pool_created_log(pool_addr, token0, token1, stable=True)]
    config = V2PoolUpdateConfig(
        name="aerodrome_v2",
        event_hash=V2_POOL_CREATED_TOPIC,
        fee_token0=0,
        fee_token1=0,
        fee_denominator=10_000,
        has_stable_flag=True,
    )

    exchange = seed_active_exchange(
        seeded_db,
        chain_id=CHAIN,
        name="aerodrome_v2",
        factory=UNISWAP_V2_FACTORY,
    )

    update_v2_pools(
        PoolUpdateRequest(
            provider=_StubProvider(),  # type: ignore[arg-type]
            start_block=100,
            end_block=100,
            exchange=exchange,
            database_path=str(seeded_db),
            config=config,
            get_events_fn=_events_fn_factory(events),
        )
    )

    import sqlite3

    conn = sqlite3.connect(str(seeded_db))
    try:
        kind = conn.execute("SELECT kind FROM pools").fetchone()[0]
        assert kind == "aerodrome_v2"
        stable = conn.execute("SELECT stable FROM aerodrome_v2_pools").fetchone()[0]
        assert stable == 1
    finally:
        conn.close()


def test_update_v3_pools_shell_routes_through_rust(seeded_db: pathlib.Path) -> None:
    """The V3 shell decodes fee/tick_spacing from the `PoolCreated` event +
    delegates; the resulting `uniswap_v3_pools` detail row matches."""
    pool_addr = get_checksum_address("0x" + "5" * 40)
    token0 = get_checksum_address("0x" + "a" * 40)
    token1 = get_checksum_address("0x" + "2" * 40)
    events = [_v3_pool_created_log(pool_addr, token0, token1, fee=500, tick_spacing=10)]
    config = V3PoolUpdateConfig(
        name="uniswap_v3",
        event_hash=V3_POOL_CREATED_TOPIC,
        fee_denominator=1_000_000,
    )

    exchange = seed_active_exchange(
        seeded_db,
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=UNISWAP_V2_FACTORY,
    )

    update_v3_pools(
        PoolUpdateRequest(
            provider=_StubProvider(),  # type: ignore[arg-type]
            start_block=100,
            end_block=100,
            exchange=exchange,
            database_path=str(seeded_db),
            config=config,
            get_events_fn=_events_fn_factory(events),
        )
    )

    import sqlite3

    conn = sqlite3.connect(str(seeded_db))
    try:
        kind = conn.execute("SELECT kind FROM pools").fetchone()[0]
        assert kind == "uniswap_v3"
        _, ts, lub, lui, f0, f1, fden = conn.execute(
            "SELECT pool_id, tick_spacing, liquidity_update_block, "
            "liquidity_update_log_index, fee_token0, fee_token1, fee_denominator "
            "FROM uniswap_v3_pools"
        ).fetchone()
        assert ts == 10
        assert (f0, f1, fden) == (500, 500, 1_000_000)
        assert lub is None
        assert lui is None
    finally:
        conn.close()


def test_update_v4_pools_shell_routes_through_rust(
    seeded_db: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """The V4 shell resolves the manager via `exchange.factory` (no inline
    `PoolManagerTable` read) + delegates; the resulting `managed_pools` base +
    `uniswap_v4_pools` detail rows match."""
    currency0 = get_checksum_address("0x" + "a" * 40)
    currency1 = get_checksum_address("0x" + "2" * 40)
    hooks = get_checksum_address("0x" + "0" * 40)
    events = [
        _v4_pool_created_log(
            V4_POOL_HASH,
            currency0,
            currency1,
            fee=3000,
            tick_spacing=60,
            hooks=hooks,
        ),
    ]
    config = V4PoolUpdateConfig(
        name="uniswap_v4",
        event_hash=V4_POOL_CREATED_TOPIC,
        fee_denominator=1_000_000,
    )

    exchange = _reader(seeded_db, CHAIN, node).get_exchange_by_name("uniswap_v4")
    assert exchange is not None

    update_v4_pools(
        PoolUpdateRequest(
            provider=_StubProvider(),  # type: ignore[arg-type]
            start_block=100,
            end_block=100,
            exchange=exchange,
            database_path=str(seeded_db),
            config=config,
            get_events_fn=_events_fn_factory(events),
        )
    )

    with sqlite_connection(seeded_db) as connection:
        connection.row_factory = sqlite3.Row
        v4 = connection.execute("SELECT * FROM uniswap_v4_pools").fetchone()
        assert v4 is not None
        assert v4["pool_hash"] == V4_POOL_HASH
        assert v4["hooks"] == hooks
        assert v4["fee_currency0"] == 3000
        assert v4["fee_currency1"] == 3000
        assert v4["fee_denominator"] == 1_000_000
        assert v4["tick_spacing"] == 60
        assert v4["liquidity_update_block"] is None
        assert connection.execute("SELECT COUNT(*) FROM pools").fetchone()[0] == 0


V2_POOL_ADDRESS: ChecksummedAddress = get_checksum_address("0x" + "7" * 40)
V2_TOKEN0: ChecksummedAddress = get_checksum_address("0x" + "a" * 40)
V2_TOKEN1: ChecksummedAddress = get_checksum_address("0x" + "2" * 40)


def _cursor(db_path: pathlib.Path, exchange_id: int) -> tuple[int | None, str]:
    """The exchange's stored marker and cursor origin, read back raw."""
    with sqlite_connection(db_path) as connection:
        marker, origin = connection.execute(
            "SELECT last_update_block, cursor_origin FROM exchanges WHERE id = ?",
            (exchange_id,),
        ).fetchone()
    return marker, origin


def _run_state(db_path: pathlib.Path, exchange_id: int) -> tuple[str, str | None, str, str | None]:
    """The exchange's registry record: lifecycle, stop reason, disposition, error."""
    with sqlite_connection(db_path) as connection:
        return connection.execute(
            "SELECT lifecycle, stop_reason, disposition, last_error "
            "FROM updater_run_registry WHERE projection_key = ?",
            (f"pool-exchange:{CHAIN}:{exchange_id}",),
        ).fetchone()


def _apply_v2_chunk(
    db_path: pathlib.Path,
    exchange_id: int,
    *,
    first_block: int,
    terminal_block: int,
    pool_address: str = V2_POOL_ADDRESS,
) -> None:
    db_apply_v2_pool_chunk(
        database_path=str(db_path),
        chain_id=CHAIN,
        kind="uniswap_v2",
        exchange_id=exchange_id,
        fee_denominator=1000,
        first_block=first_block,
        terminal_block=terminal_block,
        rows=[
            V2PoolRowInput(
                address=pool_address,
                token0_address=V2_TOKEN0,
                token1_address=V2_TOKEN1,
                fee_token0=3,
                fee_token1=3,
            ),
        ],
    )


def test_an_empty_event_batch_still_advances_the_request_range(
    seeded_db: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """A request that created no pool advances to its range end.

    One request is one forward chunk, so an empty batch is a processed range: the
    shell advances the exchange through an empty chunk instead of returning with
    the exchange still pointed at the previous range end.
    """
    exchange = _reader(seeded_db, CHAIN, node).get_exchange_by_name("uniswap_v2")
    assert exchange is not None
    config = V2PoolUpdateConfig(
        name="uniswap_v2",
        event_hash=V2_POOL_CREATED_TOPIC,
        fee_token0=3,
        fee_token1=3,
        fee_denominator=1000,
    )

    update_v2_pools(
        PoolUpdateRequest(
            provider=_StubProvider(),  # type: ignore[arg-type]
            start_block=100,
            end_block=199,
            exchange=exchange,
            database_path=str(seeded_db),
            config=config,
            get_events_fn=_events_fn_factory([]),
        )
    )

    assert _cursor(seeded_db, exchange.id) == (199, "forward")
    with sqlite_connection(seeded_db) as connection:
        assert connection.execute("SELECT COUNT(*) FROM pools").fetchone()[0] == 0


def test_an_empty_chunk_advances_the_exchange_cursor(seeded_db: pathlib.Path) -> None:
    """A range with no pool-creation events still advances through a chunk."""
    exchange = _seed_exchange(seeded_db, "uniswap_v2")

    db_advance_pool_cursor(
        database_path=str(seeded_db),
        chain_id=CHAIN,
        exchange_id=exchange.id,
        first_block=500,
        terminal_block=600,
    )

    assert _cursor(seeded_db, exchange.id) == (600, "forward")
    with sqlite_connection(seeded_db) as connection:
        assert connection.execute("SELECT COUNT(*) FROM pools").fetchone()[0] == 0
    lifecycle, stop_reason, disposition, last_error = _run_state(seeded_db, exchange.id)
    assert (lifecycle, stop_reason, disposition, last_error) == (
        "stopped",
        "target_complete",
        "clean",
        None,
    )


def test_a_negative_height_is_refused_before_any_write(seeded_db: pathlib.Path) -> None:
    """A negative block height is refused loudly, not wrapped into a chunk."""
    exchange = _seed_exchange(seeded_db, "uniswap_v2")

    with pytest.raises(ValueError, match="first_block must be a nonnegative block height"):
        db_advance_pool_cursor(
            database_path=str(seeded_db),
            chain_id=CHAIN,
            exchange_id=exchange.id,
            first_block=-1,
            terminal_block=600,
        )

    assert _cursor(seeded_db, exchange.id) == (None, "cold_boot")


def test_a_height_beyond_the_stored_column_is_refused(seeded_db: pathlib.Path) -> None:
    """A height the backend's integer type cannot carry is refused at the door."""
    exchange = _seed_exchange(seeded_db, "uniswap_v2")

    with pytest.raises(OverflowError):
        db_advance_pool_cursor(
            database_path=str(seeded_db),
            chain_id=CHAIN,
            exchange_id=exchange.id,
            first_block=1,
            terminal_block=2**63,
        )

    assert _cursor(seeded_db, exchange.id) == (None, "cold_boot")


def test_a_refused_apply_leaves_neither_rows_nor_cursor(seeded_db: pathlib.Path) -> None:
    """A batch that trips a constraint rolls back its rows AND its range end."""
    exchange = _seed_exchange(seeded_db, "uniswap_v2")
    _apply_v2_chunk(seeded_db, exchange.id, first_block=1, terminal_block=10)

    with pytest.raises(ValueError, match="UNIQUE constraint failed"):
        _apply_v2_chunk(seeded_db, exchange.id, first_block=11, terminal_block=20)

    assert _cursor(seeded_db, exchange.id) == (10, "forward")
    with sqlite_connection(seeded_db) as connection:
        assert connection.execute("SELECT COUNT(*) FROM pools").fetchone()[0] == 1
        assert connection.execute("SELECT COUNT(*) FROM erc20_tokens").fetchone()[0] == 2
    lifecycle, stop_reason, disposition, last_error = _run_state(seeded_db, exchange.id)
    assert (lifecycle, stop_reason, disposition) == (
        "failed",
        "internal_failure",
        "intervention_required",
    )
    assert last_error is not None
    assert "UNIQUE constraint failed" in last_error


def test_an_overlapping_chunk_is_refused_without_a_dangling_run(
    seeded_db: pathlib.Path,
) -> None:
    """A range that straddles the stored marker is refused, and the refusal is
    recorded as the run's terminal outcome rather than left active."""
    exchange = _seed_exchange(seeded_db, "uniswap_v2")
    _apply_v2_chunk(seeded_db, exchange.id, first_block=1, terminal_block=10)

    with pytest.raises(ValueError, match="does not advance past the stored cursor"):
        db_advance_pool_cursor(
            database_path=str(seeded_db),
            chain_id=CHAIN,
            exchange_id=exchange.id,
            first_block=5,
            terminal_block=20,
        )

    assert _cursor(seeded_db, exchange.id) == (10, "forward")
    lifecycle, stop_reason, disposition, last_error = _run_state(seeded_db, exchange.id)
    assert (lifecycle, stop_reason, disposition) == (
        "failed",
        "internal_failure",
        "intervention_required",
    )
    assert last_error is not None
    assert "does not advance past the stored cursor" in last_error


def test_rows_and_range_end_land_together(seeded_db: pathlib.Path) -> None:
    """One request is one chunk: the pool row and the exchange marker commit
    together, and the run stops clean."""
    exchange = _seed_exchange(seeded_db, "uniswap_v2")

    _apply_v2_chunk(seeded_db, exchange.id, first_block=1, terminal_block=10)

    assert _cursor(seeded_db, exchange.id) == (10, "forward")
    with sqlite_connection(seeded_db) as connection:
        assert connection.execute("SELECT address FROM pools").fetchone()[0] == V2_POOL_ADDRESS
    assert _run_state(seeded_db, exchange.id) == (
        "stopped",
        "target_complete",
        "clean",
        None,
    )


# ---------------------------------------------------------------------
# Exchange write substrate.
# Round-trips the three PyO3 seams over a fresh Alembic-stamped DB:
# `db_upsert_exchange` → `ExchangeRow` (`active=False`); `db_set_exchange_active`
# flips active + a `DatabaseChainReader` reads it back; `db_upsert_pool_manager`
# round-trips + is idempotent.

FACTORY: ChecksummedAddress = get_checksum_address("0x" + "f" * 40)
DEPLOYER: ChecksummedAddress = get_checksum_address("0x" + "d" * 40)
POOL_MANAGER: ChecksummedAddress = get_checksum_address("0x" + "b" * 40)
STATE_VIEW: ChecksummedAddress = get_checksum_address("0x" + "e" * 40)


def test_db_upsert_exchange_inserts_active_false_and_is_idempotent(
    tmp_path: pathlib.Path,
) -> None:
    """`db_upsert_exchange` inserts a new row with `active=False`,
    `last_update_block=None`, factory/deployer round-tripping; the second call
    returns the SAME id (no new insert) with factory/deployer unchanged."""
    db_path = tmp_path / "exchange.db"
    db_upgrade_database(str(db_path))
    db_path.chmod(0o644)

    row = db_upsert_exchange(
        database_path=str(db_path),
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=FACTORY,
        deployer=DEPLOYER,
    )
    assert row.chain_id == CHAIN
    assert row.name == "uniswap_v3"
    assert row.active is False
    assert row.last_update_block is None
    assert row.factory == FACTORY
    assert row.deployer == DEPLOYER

    first_id = row.id

    # second call — even with different factory/deployer args — must return the
    # SAME id, factory/deployer UNCHANGED (no new insert; `active` not touched).
    row2 = db_upsert_exchange(
        database_path=str(db_path),
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=get_checksum_address("0x" + "0" * 40),
        deployer=None,
    )
    assert row2.id == first_id
    assert row2.factory == FACTORY
    assert row2.deployer == DEPLOYER
    assert row2.active is False


def test_db_set_exchange_active_flips_and_a_reader_reads_it_back(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """`db_set_exchange_active` flips active false→true→false; every reader
    read is a fresh session over a new WAL snapshot."""
    db_path = tmp_path / "exchange_active.db"
    db_upgrade_database(str(db_path))
    db_path.chmod(0o644)

    row = db_upsert_exchange(
        database_path=str(db_path),
        chain_id=CHAIN,
        name="uniswap_v2",
        factory=FACTORY,
        deployer=None,
    )
    assert row.active is False

    db_set_exchange_active(
        database_path=str(db_path),
        exchange_id=row.id,
        active=True,
    )
    fetched = _reader(db_path, CHAIN, node).get_exchange(row.id)
    assert fetched is not None
    assert fetched.active is True

    db_set_exchange_active(
        database_path=str(db_path),
        exchange_id=row.id,
        active=False,
    )
    fetched = _reader(db_path, CHAIN, node).get_exchange(row.id)
    assert fetched is not None
    assert fetched.active is False


def test_db_set_exchange_active_missing_id_raises_value_error(
    tmp_path: pathlib.Path,
) -> None:
    """A nonexistent `exchange_id` surfaces the `DbError::MissingRow` as a
    `ValueError`."""
    db_path = tmp_path / "exchange_missing.db"
    db_upgrade_database(str(db_path))
    db_path.chmod(0o644)

    with pytest.raises(ValueError, match="9999"):
        db_set_exchange_active(
            database_path=str(db_path),
            exchange_id=9999,
            active=True,
        )


def test_db_upsert_pool_manager_round_trips_and_is_idempotent(
    tmp_path: pathlib.Path,
) -> None:
    """`db_upsert_pool_manager` inserts, updates `state_view` in place (same id),
    and is a no-op on identical recall."""
    db_path = tmp_path / "pool_manager.db"
    db_upgrade_database(str(db_path))
    db_path.chmod(0o644)

    exchange = db_upsert_exchange(
        database_path=str(db_path),
        chain_id=CHAIN,
        name="uniswap_v4",
        factory=POOL_MANAGER,
        deployer=None,
    )

    first = db_upsert_pool_manager(
        database_path=str(db_path),
        address=POOL_MANAGER,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=STATE_VIEW,
        exchange_id=exchange.id,
    )
    assert first.address == POOL_MANAGER
    assert first.chain == CHAIN
    assert first.kind == "uniswap_v4"
    assert first.state_view == STATE_VIEW
    assert first.exchange_id == exchange.id

    # re-call with a changed state_view — same id, state_view updated.
    other_state_view: ChecksummedAddress = get_checksum_address("0x" + "a" * 40)
    second = db_upsert_pool_manager(
        database_path=str(db_path),
        address=POOL_MANAGER,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=other_state_view,
        exchange_id=exchange.id,
    )
    assert second.id == first.id
    assert second.state_view == other_state_view

    # identical recall — unchanged.
    third = db_upsert_pool_manager(
        database_path=str(db_path),
        address=POOL_MANAGER,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=other_state_view,
        exchange_id=exchange.id,
    )
    assert third.id == first.id
    assert third.state_view == other_state_view


def test_get_exchange_by_name_returns_the_row_and_none_when_missing(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """`db_upsert_exchange` then a reader's by-name lookup returns the row;
    a missing name returns None; the lookup is scoped by chain_id."""
    db_path = tmp_path / "exchange_by_name.db"
    db_upgrade_database(str(db_path))
    db_path.chmod(0o644)

    inserted = db_upsert_exchange(
        database_path=str(db_path),
        chain_id=CHAIN,
        name="uniswap_v2",
        factory=FACTORY,
        deployer=None,
    )

    fetched = _reader(db_path, CHAIN, node).get_exchange_by_name("uniswap_v2")
    assert fetched is not None
    assert fetched.id == inserted.id
    assert fetched.active is False
    assert fetched.factory == FACTORY

    # missing name → None
    assert _reader(db_path, CHAIN, node).get_exchange_by_name("uniswap_v3") is None

    # scoped by chain_id — a different chain returns None even for the same name.
    assert _reader(db_path, 8453, node).get_exchange_by_name("uniswap_v2") is None, (
        "another chain stores no such name"
    )


# ---------------------------------------------------------------------
# Row-input constructor surface.
# The three row-input pyclasses are newtypes over `degenbot-db`'s core row
# structs, so the field list has exactly one owner. The Python constructor
# surface — keyword names, the `stable` default, and `ValueError` on a
# malformed address — is what every driver call site depends on, so it is
# pinned here rather than left implicit in the seeding helpers.

ROW_INPUT_POOL: ChecksummedAddress = get_checksum_address("0x" + "1" * 40)
ROW_INPUT_TOKEN0: ChecksummedAddress = get_checksum_address("0x" + "a" * 40)
ROW_INPUT_TOKEN1: ChecksummedAddress = get_checksum_address("0x" + "2" * 40)
ROW_INPUT_V4_HASH = "0x" + "c" * 64

# The three row-input pyclasses, for the parametrized tables below.
type RowInputClass = type[V2PoolRowInput | V3PoolRowInput | V4PoolRowInput]

# One fully-valid keyword record per class, as the driver shells build them.
ROW_INPUT_RECORDS: dict[RowInputClass, dict[str, str | int]] = {
    V2PoolRowInput: {
        "address": ROW_INPUT_POOL,
        "token0_address": ROW_INPUT_TOKEN0,
        "token1_address": ROW_INPUT_TOKEN1,
        "fee_token0": 3,
        "fee_token1": 3,
    },
    V3PoolRowInput: {
        "address": ROW_INPUT_POOL,
        "token0_address": ROW_INPUT_TOKEN0,
        "token1_address": ROW_INPUT_TOKEN1,
        "fee": 500,
        "tick_spacing": 10,
    },
    V4PoolRowInput: {
        "pool_hash": ROW_INPUT_V4_HASH,
        "hooks": ROW_INPUT_TOKEN1,
        "currency0_address": ROW_INPUT_TOKEN0,
        "currency1_address": ROW_INPUT_TOKEN1,
        "fee": 3000,
        "tick_spacing": 60,
    },
}

# The address-typed fields of each class (the constructor's parse sites).
ROW_INPUT_ADDRESS_FIELDS: dict[RowInputClass, tuple[str, ...]] = {
    V2PoolRowInput: ("address", "token0_address", "token1_address"),
    V3PoolRowInput: ("address", "token0_address", "token1_address"),
    V4PoolRowInput: ("hooks", "currency0_address", "currency1_address"),
}


def test_row_input_constructors_accept_the_keyword_surface() -> None:
    """Every driver call site uses keywords; the positional V2 form still
    accepts the omitted `stable` (whose default lands as `NULL` for every
    non-Aerodrome family — see the V2 upsert test above)."""
    for row_cls, kwargs in ROW_INPUT_RECORDS.items():
        assert row_cls(**kwargs) is not None

    V2PoolRowInput(ROW_INPUT_POOL, ROW_INPUT_TOKEN0, ROW_INPUT_TOKEN1, 3, 3)


@pytest.mark.parametrize(
    ("row_cls", "field"),
    [(row_cls, field) for row_cls, fields in ROW_INPUT_ADDRESS_FIELDS.items() for field in fields],
)
def test_row_input_constructor_rejects_a_malformed_address(
    row_cls: RowInputClass,
    field: str,
) -> None:
    """Every address field parses AT CONSTRUCTION, so a malformed address can
    never reach an upsert batch as a partially-validated row."""
    kwargs = {**ROW_INPUT_RECORDS[row_cls], field: "not-an-address"}

    with pytest.raises(ValueError, match="Invalid address string"):
        row_cls(**kwargs)
