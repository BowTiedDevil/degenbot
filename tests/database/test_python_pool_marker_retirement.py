"""Live public-surface checks for the coordinator-only Python pool path.

Pool discovery and liquidity progress are coordinator-only in Rust/CLI. Python
keeps configuration, maintenance, read, and verification doors only; its test
fixtures seed read-model rows without advancing legacy exchange liquidity markers.
"""

# live-invariant gate (ADR-087 D2): watches the live `degenbot.db` /
# `degenbot.updater` export manifests, synchronized PyO3 stub surface,
# marker-free fixture behavior, and live fixture-generator directory; not
# tripwire precedent.

from __future__ import annotations

import ast
from pathlib import Path

import degenbot.db as public_db
import degenbot.updater as public_updater
from degenbot.checksum_cache import get_checksum_address
from degenbot.db import ExchangeConfigWriter, db_upgrade_database
from tests.helpers.database import (
    seed_v2_topology,
    seed_v3_topology,
    seed_v4_topology,
    sqlite_connection,
)
from tests.helpers.seam import REGISTRATION_SURFACE as FFI

REPO_ROOT = Path(__file__).resolve().parents[2]
DB_STUB = REPO_ROOT / "src" / "degenbot" / "_ffi" / "db.pyi"
RETIRED_FUNCTIONS = (
    "db_advance_pool_cursor",
    "db_apply_v2_pool_chunk",
    "db_apply_v3_pool_chunk",
    "db_apply_v4_pool_chunk",
)
RETIRED_TYPES = ("V2PoolRowInput", "V3PoolRowInput", "V4PoolRowInput")
RETIRED_NAMES = (*RETIRED_FUNCTIONS, *RETIRED_TYPES, "pool_updater_configs")
EXPECTED_PUBLIC_DB_EXPORTS = frozenset({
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
})
EXPECTED_UPDATER_EXPORTS = frozenset({
    "CancelHandle",
    "run_pool_update",
    "verify_liquidity_map",
})
EXPECTED_WRITER_METHODS = (
    "upsert_exchange",
    "activate",
    "deactivate_named",
    "upsert_pool_manager",
)


def _stub_exports(path: Path) -> set[str]:
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    for node in tree.body:
        if isinstance(node, ast.Assign) and any(
            isinstance(target, ast.Name) and target.id == "__all__" for target in node.targets
        ):
            return set(ast.literal_eval(node.value))
    msg = f"{path} has no literal __all__"
    raise AssertionError(msg)


def test_public_pool_surface_manifests_are_coordinator_only() -> None:
    ffi_db = FFI.db
    assert set(public_db.__all__) == EXPECTED_PUBLIC_DB_EXPORTS
    assert set(public_updater.__all__) == EXPECTED_UPDATER_EXPORTS
    unexpected_runtime = sorted(
        name
        for name in (*RETIRED_FUNCTIONS, *RETIRED_TYPES)
        if name in dir(ffi_db) or name in public_db.__all__ or name in public_updater.__all__
    )
    assert unexpected_runtime == []

    stub = DB_STUB.read_text(encoding="utf-8")
    stub_exports = _stub_exports(DB_STUB)
    assert stub_exports == EXPECTED_PUBLIC_DB_EXPORTS - {"Erc20TokenRow"}
    unexpected_stub = sorted(
        name
        for name in (*RETIRED_FUNCTIONS, *RETIRED_TYPES)
        if name in stub_exports or name in stub
    )
    assert unexpected_stub == []
    assert "pool_chunk" not in stub.lower()

    assert not (
        REPO_ROOT
        / "rust"
        / "crates"
        / "shells"
        / "degenbot-python"
        / "src"
        / "db"
        / "pool_chunk.rs"
    ).exists()
    assert not (
        REPO_ROOT / "rust" / "crates" / "shells" / "degenbot-python" / "src" / "db" / "discovery.rs"
    ).exists()
    assert not (REPO_ROOT / "src" / "degenbot" / "updater" / "pool_updater_configs.py").exists()


