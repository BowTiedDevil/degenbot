"""Coordinator-backed Python `run_pool_update` entry surface."""

from __future__ import annotations

import json
import signal
import sqlite3
import subprocess  # ruff: ignore[suspicious-subprocess-import] -- fixed argv subprocess regression
import sys
import threading
from typing import TYPE_CHECKING

import pytest

from degenbot.checksum_cache import get_checksum_address
from degenbot.db import ExchangeActivationSeed, ExchangeConfigWriter, db_upgrade_database
from degenbot.updater import CancelHandle, run_pool_update
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    import pathlib

CHAIN_ID = 8453
UNISWAP_V3_FACTORY = get_checksum_address("0x1F98431c8aD98523631AE4a59f267346ea31F984")
UNROUTABLE_RPC = "http://127.0.0.1:1"


def _active_db(path: pathlib.Path) -> pathlib.Path:
    """A migrated DB with one active cold-boot exchange (no RPC needed)."""
    db_upgrade_database(str(path))
    writer = ExchangeConfigWriter(str(path))
    writer.activate(
        ExchangeActivationSeed(
            chain_id=CHAIN_ID,
            name="uniswap_v3",
            factory=UNISWAP_V3_FACTORY,
            deployer=None,
        )
    )
    del writer
    return path


def test_retired_pool_update_kwargs_are_rejected() -> None:
    cancel = CancelHandle()
    for kwargs in (
        {"chunk_size": 10},
        {"max_block_range": 10_000},
        {"verify_all_interval": 1_000_000},
        {"verify_all_at_completion": False},
        {"verify_chunk": False},
        {"max_chunks": 1},
    ):
        with pytest.raises(TypeError):
            run_pool_update(  # type: ignore[call-arg]
                "unused.db",
                CHAIN_ID,
                None,
                UNROUTABLE_RPC,
                cancel,
                **kwargs,
            )


def test_follow_and_to_block_are_mutually_exclusive(tmp_path: pathlib.Path) -> None:
    with pytest.raises(ValueError, match="mutually exclusive"):
        run_pool_update(
            str(tmp_path / "unused.db"),
            CHAIN_ID,
            100,
            UNROUTABLE_RPC,
            CancelHandle(),
            follow=True,
        )


def test_follow_rejects_zero_poll_interval(tmp_path: pathlib.Path) -> None:
    with pytest.raises(ValueError, match="poll_interval_ms"):
        run_pool_update(
            str(tmp_path / "unused.db"),
            CHAIN_ID,
            None,
            UNROUTABLE_RPC,
            CancelHandle(),
            follow=True,
            poll_interval_ms=0,
        )


def test_cancelled_follow_returns_truthful_partial_report(
    tmp_path: pathlib.Path,
) -> None:
    db = _active_db(tmp_path / "follow.db")
    cancel = CancelHandle()
    cancel.cancel()

    report = run_pool_update(
        database_path=str(db),
        chain_id=CHAIN_ID,
        to_block=None,
        rpc_url=UNROUTABLE_RPC,
        cancel_handle=cancel,
        follow=True,
        poll_interval_ms=10,
    )

    assert report["outcome"] == "cancelled"
    assert report["complete"] is False
    assert report["follow"] is True
    assert report["policy"] == "follow"
    assert report["poll_interval_ms"] == 10
    assert report["target"] is None
    assert report["pending"] == 0
    assert report["total"] == 0
    assert report["batches"] == []
    assert len(report["exchanges"]) == 1
    exchange = report["exchanges"][0]
    assert exchange["name"] == "uniswap_v3"
    assert exchange["stop"] == "cancelled"
    assert exchange["pending"] == 0
    assert exchange["coverage"] is None
    assert exchange["scan_frontier"] is None
    assert exchange["last_head"] is None
    assert "min_synced_through" in report
    assert report["aborted_batches"] == 0


def test_one_shot_no_active_exchange_returns_complete_report(
    tmp_path: pathlib.Path,
) -> None:
    db = tmp_path / "empty.db"
    db_upgrade_database(str(db))

    report = run_pool_update(
        database_path=str(db),
        chain_id=CHAIN_ID,
        to_block=100,
        rpc_url=UNROUTABLE_RPC,
        cancel_handle=CancelHandle(),
    )

    assert report["outcome"] == "no_active_exchanges"
    assert report["complete"] is True
    assert report["follow"] is False
    assert report["policy"] == "one_shot"
    assert report["target"] == 100
    assert report["pending"] == 0
    assert report["batches"] == []


