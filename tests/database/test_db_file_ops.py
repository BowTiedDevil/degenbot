"""Behavior tests for Rust-backed SQLite file operations."""

from __future__ import annotations

import fcntl
import filecmp
import pathlib
import subprocess  # ruff: ignore[suspicious-subprocess-import]
import sys
from typing import TYPE_CHECKING

import pytest

from degenbot.db import (
    DatabaseChainReader,
    ExchangeConfigWriter,
    db_backup_database,
    db_compact_database,
    db_heal_database,
    db_schema_version,
    db_upgrade_database,
)
from tests.helpers.database import sqlite_connection
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    from collections.abc import Iterator

RUST_STAMP_TABLE = "_degenbot_db_schema_version"
CURRENT_RUST_SCHEMA_VERSION = db_schema_version()
assert CURRENT_RUST_SCHEMA_VERSION >= 2


def _tables(db_path: pathlib.Path) -> set[str]:
    with sqlite_connection(db_path) as connection:
        return {
            row[0]
            for row in connection.execute("SELECT name FROM sqlite_master WHERE type='table'")
        }


def _journal_mode(db_path: pathlib.Path) -> str:
    with sqlite_connection(db_path) as connection:
        return str(connection.execute("PRAGMA journal_mode").fetchone()[0])


def _rust_stamp(db_path: pathlib.Path) -> int:
    with sqlite_connection(db_path) as connection:
        return int(
            connection.execute(f"SELECT schema_version FROM {RUST_STAMP_TABLE}").fetchone()[0]  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query
        )


