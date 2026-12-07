"""I/O orchestration for Aave V3 position analysis.

A thin Python driver shell over the Rust ``degenbot-aave::analysis`` core
(ADR-005 three-layer architecture). The pure math (health-factor / LTV /
eMode / isolation / scaled-balance calc) lives in Rust; this module owns only
the I/O orchestration: resolve the DB path, fetch users / positions / prices
via Rust-backed readers, drive the per-user Rust analysis seam, and bucket the
results.

The pure-math + typing-seam half of this package is GONE — the Rust
``degenbot-aave::analysis`` core owns it at byte-identical parity, which the
parity gate (``docs/architecture/parity-gate.md``) verifies.
The ``PositionAnalysisResult`` bucket-sorter stays here (it's trivial Python, not math).
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from degenbot.aave import AavePriceOracle
from degenbot.checksum_cache import get_checksum_address
from degenbot.config import resolve_chain_id, resolve_http_rpc_uri
from degenbot.db import DatabasePositionQuery as _EnginePositionQuery
from degenbot.db import (
    UserPositionSummary,
    analyze_aave_user_position,
)
from degenbot.logging import logger

if TYPE_CHECKING:
    import pathlib

    from degenbot.provider import AlloyProvider
    from degenbot.types.chain import ChecksummedAddress


class DatabasePositionQuery:
    """PositionQuery backed by the Rust ``_EnginePositionQuery`` reader.

    Every read is one policy-marked ``Observe`` session over one explicit,
    file-backed database path (ADR-112 D3/D4), read against the chain
    observation the Rust handle acquires from ``rpc_url`` at construction.
    There is no per-field read surface: the related facts a position analysis
    needs come as the market aggregate and one account aggregate per user.
    """

    def __init__(self, database_path: pathlib.Path, rpc_url: str) -> None:
        """Open the Rust read handle over ``database_path``, observing ``rpc_url``."""
        self._rust = _EnginePositionQuery(str(database_path), rpc_url)

    def _handle(self) -> _EnginePositionQuery:
        return self._rust

    def get_market_snapshot(self, market_id: int, limit: int | None = None) -> dict[str, Any]:
        """Get one market's users-with-debt, price oracle, and asset addresses.

        Returns:
            The nested market snapshot (``users_with_debt``,
            ``oracle_address``, ``asset_addresses``), addresses checksummed to
            match the price-map keys the analysis seam consumes.

        """
        snapshot = self._handle().get_market_snapshot(market_id, limit)
        oracle_address = snapshot["oracle_address"]
        return {
            "users_with_debt": [_checksum_user(u) for u in snapshot["users_with_debt"]],
            "oracle_address": (
                get_checksum_address(oracle_address) if oracle_address is not None else None
            ),
            "asset_addresses": [get_checksum_address(a) for a in snapshot["asset_addresses"]],
        }

    def get_account(self, market_id: int, user_id: int) -> dict[str, Any] | None:
        """Get one account's user row, positions, and collateral configuration.

        Returns:
            The nested account snapshot (``user``, ``collateral``, ``debt``,
            ``collateral_config``) with addresses checksummed, or ``None`` when
            ``market_id`` holds no such account.

        """
        account = self._handle().get_account(market_id, user_id)
        if account is None:
            return None
        return {
            "user": _checksum_user(account["user"]),
            "collateral": [_checksum_collateral(r) for r in account["collateral"]],
            "debt": [_checksum_debt(r) for r in account["debt"]],
            "collateral_config": account["collateral_config"],
        }


class OraclePriceFetcher:
    """PriceFetcher using the Aave oracle contract.

    Delegating shell over the Rust ``AavePriceOracle`` reader (the
    ``degenbot-price`` core crate, ADR-005). ``getAssetPrice(address)``
    ``eth_call`` + ``uint256`` decode run in Rust. A per-asset read failure
    leaves the asset OUT of the map, and the analysis seam then refuses that
    position: a skipped price is never a unit price.
    """

    def __init__(self, provider: AlloyProvider, oracle_address: ChecksummedAddress) -> None:
        """Initialize the instance."""
        self._provider = provider
        self._oracle_address = oracle_address

    def fetch(self, asset_addresses: set[ChecksummedAddress]) -> dict[ChecksummedAddress, int]:
        """Fetch prices for all assets from the Aave oracle.

        Returns:
            The computed value.

        """
        py_oracle = AavePriceOracle(
            self._oracle_address,
            self._provider.to_alloy_provider(),
        )
        # The Rust reader returns EIP-55 checksummed string keys; preserve the
        # input keys exactly (matching the prior Python shape).
        fetched = py_oracle.fetch(list(asset_addresses))
        return {addr: fetched[addr] for addr in asset_addresses if addr in fetched}


class PositionAnalysisResult:
    """Result of analyzing positions for liquidation risk.

    Bucket-sorter only (no math) — the per-user ``UserPositionSummary``
    objects (Rust-built via the analysis seam) are categorized by health factor
    into safe / at-risk / liquidatable lists.
    """

    def __init__(self) -> None:
        """Initialize empty buckets."""
        self.safe_users: list[UserPositionSummary] = []
        self.at_risk_users: list[UserPositionSummary] = []
        self.liquidatable_users: list[UserPositionSummary] = []

    @property
    def total_users(self) -> int:
        """Total users."""
        return len(self.safe_users) + len(self.at_risk_users) + len(self.liquidatable_users)

    @property
    def at_risk_count(self) -> int:
        """At risk count."""
        return len(self.at_risk_users)

    @property
    def liquidatable_count(self) -> int:
        """Liquidatable count."""
        return len(self.liquidatable_users)

    def categorize(
        self, summary: UserPositionSummary, health_factor_threshold: float = 1.1
    ) -> None:
        """Categorize a user summary by health factor.

        Args:
            summary: A ``UserPositionSummary`` (Rust-built).
            health_factor_threshold: The at-risk threshold (default 1.1).

        """
        hf = summary.health_factor
        if hf is not None and hf < 1.0:
            self.liquidatable_users.append(summary)
        elif hf is not None and hf < health_factor_threshold:
            self.at_risk_users.append(summary)
        else:
            self.safe_users.append(summary)

    def sort_by_risk(self) -> None:
        """Sort at-risk + liquidatable users by health factor (lowest first).

        Mirrors the Rust ``PositionAnalysisResult::sort_by_risk`` key: a
        ``None`` OR falsy (``0.0``) health factor sorts as ``+inf`` (the Python
        ``or`` treats ``0.0`` as falsy).
        """
        self.at_risk_users.sort(key=lambda x: x.health_factor or float("inf"))
        self.liquidatable_users.sort(key=lambda x: x.health_factor or float("inf"))


def analyze_positions_for_market(
    database_path: pathlib.Path,
    market_id: int,
    health_factor_threshold: float = 1.1,
    limit: int | None = None,
    provider: AlloyProvider | None = None,
) -> PositionAnalysisResult:
    """Analyze all users-with-debt in a market for liquidation risk.

    Thin driver shell: reads one market aggregate for the users, oracle, and
    assets, one account aggregate per user, drives the per-user
    ``analyze_aave_user_position`` Rust seam, and buckets the results. The
    pure math (HF / LTV / scaled-balance) lives in Rust
    (``degenbot-aave::analysis``).

    Args:
        database_path: File-backed SQLite database opened by the Rust reader.
        market_id: The Aave V3 market id.
        health_factor_threshold: The at-risk threshold (default 1.1).
        limit: Optional cap on the number of users analyzed.
        provider: Optional RPC provider for price fetching. Without one — or
            when the market carries no oracle — the analysis seam refuses every
            position that carries value: an unpriced asset is absence, never a
            unit price.

    Returns:
        The bucketed analysis result.

    Raises:
        ValueError: When a user the market snapshot listed is missing from its
            account read, and when any position carrying value holds an asset
            with no oracle price (the seam refuses rather than pricing it at 1).

    """
    rpc_url = resolve_http_rpc_uri(resolve_chain_id())
    position_query = DatabasePositionQuery(database_path, rpc_url)
    market = position_query.get_market_snapshot(market_id, limit)

    price_map: dict[ChecksummedAddress, int] = {}
    if provider is not None:
        oracle_address = market["oracle_address"]
        if oracle_address is None:
            logger.warning(
                "Price oracle not found for market: the analysis seam refuses unpriced positions"
            )
        else:
            price_map = OraclePriceFetcher(provider, oracle_address).fetch(
                set(market["asset_addresses"])
            )

    users = market["users_with_debt"]
    logger.info(f"Analyzing {len(users)} users with debt positions")

    result = PositionAnalysisResult()

    # The price_map is keyed by checksummed ChecksummedAddress (the fetcher's
    # output); the record dicts carry checksummed addresses too (the
    # _checksum_* helpers). Both match — pass the price_map straight through.
    seam_prices: dict[str, int] | None = (
        {str(k): v for k, v in price_map.items()} if price_map else None
    )

    for user in users:
        account = position_query.get_account(market_id, user["id"])
        if account is None:
            msg = f"user {user['id']} left market {market_id} between its snapshots"
            raise ValueError(msg)
        summary = analyze_aave_user_position(
            account["user"],
            account["collateral"],
            account["debt"],
            account["collateral_config"],
            seam_prices,
        )
        result.categorize(summary, health_factor_threshold)

    result.sort_by_risk()

    logger.info(
        f"Analysis complete: {len(result.safe_users)} safe, "
        f"{len(result.at_risk_users)} at risk, "
        f"{len(result.liquidatable_users)} liquidatable",
    )

    return result


def _checksum_user(row: dict[str, Any]) -> dict[str, Any]:
    """Normalize the user address to a ChecksummedAddress.

    Returns:
        The row with its ``address`` field EIP-55 checksummed.

    """
    row = dict(row)
    row["address"] = get_checksum_address(row["address"])
    return row


def _checksum_collateral(row: dict[str, Any]) -> dict[str, Any]:
    """Normalize the underlying address to a ChecksummedAddress.

    Returns:
        The row with its ``underlying_address`` field EIP-55 checksummed.

    """
    row = dict(row)
    row["underlying_address"] = get_checksum_address(row["underlying_address"])
    return row


def _checksum_debt(row: dict[str, Any]) -> dict[str, Any]:
    """Normalize the underlying address to a ChecksummedAddress.

    Returns:
        The row with its ``underlying_address`` field EIP-55 checksummed.

    """
    row = dict(row)
    row["underlying_address"] = get_checksum_address(row["underlying_address"])
    return row