def _rpc_header(number: int) -> dict[str, str]:
    def word(fill: int) -> str:
        return "0x" + format(fill, "064x")

    return {
        "number": hex(number),
        "hash": word(number),
        "parentHash": word(max(number - 1, 0)),
        "sha3Uncles": "0x" + "11" * 32,
        "miner": "0x" + "ee" * 20,
        "stateRoot": "0x" + "22" * 32,
        "transactionsRoot": "0x" + "33" * 32,
        "receiptsRoot": "0x" + "44" * 32,
        "logsBloom": "0x" + "00" * 256,
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x64",
        "extraData": "0x",
        "mixHash": "0x" + "55" * 32,
        "nonce": "0x0000000000000000",
        "totalDifficulty": "0x1",
        "size": "0x20a",
    }


class _CoordinatorNode(FakeHeadNode):
    """A tiny node answering the empty-exchange coordinator's RPC surface."""

    def __init__(self) -> None:
        self.idle_read = threading.Event()
        self.log_seen = False
        super().__init__(head=100, finalized=50)

    def _answer(self, request: dict[str, object]) -> dict[str, object]:
        method = request.get("method")
        request_id = request.get("id")
        if method == "eth_chainId":
            return {"jsonrpc": "2.0", "id": request_id, "result": hex(self.chain_id)}
        if method == "eth_getLogs":
            self.log_seen = True
            return {"jsonrpc": "2.0", "id": request_id, "result": []}
        if method == "eth_call":
            return {"jsonrpc": "2.0", "id": request_id, "result": "0x" + "00" * 32}
        if method == "eth_blockNumber":
            if self.log_seen:
                self.idle_read.set()
            return {
                "jsonrpc": "2.0",
                "id": request_id,
                "result": hex(self._heights["latest"]),
            }
        if method == "eth_getBlockByNumber":
            params = request.get("params") or [None]
            tag = str(params[0])
            if tag in self._heights:
                height = self._heights[tag]
            elif tag.startswith("0x"):
                height = int(tag, 16)
            else:
                height = None
            result = _rpc_header(height) if height is not None else None
            return {"jsonrpc": "2.0", "id": request_id, "result": result}
        return {
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": f"no {method} answer"},
        }


def test_one_shot_empty_exchange_with_explicit_ceiling_is_complete(
    tmp_path: pathlib.Path,
) -> None:
    db = _active_db(tmp_path / "empty-active.db")
    node = _CoordinatorNode()
    try:
        report = run_pool_update(
            database_path=str(db),
            chain_id=CHAIN_ID,
            to_block=100,
            rpc_url=node.url,
            cancel_handle=CancelHandle(),
        )
    finally:
        node.close()
    assert report["outcome"] == "complete"
    assert report["complete"] is True
    assert report["target"] == 100
    assert report["total"] == 0
    assert report["min_synced_through"] is None
    assert len(report["exchanges"]) == 1
    exchange = report["exchanges"][0]
    assert exchange["name"] == "uniswap_v3"
    assert exchange["stop"] == "complete"
    assert exchange["pending"] == 0
    assert exchange["coverage"] is None
    assert exchange["scan_frontier"] == {
        "block": 100,
        "hash": "0x" + format(100, "064x"),
        "origin": "genesis",
    }