def _roll_stamp_back(db_path: pathlib.Path, version: int) -> None:
    with sqlite_connection(db_path) as connection:
        connection.execute(f"UPDATE {RUST_STAMP_TABLE} SET schema_version = ?", (version,))  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The loopback endpoint an exact-row read acquires its observation from."""
    fake = FakeHeadNode(chain_id=1)
    try:
        yield fake
    finally:
        fake.close()


def _reader(db_path: pathlib.Path, node: FakeHeadNode) -> DatabaseChainReader:
    return DatabaseChainReader(str(db_path), 1, node.url)


def _maintenance_lock_path(db_path: pathlib.Path) -> pathlib.Path:
    return db_path.with_name(f"{db_path.name}.maintenance.lock")


def _mark_legacy(db_path: pathlib.Path) -> None:
    with sqlite_connection(db_path) as connection:
        connection.execute(f"DROP TABLE {RUST_STAMP_TABLE}")
        connection.execute("CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL)")
        connection.execute("INSERT INTO alembic_version VALUES ('e0aaad8ad486')")


def test_upgrade_on_a_missing_file_creates_it_wal_and_rust_stamped(tmp_path: pathlib.Path):
    db_path = tmp_path / "fresh.db"
    db_upgrade_database(str(db_path))

    assert db_path.exists()
    assert _journal_mode(db_path) == "wal"
    assert RUST_STAMP_TABLE in _tables(db_path)
    assert "alembic_version" not in _tables(db_path)
    assert _rust_stamp(db_path) == CURRENT_RUST_SCHEMA_VERSION


def test_backup_is_byte_stable_and_reopens(tmp_path: pathlib.Path):
    src = tmp_path / "src.db"
    db_upgrade_database(str(src))

    first = tmp_path / "first.bak"
    second = tmp_path / "second.bak"
    db_backup_database(str(src), str(first))
    db_backup_database(str(src), str(second))

    assert filecmp.cmp(first, second, shallow=False)
    assert RUST_STAMP_TABLE in _tables(first)
    assert _rust_stamp(first) == CURRENT_RUST_SCHEMA_VERSION


def test_compact_is_idempotent_and_preserves_stamp(tmp_path: pathlib.Path):
    db_path = tmp_path / "compact.db"
    db_upgrade_database(str(db_path))

    db_compact_database(str(db_path))
    db_compact_database(str(db_path))

    assert _rust_stamp(db_path) == CURRENT_RUST_SCHEMA_VERSION
    assert _journal_mode(db_path) == "wal"


def test_upgrade_on_current_db_is_noop(tmp_path: pathlib.Path):
    db_path = tmp_path / "current.db"
    db_upgrade_database(str(db_path))
    assert db_upgrade_database(str(db_path)) == "already_current"
    assert _rust_stamp(db_path) == CURRENT_RUST_SCHEMA_VERSION


def test_upgrade_on_empty_file_brings_up_to_current(tmp_path: pathlib.Path):
    db_path = tmp_path / "empty.db"
    db_path.write_bytes(b"")
    assert db_upgrade_database(str(db_path)) == "created_fresh"
    assert RUST_STAMP_TABLE in _tables(db_path)
    assert _rust_stamp(db_path) == CURRENT_RUST_SCHEMA_VERSION


def test_upgrade_on_legacy_marker_heals(tmp_path: pathlib.Path):
    db_path = tmp_path / "legacy.db"
    db_upgrade_database(str(db_path))
    _mark_legacy(db_path)

    assert db_upgrade_database(str(db_path)) == "healed_legacy"
    assert RUST_STAMP_TABLE in _tables(db_path)
    assert "alembic_version" not in _tables(db_path)
    assert _rust_stamp(db_path) == CURRENT_RUST_SCHEMA_VERSION


def test_upgrade_on_a_stale_rust_owned_db_migrates(tmp_path: pathlib.Path):
    db_path = tmp_path / "stale.db"
    db_upgrade_database(str(db_path))
    _roll_stamp_back(db_path, 1)

    assert db_upgrade_database(str(db_path)) == "migrated"
    assert _rust_stamp(db_path) == CURRENT_RUST_SCHEMA_VERSION


def test_open_of_a_stale_rust_owned_db_refuses_migration_required(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
):
    db_path = tmp_path / "refuse.db"
    db_upgrade_database(str(db_path))
    _roll_stamp_back(db_path, 1)

    with pytest.raises(ValueError, match="requires migration"):
        _reader(db_path, node)

    assert _rust_stamp(db_path) == 1, "the refusing open wrote nothing"


def test_upgrade_refuses_while_the_maintenance_fence_is_held(
    tmp_path: pathlib.Path,
):
    db_path = tmp_path / "fenced.db"
    db_upgrade_database(str(db_path))
    _roll_stamp_back(db_path, 1)

    lock_path = _maintenance_lock_path(db_path)
    with lock_path.open("a") as holder:
        fcntl.flock(holder.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            with pytest.raises(ValueError, match="another maintenance operation holds"):
                db_upgrade_database(str(db_path))
        finally:
            fcntl.flock(holder.fileno(), fcntl.LOCK_UN)

    assert _rust_stamp(db_path) == 1, "the refused upgrade migrated nothing"
    assert db_upgrade_database(str(db_path)) == "migrated"
    assert lock_path.exists(), "the fence file is never unlinked"


def test_heal_round_trips_through_seam(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """A legacy-stamped file's rows survive the heal's copy, ids included."""
    db_path = tmp_path / "heal.db"
    db_upgrade_database(str(db_path))

    writer = ExchangeConfigWriter(str(db_path))
    row = writer.upsert_exchange(
        chain_id=1,
        name="uniswap_v2",
        factory="0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f",
        deployer=None,
    )
    del writer
    _mark_legacy(db_path)
    report = db_heal_database(str(db_path))

    assert report["old_state"] == "legacy_alembic"
    assert report["new_state"] == "rust_owned"
    assert report["rows_copied"]["exchanges"] == 1
    assert report["warnings"] == []
    backup = pathlib.Path(report["bak_path"])
    assert "alembic_version" in _tables(backup)
    assert "alembic_version" not in _tables(db_path)

    fetched = _reader(db_path, node).get_exchange_by_name("uniswap_v2")
    assert fetched is not None
    assert fetched.id == row.id


def test_the_config_capability_heals_a_legacy_file_before_it_writes(
    tmp_path: pathlib.Path,
    node: FakeHeadNode,
) -> None:
    """The capability's head-shaped SQL never meets a pre-head file.

    The heal is the capability's own precondition, so a legacy-stamped file is
    ``rust_owned`` by the time the seam classifies it, and the row it wrote is
    readable under the head schema.
    """
    db_path = tmp_path / "capability_heal.db"
    db_upgrade_database(str(db_path))
    _mark_legacy(db_path)

    writer = ExchangeConfigWriter(str(db_path))
    row = writer.upsert_exchange(
        chain_id=1,
        name="uniswap_v2",
        factory="0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f",
        deployer=None,
    )
    del writer

    assert RUST_STAMP_TABLE in _tables(db_path)
    assert "alembic_version" not in _tables(db_path)
    fetched = _reader(db_path, node).get_exchange_by_name("uniswap_v2")
    assert fetched is not None
    assert fetched.id == row.id
    report = db_heal_database(str(db_path))
    assert report["old_state"] == "rust_owned"
    assert report["new_state"] == "rust_owned"
    assert report["rows_copied"] == {}
    assert report["bak_path"] == str(db_path)


def test_console_inspect_renders_legacy_state(tmp_path: pathlib.Path) -> None:
    """The Rust console renders a legacy DB's schema state.

    Run as a subprocess (like ``tests/test_cli_console.py``): the in-process
    ``cli_main`` path shares the interpreter's global tracing subscriber, so an
    earlier test that installs one can starve the console and flake this under
    ``pytest-randomly`` ordering.
    """
    db_path = tmp_path / "legacy_cli.db"
    db_upgrade_database(str(db_path))
    _mark_legacy(db_path)

    proc = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [sys.executable, "-m", "degenbot", "--database", str(db_path), "database", "inspect"],
        capture_output=True,
        text=True,
        check=False,
        timeout=120,
    )
    assert proc.returncode == 0, (proc.stdout, proc.stderr)
    assert "legacy_alembic" in proc.stdout + proc.stderr
    assert "Traceback" not in proc.stderr
