"""Chainlink price feed oracle contract interface."""

from __future__ import annotations

from typing import TYPE_CHECKING, cast

from degenbot.chainlink import ChainlinkPriceFeed
from degenbot.checksum_cache import get_checksum_address

if TYPE_CHECKING:
    from degenbot.bot import Bot
    from degenbot.provider import AlloyProvider
    from degenbot.types.aliases import ChainId


class ChainlinkPriceContract:
    """Represents an on-chain Chainlink price oracle.

    Constructed with the oracle address and chain_id. The ``price`` property fetches
    the current price and decimals on access.

    The ``price`` property returns the decimal-corrected nominal token price in USD
    (e.g. 1 DAI = 1.0 USD).

    This is a delegating shell over the Rust ``ChainlinkPriceFeed`` reader
    (the ``degenbot-price`` core crate, ADR-005). The inline ``provider.call_raw``
    / ``abi_decode`` bodies are retired — ``eth_call`` + canonical ABI decode now
    run in Rust. The float ``price`` is computed here (display layer) from the raw
    ``int256`` answer + ``decimals``, preserving the prior ``float(answer / 10**decimals)``
    behavior exactly, fractional part included.

    Feed-data and freshness validation belong to the Rust reader: its
    ``latest_round_data`` refuses a stale, future-dated, or carried-over round
    (a ``ValueError`` naming the feed and the violated invariant), and its
    no-RPC ``validate`` runs over the answer/decimals pair already decoded
    here so a negative answer or an unscalable ``decimals`` raises before
    dividing instead of yielding a price.
    """

    def __init__(
        self,
        address: str,
        *,
        chain_id: ChainId | None = None,
        decimals: int | None = None,
        bot: Bot | None = None,
    ) -> None:
        """Initialize the instance."""
        self.address = get_checksum_address(address)
        self._chain_id = chain_id
        self._decimals = decimals
        self._bot = bot
        self._py_feed: ChainlinkPriceFeed | None = None

    def _get_py_feed(self) -> ChainlinkPriceFeed:
        """Lazily build the Rust reader over the bot's AlloyProvider.

        Returns:
            The cached ``ChainlinkPriceFeed`` reader.

        Raises:
            ValueError: If no ``bot`` was set (the provider is required).

        """
        if self._py_feed is None:
            if self._bot is None:
                msg = "ChainlinkPriceContract requires a `bot` to fetch price"
                raise ValueError(msg)
            provider: AlloyProvider = self._bot.provider
            alloy_provider = provider.to_alloy_provider()
            self._py_feed = ChainlinkPriceFeed(
                self.address,
                alloy_provider,
                chain_id=self._chain_id,
            )
        return self._py_feed

    @property
    def chain_id(self) -> ChainId | None:
        """Chain id."""
        return self._chain_id

    @property
    def decimals(self) -> int:
        """Decimals.

        Raises:
            ValueError: If no ``bot`` was set, so the provider cannot fetch the
                feed's decimals.

        """
        if self._decimals is None:
            if self._bot is None:
                msg = "ChainlinkPriceContract requires a `bot` to fetch decimals"
                raise ValueError(msg)
            self._decimals = self._get_py_feed().decimals()
        return self._decimals

    @property
    def price(self) -> float:
        """Price.

        Raises:
            ValueError: If no ``bot`` was set, if the reader refuses the
                round as stale, future-dated, or carried over, or if the feed
                reports malformed data (a negative answer, or a ``decimals``
                the reader cannot scale).

        """
        if self._bot is None:
            msg = "ChainlinkPriceContract requires a `bot` to fetch price"
            raise ValueError(msg)
        # Delegate latestRoundData + decimals to the Rust reader (eth_call +
        # canonical ABI decode + round currentness checks in Rust). The float
        # division stays Python (display layer), preserving the prior
        # float-exact behavior including the fractional part (the Rust
        # `price()` truncates to whole units).
        _round_id, answer, _started_at, _updated_at, _answered_in_round = (
            self._get_py_feed().latest_round_data()
        )
        decimals = self.decimals
        # The Rust reader owns the malformed-data policy: the same check its
        # integer `price()` applies, run over the tuple decoded above, so this
        # float path costs no second `eth_call`.
        self._get_py_feed().validate(answer, decimals)
        return cast("float", float(answer) / (10**decimals))