def test_pre_cancel_reports_durable_pending_state(tmp_path: pathlib.Path) -> None:
    db = tmp_path / "pending.db"
    db_upgrade_database(str(db))
    writer = ExchangeConfigWriter(str(db))
    writer.activate(
        ExchangeActivationSeed(
            chain_id=CHAIN_ID,
            name="uniswap_v2",
            factory=get_checksum_address("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"),
            deployer=None,
        )
    )
    writer.activate(
        ExchangeActivationSeed(
            chain_id=CHAIN_ID,
            name="pancakeswap_v2",
            factory=get_checksum_address("0x1097053Fd2ea711dad45caCcc45EfF7548fCB362"),
            deployer=None,
        )
    )
    del writer
    con = sqlite3.connect(db)
    try:
        exchanges = dict(con.execute("SELECT name, id FROM exchanges ORDER BY id").fetchall())
        assert set(exchanges) == {"uniswap_v2", "pancakeswap_v2"}
        con.executemany(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (?, ?, ?)",
            [
                (1, CHAIN_ID, "0x" + "01" * 20),
                (2, CHAIN_ID, "0x" + "02" * 20),
                (3, CHAIN_ID, "0x" + "03" * 20),
                (4, CHAIN_ID, "0x" + "04" * 20),
            ],
        )
        con.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) "
            "VALUES (1, ?, ?, 'uniswap_v2', 1, 2, ?), (2, ?, ?, 'pancakeswap_v2', 3, 4, ?)",
            (
                "0x" + "81" * 20,
                CHAIN_ID,
                exchanges["uniswap_v2"],
                "0x" + "82" * 20,
                CHAIN_ID,
                exchanges["pancakeswap_v2"],
            ),
        )
        con.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) "
            "VALUES (1, 3, 3, 1000)"
        )
        con.execute(
            "INSERT INTO pancakeswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) "
            "VALUES (2, 3, 3, 1000)"
        )
        con.executemany(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) "
            "VALUES ('pool', ?, ?, 'discovered')",
            [(1, exchanges["uniswap_v2"]), (2, exchanges["pancakeswap_v2"])],
        )
        con.executemany(
            "INSERT INTO exchange_scan_frontiers "
            "(exchange_id, last_scanned_block, last_scanned_hash, origin) "
            "VALUES (?, 80, ?, 'windowed')",
            [
                (exchanges["uniswap_v2"], "0x" + "ab" * 32),
                (exchanges["pancakeswap_v2"], "0x" + "ab" * 32),
            ],
        )
        con.commit()
    finally:
        con.close()
    cancel = CancelHandle()
    cancel.cancel()
    report = run_pool_update(
        database_path=str(db),
        chain_id=CHAIN_ID,
        to_block=100,
        rpc_url=UNROUTABLE_RPC,
        cancel_handle=cancel,
    )
    assert report["outcome"] == "cancelled"
    assert report["complete"] is False
    assert report["total"] == 2
    assert report["pending"] == 2
    assert report["discovered"] == 2
    assert report["min_synced_through"] is None
    assert [entry["name"] for entry in report["exchanges"]] == [
        "uniswap_v2",
        "pancakeswap_v2",
    ]
    for entry in report["exchanges"]:
        assert entry["stop"] == "cancelled"
        assert entry["pending"] == 1
        assert entry["coverage"] is None
        assert entry["last_head"] is None
        assert entry["scan_frontier"] == {
            "block": 80,
            "hash": "0x" + "ab" * 32,
            "origin": "windowed",
        }


def _sigint_child_script() -> str:
    return """
import json, signal, sys
from degenbot.updater import CancelHandle, run_pool_update

mode = sys.argv[3]
cancel = CancelHandle()
if mode == "handler":
    signal.signal(signal.SIGINT, lambda *_: cancel.cancel())
print("READY", flush=True)
report = run_pool_update(
    sys.argv[1], 8453, None, sys.argv[2], cancel, follow=True, poll_interval_ms=10
)
print(json.dumps(report), flush=True)
"""


@pytest.mark.parametrize("mode", ["handler", "default"])
def test_follow_sigint_stops_detached_run_without_hanging(
    tmp_path: pathlib.Path, mode: str
) -> None:
    db = _active_db(tmp_path / f"sigint-{mode}.db")
    node = _CoordinatorNode()
    process = subprocess.Popen(  # ruff: ignore[subprocess-without-shell-equals-true] -- fixed argv, no shell
        [sys.executable, "-c", _sigint_child_script(), str(db), node.url, mode],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert process.stdout is not None
        assert process.stdout.readline().strip() == "READY"
        assert node.idle_read.wait(timeout=10), "follow run never reached the idle head poll"
        process.send_signal(signal.SIGINT)
        stdout, stderr = process.communicate(timeout=10)
    except subprocess.TimeoutExpired:
        process.kill()
        stdout, stderr = process.communicate()
        pytest.fail(f"follow SIGINT hung in mode {mode}: {stdout!r} {stderr!r}")
    finally:
        node.close()
    if mode == "handler":
        assert process.returncode == 0, stderr
        report = json.loads(stdout.strip().splitlines()[-1])
        assert report["outcome"] == "cancelled"
        assert report["complete"] is False
        assert report["pending"] == 0
        assert len(report["exchanges"]) == 1
        exchange = report["exchanges"][0]
        assert exchange["name"] == "uniswap_v3"
        assert exchange["stop"] == "cancelled"
        assert exchange["pending"] == 0
        assert exchange["scan_frontier"]["block"] == 100
        assert exchange["last_head"] == 100
    else:
        assert process.returncode != 0
        assert "KeyboardInterrupt" in stderr