def test_source_trees_do_not_reference_retired_python_marker_surface() -> None:
    roots = (
        REPO_ROOT / "src" / "degenbot",
        REPO_ROOT / "rust" / "crates" / "shells" / "degenbot-python" / "src" / "db",
        REPO_ROOT / "rust" / "crates" / "foundation" / "degenbot-db" / "tests" / "fixtures",
    )
    hits: list[tuple[str, str]] = []
    scanned = 0
    for root in roots:
        for path in sorted(root.rglob("*")):
            if not path.is_file() or path.suffix not in {".py", ".pyi", ".rs"}:
                continue
            content = path.read_text(encoding="utf-8")
            scanned += 1
            hits.extend(
                (str(path.relative_to(REPO_ROOT)), retired)
                for retired in RETIRED_NAMES
                if retired in content
            )
    assert scanned > 0
    assert hits == []


def test_topology_fixtures_leave_configuration_only_exchanges(tmp_path: Path) -> None:
    db_path = tmp_path / "fixtures.db"
    zero = "0x" + "00" * 20
    token0 = get_checksum_address("0x" + "11" * 20)
    token1 = get_checksum_address("0x" + "22" * 20)
    pool_v2 = get_checksum_address("0x" + "33" * 20)
    pool_v3 = get_checksum_address("0x" + "44" * 20)
    pool_v4 = "0x" + "55" * 32
    manager = get_checksum_address("0x" + "66" * 20)

    seed_v2_topology(
        db_path,
        [(pool_v2, token0, token1)],
        chain_id=1,
        exchange_name="v2_fixture",
    )
    seed_v3_topology(
        db_path,
        [(pool_v3, token0, token1, 500, 10)],
        chain_id=1,
        exchange_name="v3_fixture",
    )
    seed_v4_topology(
        db_path,
        [(pool_v4, token0, token1, zero, 3000)],
        pool_manager_address=manager,
        chain_id=1,
        exchange_name="v4_fixture",
    )

    with sqlite_connection(db_path) as connection:
        rows = connection.execute("SELECT name, active FROM exchanges ORDER BY name").fetchall()
    assert rows == [
        ("v2_fixture", 1),
        ("v3_fixture", 1),
        ("v4_fixture", 1),
    ]


def test_config_writer_keeps_configuration_only_exchange_rows(
    tmp_path: Path,
) -> None:
    db_path = tmp_path / "config_only.db"
    db_upgrade_database(str(db_path))
    writer = ExchangeConfigWriter(str(db_path))
    factory = get_checksum_address("0x" + "ab" * 20)
    try:
        for method in EXPECTED_WRITER_METHODS:
            assert callable(getattr(writer, method))
        row = writer.upsert_exchange(
            chain_id=1,
            name="config_only",
            factory=factory,
            deployer=None,
        )
        with sqlite_connection(db_path) as connection:
            stored = connection.execute(
                "SELECT chain_id, name, active, factory, deployer FROM exchanges WHERE id = ?",
                (row.id,),
            ).fetchone()
    finally:
        del writer
    assert stored == (1, "config_only", 0, factory, None)


def test_exchange_row_stub_and_runtime_are_configuration_only(
    tmp_path: Path,
) -> None:
    tree = ast.parse(DB_STUB.read_text(encoding="utf-8"), filename=str(DB_STUB))
    exchange_row = next(
        node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == "ExchangeRow"
    )
    stub_fields = {node.name for node in exchange_row.body if isinstance(node, ast.FunctionDef)}
    assert stub_fields == {"id", "chain_id", "name", "active", "factory", "deployer"}

    db_path = tmp_path / "row_parity.db"
    db_upgrade_database(str(db_path))
    writer = ExchangeConfigWriter(str(db_path))
    factory = get_checksum_address("0x" + "cd" * 20)
    deployer = get_checksum_address("0x" + "ef" * 20)
    try:
        row = writer.upsert_exchange(
            chain_id=1,
            name="parity_v3",
            factory=factory,
            deployer=deployer,
        )
    finally:
        del writer
    assert (row.id, row.chain_id, row.name, row.active, row.factory, row.deployer) == (
        row.id,
        1,
        "parity_v3",
        False,
        factory,
        deployer,
    )
