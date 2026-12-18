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
from collections.abc import Callable, Iterator
from typing import Any

import pytest

from degenbot.aave.analysis.orchestrator import DatabasePositionQuery
from degenbot.db import analyze_aave_user_position
from tests.helpers.fake_head_node import FakeHeadNode

FIXTURE_DIR = pathlib.Path("rust/crates/foundation/degenbot-db/tests/fixtures")
DB_PATH = FIXTURE_DIR / "aave_parity.db"
EXPECTED_PATH = FIXTURE_DIR / "aave_parity_expected.json"

CHAIN = 8453
HEAD = 20_000_000
FINALIZED = HEAD - 64


def _expected() -> dict:
    return json.loads(EXPECTED_PATH.read_text())


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The endpoint the query's one chain observation is minted from."""
    fake = FakeHeadNode(chain_id=CHAIN, head=HEAD, finalized=FINALIZED)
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
def query(node: FakeHeadNode, database: pathlib.Path) -> DatabasePositionQuery:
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
        self, node: FakeHeadNode, database: pathlib.Path
    ) -> None:
        """Construction reads the latest/finalized pair before answering reads."""
        query = DatabasePositionQuery(database, node.url)

        assert sorted(node.tag_reads) == ["finalized", "latest"]
        assert query.get_account(1, 1) is not None

    def test_aggregate_calls_reuse_the_observation(
        self, node: FakeHeadNode, database: pathlib.Path, market_id: int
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
        self, node: FakeHeadNode, tmp_path: pathlib.Path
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

        # The case pins that the refusal is NOT the open failure, so no single
        # message pattern can express it.
        with pytest.raises(ValueError) as unreachable:  # ruff: ignore[pytest-raises-too-broad]
            DatabasePositionQuery(tmp_path, "http://127.0.0.1:1")
        assert "cannot open database at" not in str(unreachable.value)


class TestEndToEndAnalysis:
    """The orchestrator drives the aggregates into the Rust analysis seam."""

    def test_analyze_positions_for_market_runs(
        self,
        node: FakeHeadNode,
        database: pathlib.Path,
        governed_holder: Callable[[dict[str, str]], None],
    ) -> None:
        """The orchestrator resolves its endpoint, reads the aggregates, and buckets."""
        from degenbot.aave.analysis.orchestrator import (
            analyze_positions_for_market,
        )

        governed_holder({
            "DEGENBOT_DEFAULT_CHAIN_ID": str(CHAIN),
            f"DEGENBOT_RPC_CHAINID_{CHAIN}": node.url,
        })
        expected = _expected()

        # The frozen market carries no oracle contract, so the driver resolves
        # its endpoint, reads the aggregate, and stops at the analysis seam: a
        # funded position with no oracle price has no ratio to report.
        with pytest.raises(ValueError, match="no oracle price for"):
            analyze_positions_for_market(database, expected["market_id"])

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
            # The seam prices every leg the account actually holds: an unpriced
            # leg refuses the whole summary, so a fixture that wants a ratio
            # supplies the price map it owns.
            prices = {
                position["underlying_address"]: 10**8
                for position in (*account["collateral"], *account["debt"])
            }
            summary = analyze_aave_user_position(
                account["user"],
                account["collateral"],
                account["debt"],
                account["collateral_config"],
                prices,
            )
            result.categorize(summary)
        result.sort_by_risk()
        assert result.total_users == len(users)


class TestRiskRankingParity:
    """The Python bucket sort matches the Rust risk order."""

    UNIT_PRICE = 10**8
    COLLATERAL_ASSET = "0x0000000000000000000000000000000000000001"
    DEBT_ASSET = "0x0000000000000000000000000000000000000002"

    def _summary(
        self,
        *,
        collateral_enabled: bool,
        collateral_balance: int,
        debt_balance: int,
    ) -> Any:
        user = {
            "id": 1,
            "address": "0x0000000000000000000000000000000000000099",
            "market_id": 1,
            "e_mode": 0,
            "is_isolation_mode": False,
            "isolation_mode_debt": 0,
            "isolation_debt_ceiling": None,
        }
        collateral = [
            {
                "asset_id": 1,
                "balance": collateral_balance,
                "underlying_address": self.COLLATERAL_ASSET,
                "underlying_symbol": "WETH",
                "liquidity_index": 10**27,
                "e_mode_category_id": None,
                "asset_lt": 8000,
                "asset_ltv": 7500,
                "emode_lt": None,
                "emode_ltv": None,
            }
        ]
        debt = (
            [
                {
                    "asset_id": 2,
                    "balance": debt_balance,
                    "underlying_address": self.DEBT_ASSET,
                    "underlying_symbol": "USDC",
                    "borrow_index": 10**27,
                    "e_mode_category_id": None,
                }
            ]
            if debt_balance
            else []
        )
        prices = {
            self.COLLATERAL_ASSET: self.UNIT_PRICE,
            self.DEBT_ASSET: self.UNIT_PRICE,
        }
        return analyze_aave_user_position(user, collateral, debt, {1: collateral_enabled}, prices)

    def test_sort_by_risk_parity_with_rust_order(self) -> None:
        """Same fixture and exact order as Rust `sort_by_risk_ranks_zero_first_and_absent_last`.

        ``Some(0.0)`` (disabled collateral) ranks first, ``Some(1.0)`` next,
        ``None`` (no debt) last.
        """
        from degenbot.aave.analysis.orchestrator import PositionAnalysisResult

        zero = self._summary(collateral_enabled=False, collateral_balance=1000, debt_balance=500)
        one = self._summary(collateral_enabled=True, collateral_balance=1000, debt_balance=800)
        absent = self._summary(collateral_enabled=True, collateral_balance=1000, debt_balance=0)
        assert [zero.health_factor, one.health_factor, absent.health_factor] == [
            0.0,
            1.0,
            None,
        ]

        result = PositionAnalysisResult()
        result.at_risk_users.extend([one, absent, zero])
        result.liquidatable_users.extend([absent, one, zero])
        result.sort_by_risk()

        assert [s.health_factor for s in result.at_risk_users] == [0.0, 1.0, None]
        assert [s.health_factor for s in result.liquidatable_users] == [0.0, 1.0, None]
