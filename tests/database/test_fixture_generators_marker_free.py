"""Smoke tests for marker-free DB fixture generators.

The three generators build their frozen Rust-owned SQLite fixtures from direct
read-model fixture rows, with ready per-pool cursors where snapshot semantics
need newest-block anchors, and never write legacy exchange liquidity markers.
Generation is exercised only in a temporary directory; committed fixtures are
never rewritten by the test suite.
"""

from __future__ import annotations

import importlib.util
import json
import sqlite3
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from tests.helpers.database import sqlite_connection
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    import types

REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURE_DIR = REPO_ROOT / "rust" / "crates" / "foundation" / "degenbot-db" / "tests" / "fixtures"
GENERATORS = (
    "generate_pathfinding.py",
    "generate_parity.py",
    "generate_liquidity_updater_parity.py",
)


def _load_generator(monkeypatch: pytest.MonkeyPatch, script: str) -> types.ModuleType:
    monkeypatch.syspath_prepend(str(FIXTURE_DIR))
    spec = importlib.util.spec_from_file_location(
        f"_fixture_generator_{script.removesuffix('.py')}",
        FIXTURE_DIR / script,
    )
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _json(path: Path) -> object:
    return json.loads(path.read_text(encoding="utf-8"))


def _without_tick_bitmap(oracle: object) -> object:
    if not isinstance(oracle, dict):
        return oracle
    stripped = dict(oracle)
    for key in ("v3_liquidity_map", "v4_liquidity_map"):
        value = stripped.get(key)
        if isinstance(value, dict):
            stripped[key] = {k: v for k, v in value.items() if k != "tick_bitmap"}
    return stripped


@pytest.mark.parametrize("script", GENERATORS)
def test_fixture_generators_import_without_retired_pool_chunk_calls(
    monkeypatch: pytest.MonkeyPatch,
    script: str,
) -> None:
    module = _load_generator(monkeypatch, script)
    assert callable(module.main)


def test_generate_pathfinding_builds_marker_free_temp_fixture(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    module = _load_generator(monkeypatch, "generate_pathfinding.py")
    module.FIXTURE_DIR = tmp_path
    module.DB_PATH = tmp_path / "pathfinding.db"
    module.EXPECTED_PATH = tmp_path / "pathfinding_expected.json"
    module.main()

    assert _json(module.EXPECTED_PATH) == _json(FIXTURE_DIR / "pathfinding_expected.json")
    with closing(sqlite3.connect(module.DB_PATH)) as connection:
        markers = connection.execute(
            "SELECT last_update_block, last_update_block_hash, cursor_origin FROM exchanges"
        ).fetchall()
        assert markers == [(None, None, "cold_boot")] * 3
        assert connection.execute("SELECT COUNT(*) FROM pools").fetchone()[0] == 7
        assert connection.execute("SELECT COUNT(*) FROM managed_pools").fetchone()[0] == 2


def test_generate_parity_builds_marker_free_temp_fixture_with_ready_cursors(
    monkeypatch: pytest.MonkeyPatch,
    governed_holder,
    tmp_path: Path,
) -> None:
    node = FakeHeadNode(chain_id=8453)
    governed_holder({"DEGENBOT_RPC_CHAINID_8453": node.url})
    try:
        module = _load_generator(monkeypatch, "generate_parity.py")
        module.FIXTURE_DIR = tmp_path
        module.DB_PATH = tmp_path / "parity.db"
        module.EXPECTED_PATH = tmp_path / "parity_expected.json"
        module.main()
    finally:
        node.close()

    assert _without_tick_bitmap(_json(module.EXPECTED_PATH)) == _without_tick_bitmap(
        _json(FIXTURE_DIR / "parity_expected.json")
    )
    with sqlite_connection(module.DB_PATH) as connection:
        markers = connection.execute(
            "SELECT last_update_block, last_update_block_hash, cursor_origin FROM exchanges"
        ).fetchall()
        assert markers == [(None, None, "cold_boot")] * 2
        cursors = connection.execute(
            "SELECT subject_kind, state, synced_through_block "
            "FROM pool_sync_cursors ORDER BY subject_kind"
        ).fetchall()
        assert cursors == [
            ("managed_pool", "ready", 12_340_000),
            ("pool", "ready", 12_345_000),
        ]


def test_generate_liquidity_updater_parity_builds_marker_free_temp_fixtures(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    module = _load_generator(monkeypatch, "generate_liquidity_updater_parity.py")
    module.FIXTURE_DIR = tmp_path
    module.main()

    for stem in ("liquidity_updater_v3", "liquidity_updater_v4"):
        assert _json(tmp_path / f"{stem}_expected.json") == _json(
            FIXTURE_DIR / f"{stem}_expected.json"
        )

    v3_path = tmp_path / "liquidity_updater_v3_initial.db"
    with sqlite_connection(v3_path) as connection:
        assert connection.execute(
            "SELECT last_update_block, cursor_origin FROM exchanges"
        ).fetchall() == [(None, "cold_boot")]
        v3_marker = connection.execute(
            "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v3_pools"
        ).fetchone()
        assert v3_marker == (None, None)
        ticks = connection.execute(
            "SELECT tick, liquidity_net, liquidity_gross FROM liquidity_positions ORDER BY tick"
        ).fetchall()
        assert ticks == [
            (-10, "1000000", "1000000"),
            (10, "-1000000", "1000000"),
            (12345, "500", "500"),
        ]

    v4_path = tmp_path / "liquidity_updater_v4_initial.db"
    with sqlite_connection(v4_path) as connection:
        assert connection.execute(
            "SELECT last_update_block, cursor_origin FROM exchanges"
        ).fetchall() == [(None, "cold_boot")]
        v4_marker = connection.execute(
            "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v4_pools"
        ).fetchone()
        assert v4_marker == (None, None)
        ticks = connection.execute(
            "SELECT tick, liquidity_net, liquidity_gross "
            "FROM managed_pool_liquidity_positions ORDER BY tick"
        ).fetchall()
        assert ticks == [
            (-10, "1000000", "1000000"),
            (10, "-1000000", "1000000"),
            (12345, "500", "500"),
        ]
