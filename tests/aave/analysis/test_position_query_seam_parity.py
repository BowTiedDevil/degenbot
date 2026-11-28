"""Parity + delegation tests for the Aave V3 position read aggregates.

Driven by the frozen `aave_parity_expected.json` oracle (dumped from the
pre-cutover legacy reader) and the committed `aave_parity.db` fixture: the
policy-marked `Observe`-session aggregates behind
`degenbot.aave.analysis.orchestrator.DatabasePositionQuery` return exactly the
frozen rows and values, and the orchestrator drives them end-to-end.

A local fake endpoint answers the head pair the query's one chain observation is
minted from, so the whole module stays offline. The observation tests assert
that construction acquires that observation before the database is opened, and
that every later aggregate call answers from the observation it already holds
instead of issuing more RPC.
"""

import json
import pathlib
import shutil
import threading
from collections.abc import Callable, Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from degenbot.aave.analysis.orchestrator import DatabasePositionQuery
from degenbot.db import analyze_aave_user_position

FIXTURE_DIR = pathlib.Path("rust/crates/foundation/degenbot-db/tests/fixtures")
DB_PATH = FIXTURE_DIR / "aave_parity.db"
EXPECTED_PATH = FIXTURE_DIR / "aave_parity_expected.json"

CHAIN = 8453
HEAD = 20_000_000
FINALIZED = HEAD - 64
_TAG_HEIGHTS = {"latest": HEAD, "finalized": FINALIZED}


def _expected() -> dict:
    return json.loads(EXPECTED_PATH.read_text())


def _hex(value: int) -> str:
    return hex(value)


def _header(number: int) -> dict[str, str]:
    """Build the complete header alloy requires for one resolved tag."""
    return {
        "number": _hex(number),
        "hash": "0x" + format(number, "064x"),
        "parentHash": "0x" + format(number - 1, "064x"),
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


class _FakeHeadNode:
    """A JSON-RPC endpoint answering the latest/finalized pair, and nothing else.

    `tag_reads` is the wire's own record of every block tag the endpoint was
    asked for, so a test can assert how many observation reads a construction
    and its aggregate calls performed.
    """

    def __init__(self) -> None:
        self.tag_reads: list[str] = []
        node = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length) or b"{}")
                payload = json.dumps(node._reply(request)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args: Any) -> None:
                """Keep the fake node off the test log."""

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def _reply(self, request: Any) -> Any:
        if isinstance(request, list):
            return [self._answer(item) for item in request]
        return self._answer(request)

    def _answer(self, request: dict[str, Any]) -> dict[str, Any]:
        method = request.get("method")
        if method == "eth_chainId":
            return {"jsonrpc": "2.0", "id": request.get("id"), "result": _hex(CHAIN)}
        if method == "eth_getBlockByNumber":
            tag = (request.get("params") or [None])[0]
            self.tag_reads.append(str(tag))
            height = _TAG_HEIGHTS.get(str(tag))
            result = _header(height) if height is not None else None
            return {"jsonrpc": "2.0", "id": request.get("id"), "result": result}
        return {
            "jsonrpc": "2.0",
            "id": request.get("id"),
            "error": {"code": -32601, "message": f"the fake node serves no {method} answer"},
        }

    @property
    def url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def close(self) -> None:
        """Stop serving: `shutdown` returns once the loop exits, so the join reaps it."""
        self._server.shutdown()
        self._server.server_close()
        self._thread.join()


@pytest.fixture
def node() -> Iterator[_FakeHeadNode]:
    """The endpoint the query's one chain observation is minted from."""
    fake = _FakeHeadNode()
    try:
        yield fake
    finally:
        fake.close()


@pytest.fixture
def database(tmp_path: pathlib.Path) -> pathlib.Path:
    """A writable copy of the frozen fixture.

    A read session takes shared maintenance participation, which creates a lock
    file beside the database, so the committed fixture itself is never touched.
    """
    copy = tmp_path / DB_PATH.name
    shutil.copyfile(DB_PATH, copy)
    return copy


@pytest.fixture
def query(node: _FakeHeadNode, database: pathlib.Path) -> DatabasePositionQuery:
    return DatabasePositionQuery(database, node.url)


@pytest.fixture
def market_id() -> int:
    return _expected()["market_id"]


