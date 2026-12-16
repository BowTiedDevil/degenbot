"""Exchange and pool-manager configuration tests over ``degenbot.db``.

The Python pool-chunk/exchange-marker doors and the forward updater shells
were retired: pool discovery and per-pool progress writes are coordinator-only
in Rust/CLI. These tests cover the surviving configuration write capability
only (exchange activation/deactivation and pool-manager registration).
"""

from __future__ import annotations

import pathlib
from typing import TYPE_CHECKING

import pytest

from degenbot.checksum_cache import get_checksum_address
from degenbot.db import (
    DatabaseChainReader,
    ExchangeActivationSeed,
    ExchangeConfigWriter,
    PoolManagerRegistration,
    db_upgrade_database,
)
from tests.helpers.database import sqlite_connection
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    from collections.abc import Iterator

    from tests.helpers.seam import ChecksummedAddress


CHAIN = 1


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


# ---------------------------------------------------------------------
# Exchange and pool-manager configuration.
# Round-trips the one configuration capability over a fresh DB:
# `ExchangeConfigWriter.upsert_exchange` → an `ExchangeRow` configuration row
# hit inactive; `activate` flipping the flag and a `DatabaseChainReader`
# reading it back; `upsert_pool_manager` round-tripping, staying idempotent,
# and refusing an exchange on another chain.

FACTORY: ChecksummedAddress = get_checksum_address("0x" + "f" * 40)
DEPLOYER: ChecksummedAddress = get_checksum_address("0x" + "d" * 40)
POOL_MANAGER: ChecksummedAddress = get_checksum_address("0x" + "b" * 40)
STATE_VIEW: ChecksummedAddress = get_checksum_address("0x" + "e" * 40)


def _config_writer(db_path: pathlib.Path) -> ExchangeConfigWriter:
    """A configuration capability over a fresh DB, its schema created first."""
    db_upgrade_database(str(db_path))
    db_path.chmod(0o644)
    return ExchangeConfigWriter(str(db_path))


def _active(db_path: pathlib.Path, exchange_id: int) -> bool:
    """The exchange's stored `active` flag, read back raw."""
    with sqlite_connection(db_path) as connection:
        (active,) = connection.execute(
            "SELECT active FROM exchanges WHERE id = ?",
            (exchange_id,),
        ).fetchone()
    return bool(active)


def _manager_count(db_path: pathlib.Path) -> int:
    with sqlite_connection(db_path) as connection:
        (count,) = connection.execute("SELECT COUNT(*) FROM pool_managers").fetchone()
    return count


def test_a_new_exchange_is_pure_configuration(tmp_path: pathlib.Path) -> None:
    """Creation states the deployment identity and `active=False`; progress
    belongs to the per-pool cursor and discovery-state rows."""
    db_path = tmp_path / "exchange.db"
    writer = _config_writer(db_path)

    row = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=FACTORY,
        deployer=DEPLOYER,
    )
    del writer

    assert row.chain_id == CHAIN
    assert row.name == "uniswap_v3"
    assert row.active is False
    assert row.factory == FACTORY
    assert row.deployer == DEPLOYER
    assert _active(db_path, row.id) is False


def test_an_existing_exchange_is_returned_unchanged(tmp_path: pathlib.Path) -> None:
    """The second call returns the SAME configuration id — even with different
    factory and deployer arguments — and never rewrites the row."""
    db_path = tmp_path / "exchange_idempotent.db"
    writer = _config_writer(db_path)
    first = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=FACTORY,
        deployer=DEPLOYER,
    )

    second = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=get_checksum_address("0x" + "0" * 40),
        deployer=None,
    )
    del writer

    assert second.id == first.id
    assert second.factory == FACTORY
    assert second.deployer == DEPLOYER
    assert second.active is False


def test_activation_flips_the_flag_for_a_reader(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """`activate` flips the flag false→true and `deactivate_named` back; every
    reader read is a fresh session over a new WAL snapshot."""
    db_path = tmp_path / "exchange_active.db"
    writer = _config_writer(db_path)
    row = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v2",
        factory=FACTORY,
        deployer=None,
    )

    activation = writer.activate(
        ExchangeActivationSeed(chain_id=CHAIN, name="uniswap_v2", factory=FACTORY, deployer=None)
    )
    assert activation.exchange_id == row.id
    assert activation.already_active is False
    fetched = _reader(db_path, CHAIN, node).get_exchange(row.id)
    assert fetched is not None
    assert fetched.active is True

    outcome = writer.deactivate_named(CHAIN, "uniswap_v2")
    del writer
    assert outcome.kind == "deactivated"
    assert outcome.exchange_id == row.id
    fetched = _reader(db_path, CHAIN, node).get_exchange(row.id)
    assert fetched is not None
    assert fetched.active is False


