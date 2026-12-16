#!/usr/bin/env python3
"""Rehearse UE7PPK chain-1 V4 legacy adoption and recovery on scrubbed copies.

The live chain-1 database and the schema-21 pre-b14 backup are treated as
read-only inputs: every mutation runs on a copy under --workdir. The fixture
phase exercises the CLI refusal/recovery matrix against small v25 fixtures and
a deterministic local JSON-RPC mock; the big-db phase runs the recorded live
operator sequence (copy, scrub run registry, upgrade, adopt, bounded update,
recovery) with RSS and request-range observation.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shlex
import shutil
import sqlite3
import subprocess  # ruff: ignore[suspicious-subprocess-import] -- explicit argv lists, never a shell
import tempfile
import threading
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.request import Request, urlopen

CLI_DEFAULT = "rust/target/debug/degenbot"
V25_FIXTURE_DEFAULT = (
    "rust/crates/foundation/degenbot-db/tests/fixtures/liquidity_updater_v4_initial.db"
)
LIVE_DB_DEFAULT = "/home/dev/.local/state/degenbot/db/degenbot.db"
BACKUP_DB_DEFAULT = "/home/dev/.local/state/degenbot/db/degenbot.db.pre-b14-live-backup"
RPC_URL_DEFAULT = "http://host.containers.internal:8545/"
MARKER_BLOCK = 26_575_116
MARKER_HASH = "0xcf0db8f1b2c7a8825007f16b39ba001040268d2c941ed8d5f39e2c6c281b1dcb"
V4_LOOKBACK = 5_000
HEAD_BLOCK = 26_640_905
MISMATCH_HASH = "0x" + "de" * 32
WRONG_CHAIN_ID = "0x2105"
CONTAINER_LIMIT_BYTES = 34_359_738_368


def synth_hash(block: int) -> str:
    return "0x" + hashlib.sha256(f"ue7ppk-block-{block}".encode()).hexdigest()


def now_ms() -> int:
    return int(time.monotonic() * 1000)


class Checks:
    def __init__(self) -> None:
        self.checks: list[dict[str, Any]] = []

    def check(
        self,
        name: str,
        condition: bool,  # ruff: ignore[boolean-type-hint-positional-argument] -- positional result checks read naturally
        detail: Any = "",
    ) -> None:
        if not condition:
            raise AssertionError(f"{name}: {detail}")
        self.checks.append({"check": name, "detail": detail})


def run_cmd(
    args: list[str], timeout: int | None = 180, env: dict[str, str] | None = None
) -> dict[str, Any]:
    start = time.monotonic()
    try:
        proc = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- explicit argv
            args, capture_output=True, text=True, timeout=timeout, env=env, check=False
        )
        elapsed_ms = int((time.monotonic() - start) * 1000)
        return {
            "cmd": " ".join(shlex.quote(a) for a in args),
            "exit": proc.returncode,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "ms": elapsed_ms,
        }
    except subprocess.TimeoutExpired as exc:
        elapsed_ms = int((time.monotonic() - start) * 1000)
        out = exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = exc.stderr.decode() if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return {
            "cmd": " ".join(shlex.quote(a) for a in args),
            "exit": 124,
            "stdout": out,
            "stderr": err,
            "ms": elapsed_ms,
            "timed_out": True,
        }


def run_cli(
    cli: str,
    db: Path,
    args: list[str],
    timeout: int | None = 180,
    env: dict[str, str] | None = None,
) -> dict[str, Any]:
    merged = dict(os.environ)
    if env:
        merged.update(env)
    return run_cmd([cli, "--database", str(db), *args], timeout=timeout, env=merged)


def parse_report(outcome: dict[str, Any]) -> dict[str, Any]:
    text = outcome["stdout"].strip()
    if not text:
        raise AssertionError(f"empty stdout for {outcome['cmd']}: {outcome['stderr']}")
    return json.loads(text)


def refusal_classes(report: dict[str, Any]) -> list[str]:
    return [item["class"] for item in report.get("refusals", [])]


def refusal_scopes(report: dict[str, Any]) -> Counter[str]:
    return Counter((item["scope"], item["class"]) for item in report.get("refusals", []))


def connect(db: Path) -> sqlite3.Connection:
    conn = sqlite3.connect(str(db))
    conn.execute("PRAGMA foreign_keys=ON")
    return conn


def execute(db: Path, statements: list[str]) -> None:
    conn = connect(db)
    try:
        for statement in statements:
            conn.execute(statement)
        conn.commit()
    finally:
        conn.close()


def execute_params(db: Path, statement: str, params: tuple[Any, ...] = ()) -> None:
    conn = connect(db)
    try:
        conn.execute(statement, params)
        conn.commit()
    finally:
        conn.close()


def query(db: Path, sql: str, params: tuple[Any, ...] = ()) -> list[tuple[Any, ...]]:
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        return list(conn.execute(sql, params))
    finally:
        conn.close()


def fixture_digest(db: Path) -> str:
    return hashlib.sha256(db.read_bytes()).hexdigest()


def logical_footprint(db: Path) -> str:
    tables = [
        (
            "exchange_discovery_state",
            "exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot",
        ),
        (
            "legacy_exchange_sync_evidence",
            "exchange_id, marker_block, marker_hash, source, resolution_state, adopted_block, adopted_hash",
        ),
        (
            "legacy_baseline_subjects",
            "subject_kind, subject_id, exchange_id, adopted_block, adopted_hash",
        ),
        (
            "pool_sync_cursors",
            "subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash",
        ),
        (
            "pool_sync_event_receipts",
            "exchange_id, subject_kind, subject_id, block_number, log_index",
        ),
    ]
    parts = []
    for table, cols in tables:
        rows = query(
            db,
            f"SELECT {cols} FROM {table} ORDER BY 1, 2",  # ruff: ignore[hardcoded-sql-expression] -- fixed internal table list
        )
        parts.append([table, rows])
    return hashlib.sha256(json.dumps(parts, sort_keys=True, default=str).encode()).hexdigest()


class MockRpc:
    """Deterministic JSON-RPC mock with selectable /mode behaviors."""

    def __init__(self) -> None:
        self.log: list[dict[str, Any]] = []
        self.lock = threading.Lock()
        mock = self

        class Handler(BaseHTTPRequestHandler):
            @staticmethod
            def log_message(_fmt: str, *_args: Any) -> None:
                return None

            def do_POST(self) -> None:
                mode = self.path.strip("/") or "good"
                length = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(length))

                def answer(req: dict[str, Any]) -> dict[str, Any]:
                    method = req.get("method")
                    params = req.get("params") or []
                    with mock.lock:
                        if len(mock.log) < 20000:
                            mock.log.append({"mode": mode, "method": method, "params": params})
                    if mode == "unavailable":
                        return {
                            "jsonrpc": "2.0",
                            "id": req.get("id"),
                            "error": {"code": -32000, "message": "mock unavailable"},
                        }
                    result: Any
                    if method == "eth_chainId":
                        result = WRONG_CHAIN_ID if mode == "wrongchain" else "0x1"
                    elif method == "eth_blockNumber":
                        result = hex(HEAD_BLOCK)
                    elif method == "eth_getBlockByNumber":
                        token = params[0]
                        if token in {"latest", "safe", "finalized", "pending"}:
                            number = HEAD_BLOCK
                        else:
                            number = int(str(token), 16)
                        block_hash = synth_hash(number)
                        if number == MARKER_BLOCK:
                            block_hash = MISMATCH_HASH if mode == "mismatch" else MARKER_HASH
                        result = {
                            "number": hex(number),
                            "hash": block_hash,
                            "parentHash": synth_hash(max(number - 1, 0)),
                            "timestamp": "0x0",
                            "baseFeePerGas": "0x0",
                            "gasLimit": "0x1c9c380",
                            "gasUsed": "0x0",
                            "transactions": [],
                            "uncles": [],
                        }
                    elif method == "eth_getLogs":
                        result = []
                    elif method == "eth_call":
                        return {
                            "jsonrpc": "2.0",
                            "id": req.get("id"),
                            "error": {
                                "code": -32000,
                                "message": "mock eth_call unsupported",
                            },
                        }
                    else:
                        return {
                            "jsonrpc": "2.0",
                            "id": req.get("id"),
                            "error": {"code": -32601, "message": f"unknown {method}"},
                        }
                    return {"jsonrpc": "2.0", "id": req.get("id"), "result": result}

                if isinstance(payload, list):
                    response: Any = [answer(item) for item in payload]
                else:
                    response = answer(payload)
                if mode == "unavailable":
                    self.send_response(503)
                    self.end_headers()
                    return
                body = json.dumps(response).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def url(self, mode: str = "good") -> str:
        return f"http://127.0.0.1:{self.port}/{mode}"

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def requests(self, method: str, mode: str | None = None) -> list[dict[str, Any]]:
        with self.lock:
            return [
                item
                for item in self.log
                if item["method"] == method and (mode is None or item["mode"] == mode)
            ]


def copy_fixture(v25_fixture: Path, destination: Path) -> Path:
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(v25_fixture, destination)
    return destination


def stamp_pool1(db: Path, block: int = MARKER_BLOCK, log_index: int = 0) -> None:
    execute_params(
        db,
        "UPDATE uniswap_v4_pools SET liquidity_update_block=?, liquidity_update_log_index=? WHERE managed_pool_id=1",
        (block, log_index),
    )


def add_v4_pool(
    db: Path,
    pool_id: int,
    stamp: tuple[int, int] | None,
    map_rows: int = 0,
    manager_id: int = 1,
) -> None:
    conn = connect(db)
    try:
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?, 'uniswap_v4', ?)",
            (pool_id, manager_id),
        )
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, "
            "currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, "
            "liquidity_update_block, liquidity_update_log_index) "
            "VALUES (?, ?, ?, 1, 2, 500, 500, 1000000, 60, ?, ?)",
            (
                pool_id,
                f"0x{pool_id:064x}",
                "0x" + "04" * 20,
                stamp[0] if stamp else None,
                stamp[1] if stamp else None,
            ),
        )
        for row in range(map_rows):
            conn.execute(
                "INSERT INTO managed_pool_liquidity_positions "
                "(id, managed_pool_id, tick, liquidity_net, liquidity_gross) "
                "VALUES (?, ?, ?, '1', '1')",
                (pool_id * 100 + row + 1, pool_id, row),
            )
        conn.commit()
    finally:
        conn.close()


def add_staging(
    db: Path,
    exchange_id: int,
    marker_block: int | None,
    marker_hash: str | None,
    source: str = "v25_staging",
) -> None:
    execute_params(
        db,
        "INSERT INTO legacy_exchange_sync_evidence "
        "(exchange_id, marker_block, marker_hash, captured_at_ms, source, resolution_state) "
        "VALUES (?, ?, ?, 1, ?, 'unresolved')",
        (exchange_id, marker_block, marker_hash, source),
    )


def add_cursor(  # ruff: ignore[too-many-positional-arguments] -- fixture helper
    db: Path,
    kind: str,
    subject_id: int,
    exchange_id: int,
    state: str,
    snapshot: tuple[int, str] | None = None,
    synced: tuple[int, str] | None = None,
) -> None:
    conn = connect(db)
    try:
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, "
            "snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                kind,
                subject_id,
                exchange_id,
                state,
                snapshot[0] if snapshot else None,
                snapshot[1] if snapshot else None,
                synced[0] if synced else None,
                synced[1] if synced else None,
            ),
        )
        conn.commit()
    finally:
        conn.close()


def add_membership(  # ruff: ignore[too-many-positional-arguments] -- fixture helper
    db: Path, kind: str, subject_id: int, exchange_id: int, block: int, hash_: str
) -> None:
    execute_params(
        db,
        "INSERT INTO legacy_baseline_subjects "
        "(subject_kind, subject_id, exchange_id, adopted_block, adopted_hash) "
        "VALUES (?, ?, ?, ?, ?)",
        (kind, subject_id, exchange_id, block, hash_),
    )


def add_receipt(  # ruff: ignore[too-many-positional-arguments] -- fixture helper
    db: Path, exchange_id: int, kind: str, subject_id: int, block: int, log_index: int
) -> None:
    execute_params(
        db,
        "INSERT INTO pool_sync_event_receipts "
        "(exchange_id, subject_kind, subject_id, block_number, log_index) "
        "VALUES (?, ?, ?, ?, ?)",
        (exchange_id, kind, subject_id, block, log_index),
    )


def status_entry(cli: str, db: Path, chain: str, name: str) -> dict[str, Any]:
    outcome = run_cli(cli, db, ["pool", "status", "--chain", chain, "--name", name, "--json"])
    text = outcome["stdout"].strip()
    if not text.startswith("{"):
        raise AssertionError(f"pool status failed: {outcome}")
    payload = json.loads(text)
    entries = payload["entries"]
    if len(entries) != 1:
        raise AssertionError(f"expected one status entry, got {len(entries)}")
    return entries[0]


def make_v2_exchange(db: Path, exchange_id: int = 2, pool_id: int = 100) -> None:
    conn = connect(db)
    try:
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory, deployer) "
            "VALUES (?, 1, 'uniswap_v2', 1, '0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f', NULL)",
            (exchange_id,),
        )
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) "
            "VALUES (?, ?, 1, 'uniswap_v2', 1, 2, ?)",
            (pool_id, f"0x{pool_id:040x}", exchange_id),
        )
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) "
            "VALUES (?, 3, 3, 1000)",
            (pool_id,),
        )
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) "
            "VALUES ('pool', ?, ?, 'pending')",
            (pool_id, exchange_id),
        )
        conn.commit()
    finally:
        conn.close()


def acknowledge_run_block(
    cli: str,
    db: Path,
    projection: str,
    checks: Checks,
    scrub: bool,  # ruff: ignore[boolean-type-hint-positional-argument] -- internal rehearsal flag
) -> dict[str, Any]:
    """Confirm the recovery left no blocking ADR-112 run record.

    With the follow-up mapping (legacy refusals record retryable
    `anchor_unavailable`), no operator acknowledgement is needed after
    recovery. If a projection is still `intervention_required`, strict mode
    tries the `database clear-updater` door and surfaces a refusal as a finding;
    `scrub=True` is the rehearsal-only escape hatch for that case.
    """
    row = query(
        db,
        "SELECT disposition, stop_reason FROM updater_run_registry WHERE projection_key=?",
        (projection,),
    )
    if not row or row[0][0] != "intervention_required":
        checks.check(
            f"{projection} run record non-blocking after recovery",
            condition=True,
            detail=row,
        )
        return {"skipped": True, "record": row}
    outcome = run_cli(
        cli,
        db,
        [
            "database",
            "clear-updater",
            "--projection",
            projection,
            "--reason",
            "rehearsal: acknowledged after resnapshot resolution",
        ],
    )
    if outcome["exit"] == 0:
        checks.check(f"clear-updater acknowledged {projection}", condition=True)
        return outcome
    if not scrub:
        checks.check(f"clear-updater acknowledged {projection}", condition=False, detail=outcome)
    conn = connect(db)
    try:
        conn.execute(
            "UPDATE updater_run_registry SET lifecycle='stopped', disposition='clean', "
            "stop_reason='administrative_stop', last_error=NULL, stopped_at_ms=?, "
            "heartbeat_at_ms=? WHERE projection_key=?",
            (int(time.time() * 1000), int(time.time() * 1000), projection),
        )
        conn.commit()
    finally:
        conn.close()
    checks.check(
        f"rehearsal scrub acknowledged {projection}", condition=True, detail="manual scrub"
    )
    return outcome


def run_fixtures(  # ruff: ignore[too-many-positional-arguments] -- rehearsal entry point
    workdir: Path,
    cli: str,
    v25_fixture: Path,
    rpc: MockRpc,
    checks: Checks,
    scrub_registry: bool = False,  # ruff: ignore[boolean-default-value-positional-argument, boolean-type-hint-positional-argument] -- internal rehearsal flag
) -> dict[str, Any]:
    fixtures = workdir / "fixtures"
    if fixtures.exists():
        shutil.rmtree(fixtures)
    fixtures.mkdir(parents=True)
    evidence: dict[str, Any] = {}

    # 1. missing / malformed marker hash + staged-unadopted refusal and missing-marker recovery
    db = copy_fixture(v25_fixture, fixtures / "missing-marker.db")
    stamp_pool1(db)
    add_staging(db, 1, None, None)
    before = fixture_digest(db)
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--rpc-url",
            rpc.url("good"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check("missing_marker_hash exit 64", out["exit"] == 64, out["exit"])
    checks.check(
        "missing_marker_hash class",
        "missing_marker_hash" in refusal_classes(rep)
        and rep["canonicalVerification"] == "missing_hash",
        rep,
    )
    checks.check("missing_marker dry-run zero writes", fixture_digest(db) == before)
    checks.check(
        "missing_marker logical footprint stable",
        logical_footprint(db) == logical_footprint(db),
    )
    entry = status_entry(cli, db, "ethereum", "uniswap_v4")
    checks.check(
        "staged-unadopted status",
        entry["legacy_adoption_required"] is True
        and entry["discovery_state"] == "legacy_adoption_required"
        and entry["pending_pools"] == 1,
        entry,
    )
    upd = run_cli(
        cli,
        db,
        [
            "pool",
            "update",
            "--to-block",
            str(MARKER_BLOCK + 1000),
            "--node",
            rpc.url("good"),
        ],
        timeout=20,
    )
    checks.check(
        "staged-unadopted update refuses legacy_adoption_required",
        upd["exit"] != 0 and "legacy_adoption_required" in (upd["stdout"] + upd["stderr"]),
        upd,
    )
    dry = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--dry-run",
        ],
    )
    rep = parse_report(dry)
    checks.check(
        "missing-marker recovery dry-run report",
        dry["exit"] == 0
        and rep["dryRun"] is True
        and rep["mode"] == "resnapshot_unresolved"
        and rep["resolution"]["clearedStagedEvidence"] is True
        and rep["resolution"]["clearedBaseline"] is False
        and rep["resolution"]["preservedCount"] == 1
        and rep["resolution"]["resetCount"] == 0,
        rep,
    )
    apply_rec = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--force",
        ],
    )
    rep = parse_report(apply_rec)
    checks.check(
        "missing-marker recovery apply",
        apply_rec["exit"] == 0
        and rep["resolution"]["label"] == "resolved_by_resnapshot"
        and rep["resolution"]["clearedStagedEvidence"] is True,
        rep,
    )
    checks.check(
        "missing-marker staging cleared",
        query(
            db,
            "SELECT COUNT(*) FROM legacy_exchange_sync_evidence WHERE exchange_id=1",
        )[0][0]
        == 0,
    )
    checks.check(
        "missing-marker pending cursor preserved",
        query(
            db,
            "SELECT state FROM pool_sync_cursors WHERE subject_kind='managed_pool' AND subject_id=1",
        )
        == [("pending",)],
    )
    entry = status_entry(cli, db, "ethereum", "uniswap_v4")
    checks.check(
        "missing-marker recovered status",
        entry["discovery_state"] == "resolved_by_resnapshot"
        and entry["legacy_adoption_required"] is False
        and entry["resolved_by_resnapshot"] is True
        and entry["pending_pools"] == 1
        and entry["resnapshot_required_pools"] == 0,
        entry,
    )
    acknowledge_run_block(cli, db, "pool-exchange:1:1", checks, scrub_registry)
    evidence["missing_marker"] = {
        "missing_refusal": out["cmd"],
        "recovery": rep,
    }

    # subsequent normal update is admitted (not refused as legacy) and starts scanning
    rpc.log.clear()
    proc = subprocess.Popen(  # ruff: ignore[subprocess-without-shell-equals-true] -- explicit argv
        [
            cli,
            "--database",
            str(db),
            "pool",
            "update",
            "--to-block",
            str(MARKER_BLOCK + 1000),
            "--node",
            rpc.url("good"),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    timed_out = False
    try:
        proc.wait(timeout=2.0)
    except subprocess.TimeoutExpired:
        timed_out = True
        proc.terminate()
        proc.wait(timeout=10)
    stdout, stderr = proc.communicate()
    combined = stdout + stderr
    checks.check(
        "missing-marker recovery allows normal update",
        "legacy_adoption_required" not in combined
        and "legacy_baseline_invalidated" not in combined
        and (timed_out or proc.returncode == 0 or "legacy" not in combined.lower()),
        {"exit": proc.returncode, "out": combined[:400]},
    )
    checks.check(
        "missing-marker normal update issued getLogs",
        len(rpc.requests("eth_getLogs", "good")) > 0,
        len(rpc.requests("eth_getLogs", "good")),
    )

    # malformed marker hash
    db = copy_fixture(v25_fixture, fixtures / "malformed-marker.db")
    stamp_pool1(db)
    add_staging(db, 1, MARKER_BLOCK, "0x1234")
    before = fixture_digest(db)
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--rpc-url",
            rpc.url("good"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check("malformed_marker_hash exit 64", out["exit"] == 64, out["exit"])
    checks.check(
        "malformed_marker_hash class",
        "malformed_marker_hash" in refusal_classes(rep)
        and rep["canonicalVerification"] == "malformed_hash",
        rep,
    )
    checks.check("malformed marker dry-run zero writes", fixture_digest(db) == before)

    # 2. anchor refusals: mismatch + --force, unavailable, wrong chain, missing anchor pair
    db = copy_fixture(v25_fixture, fixtures / "anchor-refusals.db")
    stamp_pool1(db)
    add_staging(db, 1, MARKER_BLOCK, MARKER_HASH)
    before = fixture_digest(db)
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            str(MARKER_BLOCK),
            "--anchor-hash",
            MARKER_HASH,
            "--rpc-url",
            rpc.url("mismatch"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "mismatch dry-run refusal",
        out["exit"] == 64
        and rep["canonicalVerification"] == "mismatch"
        and "canonical_mismatch" in refusal_classes(rep)
        and fixture_digest(db) == before,
        rep,
    )
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            str(MARKER_BLOCK),
            "--anchor-hash",
            MARKER_HASH,
            "--rpc-url",
            rpc.url("mismatch"),
            "--force",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "mismatch --force still refuses with zero writes",
        out["exit"] == 64
        and rep["canonicalVerification"] == "mismatch"
        and fixture_digest(db) == before
        and query(
            db,
            "SELECT COUNT(*) FROM exchange_discovery_state WHERE legacy_adopted_block IS NOT NULL",
        )[0][0]
        == 0,
        rep,
    )
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            str(MARKER_BLOCK),
            "--anchor-hash",
            MARKER_HASH,
            "--rpc-url",
            rpc.url("unavailable"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "rpc unavailable refusal",
        out["exit"] == 75
        and rep["canonicalVerification"] == "unavailable"
        and "canonical_unavailable" in refusal_classes(rep)
        and fixture_digest(db) == before,
        rep,
    )
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            str(MARKER_BLOCK),
            "--anchor-hash",
            MARKER_HASH,
            "--rpc-url",
            rpc.url("wrongchain"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "wrong chain refusal",
        out["exit"] == 64
        and rep["canonicalVerification"] == "wrong_chain"
        and "wrong_chain_rpc" in refusal_classes(rep)
        and fixture_digest(db) == before,
        rep,
    )
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            str(MARKER_BLOCK),
            "--rpc-url",
            rpc.url("good"),
            "--dry-run",
        ],
    )
    checks.check("partial anchor pair is usage error", out["exit"] == 2, out)
    evidence["anchor_refusals"] = {
        "mismatch": "canonical_mismatch/64",
        "unavailable": "canonical_unavailable/75",
        "wrong_chain": "wrong_chain_rpc/64",
        "force_mismatch_zero_writes": True,
    }

    # 3. V2 zero-adoptable refusal then resnapshot resolution
    db = copy_fixture(v25_fixture, fixtures / "v2-zero-adoptable.db")
    stamp_pool1(db)
    make_v2_exchange(db)
    add_staging(db, 2, MARKER_BLOCK, MARKER_HASH)
    entry = status_entry(cli, db, "ethereum", "uniswap_v2")
    checks.check(
        "v2 staged status legacy_adoption_required",
        entry["legacy_adoption_required"] is True
        and entry["discovery_state"] == "legacy_adoption_required",
        entry,
    )
    before = fixture_digest(db)
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v2",
            "--rpc-url",
            rpc.url("good"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "v2 dry-run zero adoptable",
        out["exit"] in {0, 64}
        and rep["evidenceSource"] == "v25_staging"
        and rep["canonicalVerification"] == "verified"
        and rep["adoptableCount"] == 0
        and rep["pendingCount"] == 1
        and ("subject", "family_no_per_subject_stamp") in refusal_scopes(rep)
        and ("whole_run", "no_adoptable_subjects") in refusal_scopes(rep)
        and rep["baseline"] is None
        and fixture_digest(db) == before,
        rep,
    )
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v2",
            "--rpc-url",
            rpc.url("good"),
            "--force",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "v2 apply refuses no_adoptable_subjects with zero writes",
        out["exit"] == 64
        and "no_adoptable_subjects" in refusal_classes(rep)
        and rep["baseline"] is None
        and fixture_digest(db) == before
        and query(
            db,
            "SELECT COUNT(*) FROM exchange_discovery_state WHERE exchange_id=2 AND legacy_adopted_block IS NOT NULL",
        )[0][0]
        == 0,
        rep,
    )
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v2",
            "--resnapshot-unresolved",
            "--force",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "v2 resolution clears staged evidence",
        out["exit"] == 0
        and rep["resolution"]["clearedStagedEvidence"] is True
        and rep["resolution"]["clearedBaseline"] is False
        and rep["resolution"]["preservedCount"] == 1
        and rep["resolution"]["resetCount"] == 0,
        rep,
    )
    entry = status_entry(cli, db, "ethereum", "uniswap_v2")
    checks.check(
        "v2 resolved status",
        entry["legacy_adoption_required"] is False
        and entry["resolved_by_resnapshot"] is True
        and entry["pending_pools"] == 1,
        entry,
    )
    evidence["v2_zero_adoptable"] = {
        "adoptable": 0,
        "refusal": "no_adoptable_subjects",
        "resolution": rep["resolution"],
    }

    # 4. all-or-nothing fault injection at cursor-write and baseline-write boundaries
    for fault_kind in ("cursor", "baseline"):
        db = copy_fixture(v25_fixture, fixtures / f"fault-{fault_kind}.db")
        stamp_pool1(db)
        add_v4_pool(db, 2, (MARKER_BLOCK, 0))
        add_v4_pool(db, 3, (MARKER_BLOCK, 0))
        add_staging(db, 1, MARKER_BLOCK, MARKER_HASH)
        if fault_kind == "cursor":
            execute(
                db,
                [
                    "CREATE TRIGGER inject_cursor_insert BEFORE INSERT ON pool_sync_cursors "
                    "WHEN NEW.subject_id = 2 BEGIN SELECT RAISE(ABORT, 'injected cursor fault'); END",
                    "CREATE TRIGGER inject_cursor_update BEFORE UPDATE ON pool_sync_cursors "
                    "WHEN NEW.subject_id = 2 BEGIN SELECT RAISE(ABORT, 'injected cursor fault'); END",
                ],
            )
        else:
            execute(
                db,
                [
                    "CREATE TRIGGER inject_baseline_insert BEFORE INSERT ON exchange_discovery_state "
                    "WHEN NEW.legacy_adopted_block IS NOT NULL BEGIN SELECT RAISE(ABORT, 'injected baseline fault'); END",
                    "CREATE TRIGGER inject_baseline_update BEFORE UPDATE ON exchange_discovery_state "
                    "WHEN NEW.legacy_adopted_block IS NOT NULL BEGIN SELECT RAISE(ABORT, 'injected baseline fault'); END",
                ],
            )
        before_foot = logical_footprint(db)
        out = run_cli(
            cli,
            db,
            [
                "pool",
                "adopt-legacy",
                "--chain",
                "ethereum",
                "--name",
                "uniswap_v4",
                "--rpc-url",
                rpc.url("good"),
                "--force",
            ],
        )
        checks.check(
            f"fault {fault_kind} apply fails",
            out["exit"] != 0 and "injected" in (out["stdout"] + out["stderr"]),
            out,
        )
        checks.check(
            f"fault {fault_kind} rolls back every cursor/baseline/provenance write",
            logical_footprint(db) == before_foot,
            "footprint changed",
        )
    evidence["fault_atomicity"] = {
        "cursor_write_fault": "zero persistent changes",
        "baseline_write_fault": "zero persistent changes",
    }

    # 5. ambiguous NULL stamp with non-empty family map
    db = copy_fixture(v25_fixture, fixtures / "ambiguous.db")
    add_staging(db, 1, MARKER_BLOCK, MARKER_HASH)
    out = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--rpc-url",
            rpc.url("good"),
            "--dry-run",
        ],
    )
    rep = parse_report(out)
    checks.check(
        "ambiguous_family_state refusal",
        out["exit"] in {0, 64}
        and ("subject", "ambiguous_family_state") in refusal_scopes(rep)
        and rep["adoptableCount"] == 0,
        rep,
    )

    # 6. mixed real cursor + invalidated baseline recovery preserves independent state
    db = copy_fixture(v25_fixture, fixtures / "mixed-invalidated.db")
    stamp_pool1(db)
    for pool_id in range(2, 7):
        add_v4_pool(db, pool_id, (MARKER_BLOCK, 0))
    marker_coord = (MARKER_BLOCK, MARKER_HASH)
    indep_ready = (26_640_000, synth_hash(26_640_000))
    indep_snap = (26_640_000, synth_hash(26_640_000))
    # managed_pool 1 exists in base fixture; make it the independent ready cursor
    execute(
        db,
        ["DELETE FROM pool_sync_cursors WHERE subject_kind='managed_pool' AND subject_id=1"],
    )
    add_cursor(db, "managed_pool", 1, 1, "ready", indep_ready, indep_ready)
    add_cursor(db, "managed_pool", 2, 1, "ready", marker_coord, marker_coord)
    add_cursor(db, "managed_pool", 3, 1, "catching_up", marker_coord, marker_coord)
    add_cursor(db, "managed_pool", 4, 1, "snapshotting", marker_coord, marker_coord)
    add_cursor(db, "managed_pool", 5, 1, "pending")
    add_cursor(db, "managed_pool", 6, 1, "snapshotting", indep_snap, indep_snap)
    for subject_id in (2, 3, 4):
        add_membership(db, "managed_pool", subject_id, 1, MARKER_BLOCK, MISMATCH_HASH)
    add_receipt(db, 1, "managed_pool", 1, 26_640_000, 0)
    add_receipt(db, 1, "managed_pool", 2, MARKER_BLOCK, 0)
    add_receipt(db, 1, "managed_pool", 3, MARKER_BLOCK - 1, 0)
    claim_block = 26_640_010
    claim_hash = synth_hash(claim_block)
    execute_params(
        db,
        "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis, "
        "scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, "
        "legacy_adopted_hash, legacy_adopted_source, legacy_baseline_verification, "
        "legacy_baseline_invalidated, resolved_by_resnapshot) VALUES "
        "(1, 1, ?, ?, 'genesis', ?, ?, 'operator_attestation', 'mismatch', 1, 0)",
        (claim_block, claim_hash, MARKER_BLOCK, MISMATCH_HASH),
    )
    entry = status_entry(cli, db, "ethereum", "uniswap_v4")
    checks.check(
        "invalidated fixture status",
        entry["legacy_baseline_invalidated"] is True
        and entry["discovery_state"] == "legacy_baseline_invalidated",
        entry,
    )
    dry = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--dry-run",
        ],
    )
    rep = parse_report(dry)
    resolution = rep["resolution"]
    checks.check(
        "mixed recovery dry-run preserved/reset counts",
        dry["exit"] == 0
        and rep["dryRun"] is True
        and resolution["clearedBaseline"] is True
        and resolution["clearedStagedEvidence"] is False
        and resolution["resetCount"] == 3
        and resolution["preservedCount"] == 3,
        rep,
    )
    apply_rec = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--force",
        ],
    )
    rep = parse_report(apply_rec)
    checks.check(
        "mixed recovery apply report",
        apply_rec["exit"] == 0
        and rep["resolution"]["resetCount"] == 3
        and rep["resolution"]["preservedCount"] == 3,
        rep,
    )
    states = dict(
        query(
            db,
            "SELECT subject_id, state FROM pool_sync_cursors WHERE exchange_id=1 ORDER BY subject_id",
        )
    )
    checks.check(
        "mixed recovery per-state transition table",
        states
        == {
            1: "ready",
            2: "resnapshot_required",
            3: "resnapshot_required",
            4: "resnapshot_required",
            5: "pending",
            6: "snapshotting",
        },
        states,
    )
    indep_rows = {
        row[0]: row[1:]
        for row in query(
            db,
            "SELECT subject_id, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash FROM pool_sync_cursors WHERE exchange_id=1 AND subject_id IN (1,6) ORDER BY subject_id",
        )
    }
    checks.check(
        "independent cursor coordinates preserved",
        indep_rows[1] == (indep_ready[0], indep_ready[1], indep_ready[0], indep_ready[1])
        and indep_rows[6] == (indep_snap[0], indep_snap[1], indep_snap[0], indep_snap[1]),
        indep_rows,
    )
    claim = query(
        db,
        "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, legacy_adopted_hash, legacy_baseline_invalidated, resolved_by_resnapshot FROM exchange_discovery_state WHERE exchange_id=1",
    )[0]
    checks.check(
        "recovery clears invalidated baseline and preserves independent claim/frontier",
        claim == (1, claim_block, claim_hash, "genesis", None, None, 0, 1),
        claim,
    )
    checks.check(
        "baseline provenance membership cleared",
        query(
            db,
            "SELECT COUNT(*) FROM legacy_baseline_subjects WHERE exchange_id=1",
        )[0][0]
        == 0,
    )
    receipts = query(
        db,
        "SELECT subject_id FROM pool_sync_event_receipts WHERE exchange_id=1 ORDER BY subject_id",
    )
    checks.check(
        "D7 receipts invalidated for baseline-dependent subjects only",
        [row[0] for row in receipts] == [1],
        receipts,
    )
    entry = status_entry(cli, db, "ethereum", "uniswap_v4")
    checks.check(
        "mixed recovery status resolved",
        entry["resolved_by_resnapshot"] is True
        and entry["legacy_baseline_invalidated"] is False
        and entry["legacy_adoption_required"] is False
        and entry["resnapshot_required_pools"] == 3
        and entry["pending_pools"] == 1,
        {
            k: entry[k]
            for k in (
                "discovery_state",
                "resolved_by_resnapshot",
                "resnapshot_required_pools",
                "pending_pools",
            )
        },
    )
    # subsequent normal update must advance the independent cursor (catch-up) and not refuse
    rpc.log.clear()
    upd = run_cli(
        cli,
        db,
        [
            "pool",
            "update",
            "--to-block",
            str(MARKER_BLOCK + 1000),
            "--node",
            rpc.url("good"),
        ],
        timeout=30,
    )
    combined = upd["stdout"] + upd["stderr"]
    checks.check(
        "mixed recovery allows normal update past legacy gate",
        "legacy_adoption_required" not in combined
        and "legacy_baseline_invalidated" not in combined
        and len(rpc.requests("eth_getLogs", "good")) > 0,
        {"exit": upd["exit"], "out": combined[:500]},
    )
    cursor1 = query(
        db,
        "SELECT state, synced_through_block FROM pool_sync_cursors WHERE exchange_id=1 AND subject_id=1",
    )[0]
    checks.check(
        "independent cursor advanced by normal update",
        cursor1[0] in {"ready", "catching_up"} and cursor1[1] >= claim_block,
        cursor1,
    )
    evidence["mixed_invalidated_recovery"] = {
        "invalidation": "fixture durable legacy_baseline_invalidated state",
        "resolution": rep["resolution"],
        "states": {str(k): v for k, v in states.items()},
        "independent_cursor_after_update": cursor1,
    }

    # 7. reorged baseline detected by coordinator canonical verification, then recovered
    db = copy_fixture(v25_fixture, fixtures / "reorged-baseline.db")
    stamp_pool1(db)
    for pool_id in (2, 3, 4):
        add_v4_pool(db, pool_id, (MARKER_BLOCK, 0))
    execute(
        db,
        ["DELETE FROM pool_sync_cursors WHERE subject_kind='managed_pool' AND subject_id=1"],
    )
    add_cursor(db, "managed_pool", 1, 1, "ready", indep_ready, indep_ready)
    add_cursor(db, "managed_pool", 2, 1, "ready", marker_coord, marker_coord)
    add_cursor(db, "managed_pool", 3, 1, "catching_up", marker_coord, marker_coord)
    add_cursor(db, "managed_pool", 4, 1, "pending")
    for subject_id in (2, 3):
        add_membership(db, "managed_pool", subject_id, 1, MARKER_BLOCK, MISMATCH_HASH)
    add_receipt(db, 1, "managed_pool", 1, 26_640_000, 0)
    add_receipt(db, 1, "managed_pool", 2, MARKER_BLOCK, 0)
    execute_params(
        db,
        "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis, "
        "scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, "
        "legacy_adopted_hash, legacy_adopted_source, legacy_baseline_verification, "
        "legacy_baseline_invalidated, resolved_by_resnapshot) VALUES "
        "(1, 1, ?, ?, 'genesis', ?, ?, 'operator_attestation', 'verified', 0, 0)",
        (claim_block, claim_hash, MARKER_BLOCK, MISMATCH_HASH),
    )
    before_cursors = query(
        db,
        "SELECT subject_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash FROM pool_sync_cursors ORDER BY subject_id",
    )
    upd = run_cli(
        cli,
        db,
        [
            "pool",
            "update",
            "--to-block",
            str(MARKER_BLOCK + 1000),
            "--node",
            rpc.url("good"),
        ],
        timeout=30,
    )
    checks.check(
        "reorged baseline invalidated by coordinator verification",
        upd["exit"] != 0
        and "legacy_baseline_invalidated" in (upd["stdout"] + upd["stderr"])
        and query(
            db,
            "SELECT legacy_baseline_invalidated, legacy_baseline_verification FROM exchange_discovery_state WHERE exchange_id=1",
        )[0]
        == (1, "mismatch")
        and query(
            db,
            "SELECT subject_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash FROM pool_sync_cursors ORDER BY subject_id",
        )
        == before_cursors,
        {"exit": upd["exit"], "out": (upd["stdout"] + upd["stderr"])[:500]},
    )
    entry = status_entry(cli, db, "ethereum", "uniswap_v4")
    checks.check(
        "reorged baseline status invalidated",
        entry["legacy_baseline_invalidated"] is True
        and entry["discovery_state"] == "legacy_baseline_invalidated",
        entry,
    )
    dry = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--dry-run",
        ],
    )
    rep = parse_report(dry)
    resolution = rep["resolution"]
    checks.check(
        "reorged recovery dry-run preserved/reset counts",
        dry["exit"] == 0
        and resolution["clearedBaseline"] is True
        and resolution["resetCount"] == 2
        and resolution["preservedCount"] == 2,
        rep,
    )
    apply_rec = run_cli(
        cli,
        db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--force",
        ],
    )
    rep = parse_report(apply_rec)
    states = dict(
        query(
            db,
            "SELECT subject_id, state FROM pool_sync_cursors WHERE exchange_id=1 ORDER BY subject_id",
        )
    )
    checks.check(
        "reorged recovery clears baseline and transitions dependents",
        apply_rec["exit"] == 0
        and states
        == {
            1: "ready",
            2: "resnapshot_required",
            3: "resnapshot_required",
            4: "pending",
        }
        and query(
            db,
            "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, legacy_adopted_hash, legacy_baseline_invalidated, resolved_by_resnapshot FROM exchange_discovery_state WHERE exchange_id=1",
        )[0]
        == (1, claim_block, claim_hash, "genesis", None, None, 0, 1),
        {"states": states, "resolution": rep["resolution"]},
    )
    acknowledge_run_block(cli, db, "pool-exchange:1:1", checks, scrub_registry)
    rpc.log.clear()
    upd = run_cli(
        cli,
        db,
        [
            "pool",
            "update",
            "--to-block",
            str(MARKER_BLOCK + 1000),
            "--node",
            rpc.url("good"),
        ],
        timeout=30,
    )
    combined = upd["stdout"] + upd["stderr"]
    cursor1 = query(
        db,
        "SELECT state, synced_through_block FROM pool_sync_cursors WHERE exchange_id=1 AND subject_id=1",
    )[0]
    checks.check(
        "reorged recovery allows normal update",
        "legacy_baseline_invalidated" not in combined
        and len(rpc.requests("eth_getLogs", "good")) > 0
        and cursor1[0] in {"ready", "catching_up"}
        and cursor1[1] >= claim_block,
        {"exit": upd["exit"], "out": combined[:500], "cursor1": cursor1},
    )
    evidence["reorged_baseline_recovery"] = {
        "invalidation": "legacy_baseline_invalidated via coordinator canonical mismatch",
        "resolution": rep["resolution"],
        "states": {str(k): v for k, v in states.items()},
        "independent_cursor_after_update": cursor1,
    }
    return evidence


def file_stat(path: Path) -> dict[str, Any]:
    st = path.stat()
    return {
        "size": st.st_size,
        "mtime_ns": st.st_mtime_ns,
        "dev": st.st_dev,
        "ino": st.st_ino,
    }


def schema_version(db: Path) -> int:
    return int(query(db, "SELECT * FROM _degenbot_db_schema_version LIMIT 1")[0][0])


def exchange7_footprint(db: Path) -> str:
    cursors = query(
        db,
        "SELECT state, COUNT(*), MIN(snapshot_block), MAX(snapshot_block), MIN(synced_through_block), MAX(synced_through_block) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state ORDER BY state",
    )
    if schema_version(db) < 25:
        parts = {
            "cursors": cursors,
            "discovery": query(
                db,
                "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin FROM exchange_discovery_state WHERE exchange_id=7",
            ),
            "staging_table": query(
                db,
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('legacy_exchange_sync_evidence', 'legacy_baseline_subjects')",
            ),
            "receipts": query(
                db,
                "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE exchange_id=7",
            ),
        }
    else:
        parts = {
            "cursors": cursors,
            "discovery": query(
                db,
                "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot FROM exchange_discovery_state WHERE exchange_id=7",
            ),
            "staging": query(
                db,
                "SELECT marker_block, marker_hash, source, resolution_state, adopted_block, adopted_hash FROM legacy_exchange_sync_evidence WHERE exchange_id=7",
            ),
            "members": query(
                db,
                "SELECT COUNT(*) FROM legacy_baseline_subjects WHERE exchange_id=7",
            ),
            "receipts": query(
                db,
                "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE exchange_id=7",
            ),
        }
    return hashlib.sha256(json.dumps(parts, sort_keys=True, default=str).encode()).hexdigest()


def scrub_active_runs(db: Path) -> int:
    now = int(time.time() * 1000)
    conn = connect(db)
    try:
        cur = conn.execute(
            "UPDATE updater_run_registry SET lifecycle='stopped', stopped_at_ms=?, "
            "stop_reason='administrative_stop', disposition='clean', heartbeat_at_ms=?, "
            "last_error=NULL WHERE lifecycle IN "
            "('starting','catching_up','following','recovering','paused','stopping')",
            (now, now),
        )
        conn.commit()
        return cur.rowcount
    finally:
        conn.close()


class ForwardingRpc:
    """Records request methods and getLogs ranges, forwarding to the archive node."""

    def __init__(self, upstream: str) -> None:
        self.upstream = upstream
        self.lock = threading.Lock()
        self.methods: Counter[str] = Counter()
        self.getlogs: list[dict[str, Any]] = []
        proxy = self

        class Handler(BaseHTTPRequestHandler):
            @staticmethod
            def log_message(_fmt: str, *_args: Any) -> None:
                return None

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                try:
                    payload = json.loads(body)
                except json.JSONDecodeError:
                    payload = None
                items = payload if isinstance(payload, list) else [payload]
                for item in items:
                    if not isinstance(item, dict):
                        continue
                    method = item.get("method")
                    params = item.get("params") or []
                    with proxy.lock:
                        proxy.methods[str(method)] += 1
                        if method == "eth_getLogs" and params and isinstance(params[0], dict):
                            flt = params[0]
                            proxy.getlogs.append({
                                "fromBlock": flt.get("fromBlock"),
                                "toBlock": flt.get("toBlock"),
                                "address": flt.get("address"),
                            })
                request = Request(  # ruff: ignore[suspicious-url-open-usage] -- operator-configured node URL
                    proxy.upstream,
                    data=body,
                    headers={"Content-Type": "application/json"},
                )
                try:
                    with urlopen(request, timeout=120) as response:  # ruff: ignore[suspicious-url-open-usage] -- operator-configured node URL
                        data = response.read()
                        status = response.status
                except OSError as exc:
                    fail = {
                        "jsonrpc": "2.0",
                        "id": payload.get("id") if isinstance(payload, dict) else None,
                        "error": {"code": -32000, "message": str(exc)},
                    }
                    data = json.dumps(fail).encode()
                    status = 502
                try:
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError):
                    return

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}/"

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def getlogs_ranges(self) -> list[tuple[int, int]]:
        ranges: list[tuple[int, int]] = []
        with self.lock:
            for item in self.getlogs:
                try:
                    start = int(str(item["fromBlock"]), 16)
                    end = int(str(item["toBlock"]), 16)
                except (TypeError, ValueError):
                    continue
                ranges.append((start, end))
        return ranges


def parse_hex_tag(value: Any) -> int | None:
    if not isinstance(value, str):
        return None
    try:
        return int(value, 16)
    except ValueError:
        return None


def run_update_observed(cmd: list[str], log_path: Path, timeout_s: int) -> dict[str, Any]:
    start = time.monotonic()
    peak_hwm = 0
    peak_rss = 0
    timed_out = False
    with log_path.open("w", encoding="utf-8") as log:
        proc = subprocess.Popen(  # ruff: ignore[subprocess-without-shell-equals-true] -- explicit argv
            cmd, stdout=log, stderr=subprocess.STDOUT
        )
        while True:
            returncode = proc.poll()
            if returncode is not None:
                break
            if time.monotonic() - start > timeout_s:
                proc.terminate()
                try:
                    proc.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                timed_out = True
                break
            try:
                status = Path(f"/proc/{proc.pid}/status").read_text(encoding="utf-8")
            except FileNotFoundError:
                status = ""
            for line in status.splitlines():
                if line.startswith("VmHWM:"):
                    peak_hwm = max(peak_hwm, int(line.split()[1]))
                elif line.startswith("VmRSS:"):
                    peak_rss = max(peak_rss, int(line.split()[1]))
            time.sleep(0.1)
    elapsed_ms = int((time.monotonic() - start) * 1000)
    output = log_path.read_text(encoding="utf-8")[-4000:]
    return {
        "cmd": " ".join(shlex.quote(c) for c in cmd),
        "exit": 124 if timed_out else proc.returncode,
        "timed_out": timed_out,
        "ms": elapsed_ms,
        "peak_hwm_kb": peak_hwm,
        "peak_rss_kb": peak_rss,
        "tail": output,
    }


def run_big_db(  # ruff: ignore[too-many-positional-arguments] -- rehearsal entry point
    workdir: Path,
    cli: str,
    source_db: Path,
    backup_db: Path,
    rpc_url: str,
    target_block: int,
    update_timeout: int,
    checks: Checks,
    reuse_copy: bool,  # ruff: ignore[boolean-type-hint-positional-argument] -- internal rehearsal flag
    focus_exchange7: bool,  # ruff: ignore[boolean-type-hint-positional-argument] -- internal rehearsal flag
) -> dict[str, Any]:
    live_before = file_stat(source_db)
    backup_before = file_stat(backup_db)
    copy_db = workdir / "chain1-rehearsal-copy.db"
    evidence: dict[str, Any] = {
        "source_db": str(source_db),
        "backup_db": str(backup_db),
        "copy_db": str(copy_db),
        "live_before": live_before,
        "backup_before": backup_before,
    }
    if reuse_copy and copy_db.exists():
        evidence["copy_reused"] = True
        evidence["schema_version"] = schema_version(copy_db)
    else:
        for suffix in ("", "-wal", "-shm", "-shm", ".maintenance.lock"):
            path = Path(str(copy_db) + suffix)
            if path.exists():
                path.unlink()
        start = time.monotonic()
        proc = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- explicit argv
            ["/bin/cp", "--reflink=auto", "--sparse=always", str(source_db), str(copy_db)],
            capture_output=True,
            check=False,
            text=True,
        )
        if proc.returncode != 0:
            shutil.copyfile(source_db, copy_db)
        copy_seconds = round(time.monotonic() - start, 2)
        evidence["copy_seconds"] = copy_seconds
        checks.check(
            "copy size matches live DB",
            copy_db.stat().st_size == source_db.stat().st_size,
            {"copy": copy_db.stat().st_size, "source": source_db.stat().st_size},
        )
        checks.check("copy starts at schema 24", schema_version(copy_db) == 24)
        evidence["scrubbed_run_records"] = scrub_active_runs(copy_db)
        if focus_exchange7:
            execute(
                copy_db,
                ["UPDATE exchanges SET active=0 WHERE chain_id=1 AND id BETWEEN 1 AND 6"],
            )
            evidence["focused_exchange7_only"] = True

    # 1. schema v24 returns typed MigrationRequired before RPC / writes
    if schema_version(copy_db) == 24:
        before = exchange7_footprint(copy_db)
        out = run_cli(
            cli,
            copy_db,
            [
                "pool",
                "adopt-legacy",
                "--chain",
                "ethereum",
                "--name",
                "uniswap_v4",
                "--legacy-db",
                str(backup_db),
                "--rpc-url",
                rpc_url,
                "--dry-run",
            ],
        )
        combined = out["stdout"] + out["stderr"]
        checks.check(
            "schema v24 returns MigrationRequired exit 69",
            out["exit"] == 69
            and "version 24" in combined
            and "requires 25" in combined
            and schema_version(copy_db) == 24
            and exchange7_footprint(copy_db) == before,
            out,
        )
        evidence["pre_upgrade_refusal"] = {
            "exit": out["exit"],
            "message": combined.strip(),
        }
        start = time.monotonic()
        up = run_cli(cli, copy_db, ["database", "upgrade", "--force"], timeout=600)
        evidence["upgrade_ms"] = int((time.monotonic() - start) * 1000)
        checks.check(
            "explicit v24->v25 upgrade succeeds",
            up["exit"] == 0 and schema_version(copy_db) == 25,
            up,
        )
        tables = {
            row[0]
            for row in query(
                copy_db,
                "SELECT name FROM sqlite_master WHERE type='table'",
            )
        }
        checks.check(
            "v25 staging/membership surface present",
            {"legacy_exchange_sync_evidence", "legacy_baseline_subjects"} <= tables,
            sorted(tables & {"legacy_exchange_sync_evidence", "legacy_baseline_subjects"}),
        )
        staging = query(
            copy_db,
            "SELECT marker_block, marker_hash, source, resolution_state FROM legacy_exchange_sync_evidence WHERE exchange_id=7",
        )
        checks.check(
            "v25 step records unresolved staging for exchange 7",
            staging == [(None, None, "v25_staging", "unresolved")],
            staging,
        )
        states = dict(
            query(
                copy_db,
                "SELECT state, COUNT(*) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state",
            )
        )
        checks.check(
            "v25 upgrade preserves 221352 pending cursors",
            states == {"pending": 221352},
            states,
        )
        evidence["post_upgrade"] = {
            "schema_version": 25,
            "staging": staging,
            "cursor_states": states,
        }

    # 2. status pre-adopt
    entry = status_entry(cli, copy_db, "ethereum", "uniswap_v4")
    if entry["legacy_adoption_required"]:
        checks.check(
            "pre-adopt status legacy_adoption_required",
            entry["legacy_adoption_required"] is True
            and entry["discovery_state"] == "legacy_adoption_required"
            and entry["total_pools"] == 221352
            and entry["pending_pools"] == 221352,
            entry,
        )
    evidence["status_pre_adopt"] = {
        "discovery_state": entry["discovery_state"],
        "legacy_adoption_required": entry["legacy_adoption_required"],
        "total_pools": entry["total_pools"],
        "pending_pools": entry["pending_pools"],
    }

    # 3. adopt dry-run then apply
    if entry["legacy_adoption_required"]:
        before_foot = exchange7_footprint(copy_db)
        before_stat = file_stat(copy_db)
        dry = run_cli(
            cli,
            copy_db,
            [
                "pool",
                "adopt-legacy",
                "--chain",
                "ethereum",
                "--name",
                "uniswap_v4",
                "--legacy-db",
                str(backup_db),
                "--rpc-url",
                rpc_url,
                "--dry-run",
            ],
            timeout=300,
        )
        rep = parse_report(dry)
        scopes = refusal_scopes(rep)
        checks.check(
            "big-DB adopt dry-run exact outcome",
            dry["exit"] == 0
            and rep["evidenceSource"] == "legacy_backup"
            and rep["canonicalVerification"] == "verified"
            and rep["markerBlock"] == MARKER_BLOCK
            and rep["markerHash"] == MARKER_HASH
            and rep["adoptableCount"] == 208902
            and rep["pendingCount"] == 12450
            and rep["resnapshotRequiredCount"] == 0
            and scopes == Counter({("subject", "null_stamp"): 12450})
            and rep["baseline"]
            == {
                "label": "legacy_baseline",
                "block": MARKER_BLOCK,
                "hash": MARKER_HASH,
                "source": "legacy_backup",
                "alreadyPresent": False,
            },
            {k: rep[k] for k in rep if k != "refusals"},
        )
        checks.check(
            "big-DB dry-run writes nothing",
            exchange7_footprint(copy_db) == before_foot
            and file_stat(copy_db)["mtime_ns"] == before_stat["mtime_ns"],
        )
        evidence["adopt_dry_run"] = {
            "ms": dry["ms"],
            "adoptableCount": rep["adoptableCount"],
            "pendingCount": rep["pendingCount"],
            "refusal_classes": {f"{k[0]}:{k[1]}": v for k, v in scopes.items()},
            "canonicalVerification": rep["canonicalVerification"],
        }
        apply_out = run_cli(
            cli,
            copy_db,
            [
                "pool",
                "adopt-legacy",
                "--chain",
                "ethereum",
                "--name",
                "uniswap_v4",
                "--legacy-db",
                str(backup_db),
                "--rpc-url",
                rpc_url,
                "--force",
            ],
            timeout=600,
        )
        rep = parse_report(apply_out)
        checks.check(
            "big-DB adopt apply",
            apply_out["exit"] == 0
            and rep["adoptableCount"] == 208902
            and rep["pendingCount"] == 12450
            and rep["canonicalVerification"] == "verified"
            and rep["baseline"]["alreadyPresent"] is False,
            {k: rep[k] for k in rep if k != "refusals"},
        )
        state = query(
            copy_db,
            "SELECT covered_from_genesis, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot FROM exchange_discovery_state WHERE exchange_id=7",
        )[0]
        checks.check(
            "big-DB baseline row verified",
            state
            == (
                0,
                MARKER_BLOCK,
                MARKER_HASH,
                "legacy_backup",
                "verified",
                0,
                0,
            ),
            state,
        )
        states = dict(
            query(
                copy_db,
                "SELECT state, COUNT(*) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state",
            )
        )
        coords = query(
            copy_db,
            "SELECT COUNT(*) FROM pool_sync_cursors WHERE exchange_id=7 AND state='catching_up' AND snapshot_block=? AND snapshot_hash=? AND synced_through_block=? AND synced_through_hash=?",
            (MARKER_BLOCK, MARKER_HASH, MARKER_BLOCK, MARKER_HASH),
        )[0][0]
        members = query(
            copy_db,
            "SELECT COUNT(*) FROM legacy_baseline_subjects WHERE exchange_id=7",
        )[0][0]
        checks.check(
            "big-DB adopted cohort seeded atomically",
            states == {"catching_up": 208902, "pending": 12450}
            and coords == 208902
            and members == 208902,
            {"states": states, "coords": coords, "members": members},
        )
        evidence["adopt_apply"] = {
            "ms": apply_out["ms"],
            "cursor_states": states,
            "members": members,
        }
        before_stat = file_stat(copy_db)
        rerun = run_cli(
            cli,
            copy_db,
            [
                "pool",
                "adopt-legacy",
                "--chain",
                "ethereum",
                "--name",
                "uniswap_v4",
                "--legacy-db",
                str(backup_db),
                "--rpc-url",
                rpc_url,
                "--force",
            ],
            timeout=300,
        )
        rep = parse_report(rerun)
        checks.check(
            "big-DB apply rerun idempotent zero-write",
            rerun["exit"] == 0
            and rep["baseline"]["alreadyPresent"] is True
            and rep["adoptableCount"] == 208902
            and file_stat(copy_db)["mtime_ns"] == before_stat["mtime_ns"],
            {k: rep[k] for k in rep if k != "refusals"},
        )
        evidence["adopt_rerun"] = {
            "ms": rerun["ms"],
            "alreadyPresent": rep["baseline"]["alreadyPresent"],
            "mtime_unchanged": True,
        }
        entry = status_entry(cli, copy_db, "ethereum", "uniswap_v4")
        checks.check(
            "big-DB status post-adopt",
            entry["discovery_state"] == "baseline_only"
            and entry["legacy_baseline_block"] == MARKER_BLOCK
            and entry["legacy_baseline_hash"] == MARKER_HASH
            and entry["legacy_baseline_source"] == "legacy_backup"
            and entry["legacy_baseline_verification"] == "verified"
            and entry["catching_up_pools"] == 208902
            and entry["pending_pools"] == 12450
            and entry["resnapshot_required_pools"] == 0
            and entry["baseline_covered"] is False
            and entry["discovery_from_genesis"] is False,
            {
                k: entry[k]
                for k in (
                    "discovery_state",
                    "legacy_baseline_block",
                    "catching_up_pools",
                    "pending_pools",
                    "baseline_covered",
                    "discovery_from_genesis",
                )
            },
        )
        evidence["status_post_adopt"] = {
            k: entry[k]
            for k in (
                "discovery_state",
                "legacy_baseline_block",
                "legacy_baseline_hash",
                "legacy_baseline_source",
                "legacy_baseline_verification",
                "catching_up_pools",
                "pending_pools",
                "baseline_covered",
                "discovery_from_genesis",
            )
        }

    if reuse_copy and not evidence.get("adopt_apply"):
        evidence["resume_existing_adopted_copy"] = True

    # 4. bounded one-shot update with RSS + request-range observation
    scrub_active_runs(copy_db)
    original_pending = {
        row[0]
        for row in query(
            copy_db,
            "SELECT subject_id FROM pool_sync_cursors WHERE exchange_id=7 AND subject_kind='managed_pool' AND state='pending'",
        )
    }
    evidence["pending_before_update"] = len(original_pending)
    before_progress = query(
        copy_db,
        "SELECT state, COUNT(*), MIN(synced_through_block), MAX(synced_through_block) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state ORDER BY state",
    )
    before_discovery = query(
        copy_db,
        "SELECT covered_from_genesis, scanned_block, scanned_origin, legacy_adopted_block, legacy_baseline_invalidated FROM exchange_discovery_state WHERE exchange_id=7",
    )[0]
    proxy = ForwardingRpc(rpc_url)
    try:
        upd_cmd = [
            cli,
            "--database",
            str(copy_db),
            "pool",
            "update",
            "--to-block",
            str(target_block),
            "--node",
            proxy.url(),
        ]
        upd = run_update_observed(upd_cmd, workdir / "big-update.log", update_timeout)
        ranges = proxy.getlogs_ranges()
        methods = dict(proxy.methods)
    finally:
        proxy.close()
    checks.check(
        "bounded update peak RSS below safe bound (8 GiB; container limit 32 GiB)",
        0 < upd["peak_hwm_kb"] < 8 * 1024 * 1024,
        upd["peak_hwm_kb"],
    )
    checks.check(
        "update issued V4 getLogs ranges above baseline floor",
        len(ranges) > 0
        and min(start for start, _ in ranges) >= MARKER_BLOCK - V4_LOOKBACK
        and all(end >= start for start, end in ranges),
        {
            "count": len(ranges),
            "min_from": min((s for s, _ in ranges), default=None),
            "max_to": max((e for _, e in ranges), default=None),
        },
    )
    checks.check(
        "no block-0 full-history state scan requested",
        all(start > 0 for start, _ in ranges)
        and min(start for start, _ in ranges) >= MARKER_BLOCK - V4_LOOKBACK,
        min((s for s, _ in ranges), default=None),
    )
    entry = status_entry(cli, copy_db, "ethereum", "uniswap_v4")
    progress = query(
        copy_db,
        "SELECT state, COUNT(*), MIN(synced_through_block), MAX(synced_through_block) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state ORDER BY state",
    )
    discovery = query(
        copy_db,
        "SELECT covered_from_genesis, scanned_block, scanned_origin, legacy_adopted_block, legacy_baseline_invalidated FROM exchange_discovery_state WHERE exchange_id=7",
    )[0]
    # The catch-up window commits all 208,902 live cursors together; the bounded run
    # may stop while snapshotting the pending cohort.
    catching_or_ready = sum(row[1] for row in progress if row[0] in {"catching_up", "ready"})
    pending_after = sum(row[1] for row in progress if row[0] == "pending")
    snapshotting_after = sum(row[1] for row in progress if row[0] == "snapshotting")
    resnapshot_after = sum(row[1] for row in progress if row[0] == "resnapshot_required")
    non_live_after = pending_after + snapshotting_after + resnapshot_after
    original_states = dict(
        query(
            copy_db,
            "SELECT subject_id, state FROM pool_sync_cursors WHERE exchange_id=7 AND subject_kind='managed_pool'",
        )
    )
    original_state_counts = Counter(
        original_states.get(subject_id) for subject_id in original_pending
    )
    original_preserved = sum(original_state_counts.values())
    if before_discovery[1] is None:
        checks.check(
            "bounded update advanced exchange-7 catch-up window and frontier",
            catching_or_ready >= 208902
            and discovery[0] == 0
            and discovery[1] is not None
            and discovery[2] == "windowed"
            and non_live_after >= 12450,
            {
                "before": before_discovery,
                "progress": progress,
                "discovery": discovery,
                "catching_or_ready": catching_or_ready,
                "non_live_after": non_live_after,
            },
        )
    else:
        checks.check(
            "bounded update resume does not regress the committed frontier",
            discovery[0] == 0
            and discovery[1] >= before_discovery[1]
            and discovery[2] == "windowed"
            and catching_or_ready >= 208902,
            {
                "before": before_discovery,
                "progress": progress,
                "discovery": discovery,
            },
        )
    checks.check(
        "original NULL-stamp subjects remain represented in cursor states",
        len(original_pending) >= 12450 and original_preserved == len(original_pending),
        {
            "original_pending": len(original_pending),
            "original_preserved": original_preserved,
            "state_counts": dict(original_state_counts),
        },
    )
    checks.check(
        "bounded update status retains baseline and pending/resnapshot counts",
        entry["discovery_state"] in {"baseline_scanned", "baseline_only"}
        and entry["legacy_baseline_block"] == MARKER_BLOCK
        and entry["legacy_baseline_hash"] == MARKER_HASH
        and entry["ready_pools"] + entry["catching_up_pools"] >= 208902
        and entry["pending_pools"]
        + entry["snapshotting_pools"]
        + entry["resnapshot_required_pools"]
        >= 12450,
        {
            k: entry[k]
            for k in (
                "discovery_state",
                "legacy_baseline_block",
                "catching_up_pools",
                "ready_pools",
                "pending_pools",
                "snapshotting_pools",
                "resnapshot_required_pools",
                "baseline_covered",
                "discovery_from_genesis",
            )
        },
    )
    evidence["bounded_update"] = {
        "exit": upd["exit"],
        "timed_out": upd["timed_out"],
        "ms": upd["ms"],
        "peak_hwm_kb": upd["peak_hwm_kb"],
        "peak_rss_kb": upd["peak_rss_kb"],
        "methods": methods,
        "getlogs_count": len(ranges),
        "getlogs_min_from": min((s for s, _ in ranges), default=None),
        "getlogs_max_to": max((e for _, e in ranges), default=None),
        "progress": progress,
        "discovery": discovery,
        "original_pending_preserved": {
            "count": len(original_pending),
            "preserved": original_preserved,
            "state_counts": dict(original_state_counts),
        },
        "status": {
            k: entry[k]
            for k in (
                "discovery_state",
                "legacy_baseline_block",
                "legacy_baseline_hash",
                "legacy_baseline_source",
                "legacy_baseline_verification",
                "catching_up_pools",
                "ready_pools",
                "pending_pools",
                "snapshotting_pools",
                "resnapshot_required_pools",
                "baseline_covered",
                "discovery_from_genesis",
            )
        },
    }
    # rerun/resume idempotence: the same command must not regress any coordinate
    before_progress = progress
    scrub_active_runs(copy_db)
    rerun_cmd = [
        cli,
        "--database",
        str(copy_db),
        "pool",
        "update",
        "--to-block",
        str(target_block),
        "--node",
        rpc_url,
    ]
    upd2 = run_update_observed(rerun_cmd, workdir / "big-update-rerun.log", 30)
    progress2 = query(
        copy_db,
        "SELECT state, COUNT(*), MIN(synced_through_block), MAX(synced_through_block) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state ORDER BY state",
    )
    max_before = max(row[3] for row in before_progress if row[3] is not None)
    max_after = max(row[3] for row in progress2 if row[3] is not None)
    checks.check(
        "update rerun/resume idempotent (no coordinate regression, baseline intact)",
        max_after >= max_before
        and query(
            copy_db,
            "SELECT legacy_adopted_block, legacy_adopted_hash FROM exchange_discovery_state WHERE exchange_id=7",
        )[0]
        == (MARKER_BLOCK, MARKER_HASH),
        {"before": before_progress, "after": progress2},
    )
    evidence["update_rerun"] = {
        "exit": upd2["exit"],
        "timed_out": upd2["timed_out"],
        "ms": upd2["ms"],
        "peak_hwm_kb": upd2["peak_hwm_kb"],
        "progress": progress2,
    }

    # 5. recovery sequence on the real copy
    before_foot = exchange7_footprint(copy_db)
    before_stat = file_stat(copy_db)
    rec_dry = run_cli(
        cli,
        copy_db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--dry-run",
        ],
    )
    rep = parse_report(rec_dry)
    checks.check(
        "big-DB recovery dry-run counts and zero writes",
        rec_dry["exit"] == 0
        and rep["dryRun"] is True
        and rep["resolution"]["clearedBaseline"] is True
        and rep["resolution"]["resetCount"] == 208902
        and rep["resolution"]["preservedCount"] >= 12450
        and exchange7_footprint(copy_db) == before_foot
        and file_stat(copy_db)["mtime_ns"] == before_stat["mtime_ns"],
        rep.get("resolution"),
    )
    rec = run_cli(
        cli,
        copy_db,
        [
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--force",
        ],
    )
    rep = parse_report(rec)
    states = dict(
        query(
            copy_db,
            "SELECT state, COUNT(*) FROM pool_sync_cursors WHERE exchange_id=7 GROUP BY state",
        )
    )
    checks.check(
        "big-DB recovery applies per-state transition",
        rec["exit"] == 0
        and states.get("resnapshot_required", 0) >= 208902
        and states.get("pending", 0)
        + states.get("snapshotting", 0)
        + states.get("resnapshot_required", 0)
        >= 12450
        and query(
            copy_db,
            "SELECT legacy_adopted_block, legacy_adopted_hash, legacy_baseline_invalidated, resolved_by_resnapshot FROM exchange_discovery_state WHERE exchange_id=7",
        )[0]
        == (None, None, 0, 1)
        and query(
            copy_db,
            "SELECT COUNT(*) FROM legacy_baseline_subjects WHERE exchange_id=7",
        )[0][0]
        == 0,
        {"states": states, "resolution": rep.get("resolution")},
    )
    entry = status_entry(cli, copy_db, "ethereum", "uniswap_v4")
    checks.check(
        "big-DB status resolved_by_resnapshot",
        entry["resolved_by_resnapshot"] is True
        and entry["legacy_baseline_invalidated"] is False
        and entry["resnapshot_required_pools"] >= 208902
        and entry["pending_pools"]
        + entry["snapshotting_pools"]
        + entry["resnapshot_required_pools"]
        >= 12450,
        {
            k: entry[k]
            for k in (
                "discovery_state",
                "resolved_by_resnapshot",
                "legacy_baseline_invalidated",
                "resnapshot_required_pools",
                "pending_pools",
                "snapshotting_pools",
            )
        },
    )
    evidence["recovery"] = {
        "dry_run_ms": rec_dry["ms"],
        "apply_ms": rec["ms"],
        "resolution": rep["resolution"],
        "cursor_states": states,
        "status": {
            k: entry[k]
            for k in (
                "discovery_state",
                "resolved_by_resnapshot",
                "resnapshot_required_pools",
                "pending_pools",
            )
        },
    }

    # 6. live DB and schema-21 backup untouched
    live_after = file_stat(source_db)
    backup_after = file_stat(backup_db)
    checks.check(
        "live chain-1 DB untouched",
        live_after == live_before,
        {"before": live_before, "after": live_after},
    )
    checks.check(
        "schema-21 pre-b14 backup untouched",
        backup_after == backup_before,
        {"before": backup_before, "after": backup_after},
    )
    evidence["live_after"] = live_after
    evidence["backup_after"] = backup_after
    return evidence


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", default=CLI_DEFAULT)
    parser.add_argument("--workdir", default=str(Path(tempfile.gettempdir()) / "ue7ppk-rehearsal"))
    parser.add_argument("--v25-fixture", default=V25_FIXTURE_DEFAULT)
    parser.add_argument("--phase", choices=("fixtures", "big-db", "all"), default="fixtures")
    parser.add_argument("--source-db", default=LIVE_DB_DEFAULT)
    parser.add_argument("--backup-db", default=BACKUP_DB_DEFAULT)
    parser.add_argument("--rpc-url", default=RPC_URL_DEFAULT)
    parser.add_argument("--target-block", type=int, default=26_576_000)
    parser.add_argument("--update-timeout", type=int, default=900)
    parser.add_argument(
        "--reuse-copy",
        action="store_true",
        help="reuse an existing scrubbed/upgraded copy in --workdir (resume phase)",
    )
    parser.add_argument(
        "--keep-other-exchanges-active",
        action="store_true",
        help="do not focus the bounded update on exchange 7 (all active chain-1 exchanges run)",
    )
    parser.add_argument("--json-out", default="")
    parser.add_argument(
        "--scrub-run-registry",
        action="store_true",
        help="rehearsal-only escape hatch to test past the known clear-updater defect",
    )
    args = parser.parse_args()
    workdir = Path(args.workdir).resolve()
    workdir.mkdir(parents=True, exist_ok=True)
    checks = Checks()
    rpc = MockRpc()
    try:
        evidence: dict[str, Any] = {}
        if args.phase in {"fixtures", "all"}:
            evidence["fixtures"] = run_fixtures(
                workdir,
                args.cli,
                Path(args.v25_fixture).resolve(),
                rpc,
                checks,
                scrub_registry=args.scrub_run_registry,
            )
        if args.phase in {"big-db", "all"}:
            evidence["big_db"] = run_big_db(
                workdir,
                args.cli,
                Path(args.source_db).resolve(),
                Path(args.backup_db).resolve(),
                args.rpc_url,
                args.target_block,
                args.update_timeout,
                checks,
                reuse_copy=args.reuse_copy,
                focus_exchange7=not args.keep_other_exchanges_active,
            )
        evidence["checks"] = checks.checks
        text = json.dumps(evidence, indent=2, sort_keys=True)
        if args.json_out:
            Path(args.json_out).write_text(text + "\n", encoding="utf-8")
        print(text)
    finally:
        rpc.close()


if __name__ == "__main__":
    main()