class TestMarketAggregate:
    """The market's whole read population matches the frozen legacy oracle."""

    def test_users_with_debt(self, query: DatabasePositionQuery, market_id: int) -> None:
        """User count + fields match the oracle (user 3 with no debt is filtered out)."""
        users = query.get_market_snapshot(market_id)["users_with_debt"]
        expected = _expected()["users"]
        assert len(users) == len(expected) == 3
        for got, exp in zip(users, expected, strict=True):
            assert got["id"] == exp["id"]
            assert got["address"] == exp["address"]
            assert got["market_id"] == exp["market_id"]
            assert got["e_mode"] == exp["e_mode"]
            assert got["is_isolation_mode"] == exp["is_isolation_mode"]
            assert got["isolation_mode_debt"] == int(exp["isolation_mode_debt"])
            ceiling = exp["isolation_debt_ceiling"]
            assert got["isolation_debt_ceiling"] == (int(ceiling) if ceiling is not None else None)

    def test_oracle_address(self, query: DatabasePositionQuery, market_id: int) -> None:
        """The PRICE_ORACLE address matches the oracle."""
        assert (
            query.get_market_snapshot(market_id)["oracle_address"] == _expected()["oracle_address"]
        )

    def test_asset_addresses(self, query: DatabasePositionQuery, market_id: int) -> None:
        """The distinct underlying-token address set matches the oracle."""
        assert set(query.get_market_snapshot(market_id)["asset_addresses"]) == set(
            _expected()["asset_addresses"]
        )

    def test_limit_sliced(self, query: DatabasePositionQuery, market_id: int) -> None:
        """limit slices after the debt-presence filter."""
        limited = query.get_market_snapshot(market_id, limit=1)["users_with_debt"]
        all_users = query.get_market_snapshot(market_id)["users_with_debt"]
        assert len(limited) == 1
        assert limited[0]["id"] == all_users[0]["id"]

    def test_isolation_debt_ceiling_materialized(
        self, query: DatabasePositionQuery, market_id: int
    ) -> None:
        """User 2 (isolation mode) has the debt ceiling from the asset_config join."""
        users = query.get_market_snapshot(market_id)["users_with_debt"]
        user2 = next(u for u in users if u["is_isolation_mode"])
        assert user2["isolation_debt_ceiling"] is not None
        assert user2["isolation_debt_ceiling"] > 0


class TestAccountAggregate:
    """One account's whole read matches the frozen legacy oracle."""

    @staticmethod
    def _account(query: DatabasePositionQuery, user: dict) -> dict[str, Any]:
        account = query.get_account(user["market_id"], user["id"])
        assert account is not None
        return account

    def test_user_row(self, query: DatabasePositionQuery, market_id: int) -> None:
        """The account's user row is the market population's own row."""
        for user in query.get_market_snapshot(market_id)["users_with_debt"]:
            assert self._account(query, user)["user"] == user

    def test_collateral(self, query: DatabasePositionQuery, market_id: int) -> None:
        """Collateral rows (joined asset/config/emode/underlying) match the oracle."""
        population = query.get_market_snapshot(market_id)["users_with_debt"]
        for user, exp_user in zip(population, _expected()["users"], strict=True):
            rows = self._account(query, user)["collateral"]
            assert len(rows) == len(exp_user["collateral"])
            for got, exp in zip(rows, exp_user["collateral"], strict=True):
                assert got["asset_id"] == exp["asset_id"]
                assert got["balance"] == int(exp["balance"])
                assert got["underlying_address"] == exp["underlying_address"]
                assert got["underlying_symbol"] == exp["underlying_symbol"]
                assert got["liquidity_index"] == int(exp["liquidity_index"])
                assert got["e_mode_category_id"] == exp["e_mode_category_id"]
                assert got["asset_lt"] == exp["asset_lt"]
                assert got["asset_ltv"] == exp["asset_ltv"]
                assert got["emode_lt"] == exp["emode_lt"]
                assert got["emode_ltv"] == exp["emode_ltv"]

    def test_debt(self, query: DatabasePositionQuery, market_id: int) -> None:
        """Debt rows (joined asset/emode/underlying) match the oracle."""
        population = query.get_market_snapshot(market_id)["users_with_debt"]
        for user, exp_user in zip(population, _expected()["users"], strict=True):
            rows = self._account(query, user)["debt"]
            assert len(rows) == len(exp_user["debt"])
            for got, exp in zip(rows, exp_user["debt"], strict=True):
                assert got["asset_id"] == exp["asset_id"]
                assert got["balance"] == int(exp["balance"])
                assert got["underlying_address"] == exp["underlying_address"]
                assert got["underlying_symbol"] == exp["underlying_symbol"]
                assert got["borrow_index"] == int(exp["borrow_index"])
                assert got["e_mode_category_id"] == exp["e_mode_category_id"]

    def test_collateral_config(self, query: DatabasePositionQuery, market_id: int) -> None:
        """The asset_id to enabled map matches the oracle."""
        population = query.get_market_snapshot(market_id)["users_with_debt"]
        for user, exp_user in zip(population, _expected()["users"], strict=True):
            cfg = self._account(query, user)["collateral_config"]
            assert cfg == {int(k): v for k, v in exp_user["collateral_config_map"].items()}

    def test_missing_user_is_none(self, query: DatabasePositionQuery, market_id: int) -> None:
        """A user id the market does not hold reads as None, not an error."""
        assert query.get_account(market_id, 999_999) is None

    def test_cross_market_user_is_not_this_market_s_account(
        self, query: DatabasePositionQuery, market_id: int
    ) -> None:
        """A user id from another market misses under this market's scope."""
        for user in _expected()["users"]:
            assert query.get_account(market_id + 1, user["id"]) is None