def test_activation_reactivates_a_deactivated_configuration_row(tmp_path: pathlib.Path) -> None:
    """Deactivation then activation moves only the `active` flag; the
    configuration row keeps its identity."""
    db_path = tmp_path / "exchange_reactivate.db"
    writer = _config_writer(db_path)
    row = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v3",
        factory=FACTORY,
        deployer=None,
    )
    writer.activate(
        ExchangeActivationSeed(chain_id=CHAIN, name="uniswap_v3", factory=FACTORY, deployer=None)
    )
    writer.deactivate_named(CHAIN, "uniswap_v3")
    activation = writer.activate(
        ExchangeActivationSeed(chain_id=CHAIN, name="uniswap_v3", factory=FACTORY, deployer=None)
    )
    del writer
    assert activation.exchange_id == row.id
    assert activation.already_active is False
    assert _active(db_path, row.id) is True


def test_a_missing_exchange_id_raises_value_error(tmp_path: pathlib.Path) -> None:
    """A nonexistent `exchange_id` at the surviving id-keyed door surfaces the
    `DbError::MissingRow` as a `ValueError` naming the id, and no manager row is
    written."""
    db_path = tmp_path / "exchange_missing.db"
    writer = _config_writer(db_path)

    with pytest.raises(ValueError, match="9999"):
        writer.upsert_pool_manager(
            address=POOL_MANAGER,
            chain=CHAIN,
            kind="uniswap_v4",
            state_view=STATE_VIEW,
            exchange_id=9999,
        )
    del writer

    assert _manager_count(db_path) == 0


def test_a_pool_manager_round_trips_and_is_idempotent(tmp_path: pathlib.Path) -> None:
    """`upsert_pool_manager` inserts, updates `state_view` in place (same id),
    and is a no-op on identical recall."""
    db_path = tmp_path / "pool_manager.db"
    writer = _config_writer(db_path)
    exchange = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v4",
        factory=POOL_MANAGER,
        deployer=None,
    )

    first = writer.upsert_pool_manager(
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

    other_state_view: ChecksummedAddress = get_checksum_address("0x" + "a" * 40)
    second = writer.upsert_pool_manager(
        address=POOL_MANAGER,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=other_state_view,
        exchange_id=exchange.id,
    )
    third = writer.upsert_pool_manager(
        address=POOL_MANAGER,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=other_state_view,
        exchange_id=exchange.id,
    )
    del writer

    assert second.id == first.id
    assert second.state_view == other_state_view
    assert third.id == first.id
    assert _manager_count(db_path) == 1


def test_a_pool_manager_refuses_an_exchange_on_another_chain(tmp_path: pathlib.Path) -> None:
    """A manager row names one chain's exchange: a cross-chain exchange raises
    and writes no manager row."""
    db_path = tmp_path / "pool_manager_cross_chain.db"
    writer = _config_writer(db_path)
    exchange = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v4",
        factory=POOL_MANAGER,
        deployer=None,
    )

    with pytest.raises(ValueError, match="belongs to chain"):
        writer.upsert_pool_manager(
            address=POOL_MANAGER,
            chain=8453,
            kind="uniswap_v4",
            state_view=STATE_VIEW,
            exchange_id=exchange.id,
        )
    del writer

    assert _manager_count(db_path) == 0