class TestObservation:
    """The query's one observation is acquired once, outside the database."""

    def test_construction_acquires_the_head_pair(
        self, node: _FakeHeadNode, database: pathlib.Path
    ) -> None:
        """Construction reads the latest/finalized pair before answering reads."""
        query = DatabasePositionQuery(database, node.url)

        assert sorted(node.tag_reads) == ["finalized", "latest"]
        assert query.get_account(1, 1) is not None

    def test_aggregate_calls_reuse_the_observation(
        self, node: _FakeHeadNode, database: pathlib.Path, market_id: int
    ) -> None:
        """Repeated aggregate calls issue no further RPC."""
        query = DatabasePositionQuery(database, node.url)
        reads_at_construction = list(node.tag_reads)

        market = query.get_market_snapshot(market_id)
        for user in market["users_with_debt"]:
            query.get_account(market_id, user["id"])
        query.get_market_snapshot(market_id, limit=1)
        query.get_account(market_id, 999_999)

        assert node.tag_reads == reads_at_construction

    def test_observation_acquisition_precedes_the_database_open(
        self, node: _FakeHeadNode, tmp_path: pathlib.Path
    ) -> None:
        """The endpoint is read before any SQLite connection exists.

        A database path SQLite cannot open still reports the open failure -- the
        observation it guards was already acquired -- while an unreachable
        endpoint over the same path reports the observation failure, so the
        acquisition is provably the first of the two.
        """
        with pytest.raises(ValueError, match="cannot open database at"):
            DatabasePositionQuery(tmp_path, node.url)
        assert node.tag_reads, "the observation was acquired before the open refused"

        with pytest.raises(ValueError) as unreachable:
            DatabasePositionQuery(tmp_path, "http://127.0.0.1:1")
        assert "cannot open database at" not in str(unreachable.value)


class TestEndToEndAnalysis:
    """The orchestrator drives the aggregates into the Rust analysis seam."""

    def test_analyze_positions_for_market_runs(
        self,
        node: _FakeHeadNode,
        database: pathlib.Path,
        governed_holder: Callable[[dict[str, str]], None],
    ) -> None:
        """The orchestrator resolves its endpoint, reads the aggregates, and buckets."""
        from degenbot.aave.analysis.orchestrator import (
            PositionAnalysisResult,
            analyze_positions_for_market,
        )

        governed_holder({
            "DEGENBOT_DEFAULT_CHAIN_ID": str(CHAIN),
            f"DEGENBOT_RPC_HTTP_CHAINID_{CHAIN}": node.url,
        })
        expected = _expected()

        result = analyze_positions_for_market(database, expected["market_id"])

        assert isinstance(result, PositionAnalysisResult)
        assert result.total_users == len(expected["users"])
        for bucket in (result.safe_users, result.at_risk_users, result.liquidatable_users):
            for summary in bucket:
                assert summary.health_factor is not None or not summary.has_debt

    def test_the_analysis_seam_consumes_the_account_aggregate(
        self, query: DatabasePositionQuery, market_id: int
    ) -> None:
        """The per-user seam input is one account snapshot's four arms."""
        from degenbot.aave.analysis.orchestrator import PositionAnalysisResult

        result = PositionAnalysisResult()
        users = query.get_market_snapshot(market_id)["users_with_debt"]
        for user in users:
            account = query.get_account(market_id, user["id"])
            assert account is not None
            summary = analyze_aave_user_position(
                account["user"],
                account["collateral"],
                account["debt"],
                account["collateral_config"],
                None,
            )
            result.categorize(summary)
        result.sort_by_risk()
        assert result.total_users == len(users)