def test_get_exchange_by_name_returns_the_row_and_none_when_missing(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """A written exchange is readable by name; a missing name returns None; the
    lookup is scoped by chain_id."""
    db_path = tmp_path / "exchange_by_name.db"
    writer = _config_writer(db_path)
    inserted = writer.upsert_exchange(
        chain_id=CHAIN,
        name="uniswap_v2",
        factory=FACTORY,
        deployer=None,
    )
    del writer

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
# The atomic activation/deactivation doors.
# `activate` lands the get-or-create, the cursor-state-machine activation, and
# the V4 `pool_managers` row in ONE transaction and answers in
# `ExchangeActivation`; `deactivate_named` answers in `ExchangeDeactivation`.
# An already-active activation is a no-op that repairs NO manager — the
# explicit `upsert_pool_manager` is the repair path.


def _activation_seed(
    name: str = "uniswap_v4",
    *,
    state_view: ChecksummedAddress = STATE_VIEW,
) -> ExchangeActivationSeed:
    return ExchangeActivationSeed(
        chain_id=CHAIN,
        name=name,
        factory=POOL_MANAGER,
        deployer=DEPLOYER,
        pool_manager=PoolManagerRegistration(address=POOL_MANAGER, state_view=state_view),
    )


def _exchange_rows(db_path: pathlib.Path) -> list[tuple[int, str, bool]]:
    """Every stored exchange as `(chain_id, name, active)`, read back raw."""
    with sqlite_connection(db_path) as connection:
        return connection.execute("SELECT chain_id, name, active FROM exchanges").fetchall()


def _manager_row(db_path: pathlib.Path) -> tuple[str | None, str, int]:
    """The stored `pool_managers` row: `state_view`, `kind`, `exchange_id`."""
    with sqlite_connection(db_path) as connection:
        row = connection.execute(
            "SELECT state_view, kind, exchange_id FROM pool_managers"
        ).fetchone()
    assert row is not None
    return row


def test_an_activation_registers_the_exchange_and_its_manager_together(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """One operator action, one transaction: the get-or-create, the flag, and the
    V4 manager row land together, and the exchange is resumable from block 1 by
    construction."""
    db_path = tmp_path / "activate.db"
    writer = _config_writer(db_path)

    activation = writer.activate(_activation_seed())
    del writer

    assert activation.already_active is False
    assert _active(db_path, activation.exchange_id) is True
    assert _manager_row(db_path) == (
        STATE_VIEW,
        "uniswap_v4",
        activation.exchange_id,
    )
    fetched = _reader(db_path, CHAIN, node).get_exchange(activation.exchange_id)
    assert fetched is not None
    assert fetched.active is True


def test_a_re_stated_activation_is_a_no_op_that_repairs_no_manager(tmp_path: pathlib.Path) -> None:
    """An already-active activation reports `already_active` and writes NOTHING,
    the supplied manager row included: a re-stated activation is not a manager
    repair. The explicit `upsert_pool_manager` is."""
    db_path = tmp_path / "activate_already_active.db"
    writer = _config_writer(db_path)
    first = writer.activate(_activation_seed())

    other_state_view: ChecksummedAddress = get_checksum_address("0x" + "a" * 40)
    second = writer.activate(_activation_seed(state_view=other_state_view))

    assert second.exchange_id == first.exchange_id
    assert second.already_active is True
    del writer

    assert _manager_row(db_path)[0] == STATE_VIEW, "a re-stated activation repairs no manager"

    writer = _config_writer(db_path)
    repaired = writer.upsert_pool_manager(
        address=POOL_MANAGER,
        chain=CHAIN,
        kind="uniswap_v4",
        state_view=other_state_view,
        exchange_id=first.exchange_id,
    )
    del writer
    assert repaired.state_view == other_state_view
    assert _manager_row(db_path)[0] == other_state_view


def test_a_refused_manager_registration_rolls_back_the_exchange_creation(
    tmp_path: pathlib.Path,
) -> None:
    """A manager registration that fails AFTER the exchange row was created and
    activated rolls the whole action back: no exchange row, no activation, and no
    manager row survive it.

    The refusal is forced by a `BEFORE INSERT ON pool_managers` trigger that
    raises, which is how a manager write can be refused inside `activate`'s own
    transaction — the seed's chain is its exchange's chain by construction, so
    the manager row's own validation cannot refuse there. The trigger is
    test-only fault injection on the schema, not a production door.
    """
    db_path = tmp_path / "activate_manager_rollback.db"
    db_upgrade_database(str(db_path))
    with sqlite_connection(db_path) as connection:
        connection.execute(
            "CREATE TRIGGER refuse_pool_manager BEFORE INSERT ON pool_managers "
            "BEGIN SELECT RAISE(ABORT, 'refused manager registration'); END"
        )

    writer = ExchangeConfigWriter(str(db_path))
    with pytest.raises(ValueError, match="refused manager registration"):
        writer.activate(_activation_seed())
    del writer

    assert _exchange_rows(db_path) == [], (
        "the exchange creation and its activation rolled back with the action"
    )
    assert _manager_count(db_path) == 0


def test_deactivate_named_reports_what_it_found(tmp_path: pathlib.Path) -> None:
    """A name this chain does not hold, and a row that is already inactive, are
    distinct answers — and deactivation moves the flag alone."""
    db_path = tmp_path / "deactivate_named.db"
    writer = _config_writer(db_path)

    missing = writer.deactivate_named(CHAIN, "uniswap_v4")
    assert missing.kind == "no_entry"
    assert missing.exchange_id is None

    activation = writer.activate(_activation_seed())
    del writer

    writer = _config_writer(db_path)
    deactivated = writer.deactivate_named(CHAIN, "uniswap_v4")
    assert deactivated.kind == "deactivated"
    assert deactivated.exchange_id == activation.exchange_id

    again = writer.deactivate_named(CHAIN, "uniswap_v4")
    assert again.kind == "already_inactive"
    assert again.exchange_id == activation.exchange_id
    del writer

    assert _active(db_path, activation.exchange_id) is False


def test_deactivate_named_reads_its_own_chain(tmp_path: pathlib.Path) -> None:
    """A name is a chain's own: another chain's row under the same slug is not
    this chain's exchange."""
    db_path = tmp_path / "deactivate_named_chain.db"
    writer = _config_writer(db_path)
    writer.activate(_activation_seed())

    other_chain = writer.deactivate_named(8453, "uniswap_v4")
    del writer
    assert other_chain.kind == "no_entry"
    assert other_chain.exchange_id is None


# ---------------------------------------------------------------------
