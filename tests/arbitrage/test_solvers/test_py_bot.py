"""Tests for Bot — Rust-owned state with thin Python handles."""

from __future__ import annotations

import pytest

from degenbot.provider.call_helpers import encode_function_calldata
from tests.helpers.seam import Bot
from tests.helpers.synthetic_logs import v2_sync, v3_burn


class TestPyBotV2Pool:
    """Test V2 pool registration, update, and calculation through Bot."""

    POOL_ADDR = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    TOKEN0_ADDR = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    TOKEN1_ADDR = "0xcccccccccccccccccccccccccccccccccccccccc"
    FACTORY_ADDR = "0xdddddddddddddddddddddddddddddddddddddddd"

    def test_register_v2_pool(self):
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        assert pool_id == 1
        assert core.pool_count() == 1

    def test_calculate_tokens_out(self):
        """Verify V2 constant product calculation matches Python reference."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )

        # Python reference: V2 exact-in(100, 1000, 2000, 3/1000) = 181
        result = core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=100)
        assert result == 181

    def test_calculate_tokens_out_reverse(self):
        """Verify reverse direction calculation."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=2000,
            reserve1=1000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )

        # Swap token1→token0 (reverse): reserves_in=1000, reserves_out=2000
        # Python: V2 exact-in(100, 1000, 2000, 3/1000) = 181
        result = core.calculate_tokens_out(pool_id, zero_for_one=False, amount_in=100)
        assert result == 181

    def test_update_v2_pool_changes_result(self):
        """Verify that updating reserves changes calculation results."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )

        # Before update
        before = core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=100)
        assert before == 181

        # Update: swap to 2000/1000
        core.update_v2_pool(
            address=self.POOL_ADDR,
            reserve0=2000,
            reserve1=1000,
            block_number=42,
        )

        # After update: Python: V2 exact-in(100, 2000, 1000, 3/1000) = 47
        after = core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=100)
        assert after == 47

    def test_calculate_tokens_in(self):
        """Verify V2 exact-out calculation matches Python reference."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )

        # Python: V2 exact-out(50, 1000, 2000, 3/1000) = 26
        result = core.calculate_tokens_in(pool_id, zero_for_one=True, amount_out=50)
        assert result == 26

        # Reverse: reserves_in=2000, reserves_out=1000, amount_out=10
        # Python: V2 exact-out(10, 2000, 1000, 3/1000) = 21
        result_rev = core.calculate_tokens_in(pool_id, zero_for_one=False, amount_out=10)
        assert result_rev == 21

    def test_calculate_tokens_out_large_values(self):
        """Verify calculation with realistic on-chain amounts (uint256 scale)."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1_500_000_000_000,  # 1.5M USDC (6dp)
            reserve1=800_000_000_000_000_000_000,  # 800 WETH (18dp)
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )

        # Swap 1000 USDC for WETH
        # Python: V2 exact-in(1e9, 1.5e12, 8e20, 3/1000) = 531380142665175213
        result = core.calculate_tokens_out(
            pool_id,
            zero_for_one=True,
            amount_in=1_000_000_000,
        )
        assert result == 531380142665175213

    def test_zero_amount_in_returns_zero(self):
        """Zero input should return zero output."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )

        result = core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=0)
        assert result == 0

    def test_unknown_pool_id_is_a_typed_refusal(self):
        """An unregistered pool ID at a use site aborts loudly (never a fabricated zero)."""
        core = Bot()
        with pytest.raises(ValueError, match="not registered"):
            core.calculate_tokens_out(999, zero_for_one=True, amount_in=100)


class TestPoolHandle:
    """Test the thin Pool handle over Bot."""

    POOL_ADDR = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    TOKEN0_ADDR = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    TOKEN1_ADDR = "0xcccccccccccccccccccccccccccccccccccccccc"
    FACTORY_ADDR = "0xdddddddddddddddddddddddddddddddddddddddd"

    def _make_core_with_pool(self) -> tuple[Bot, int]:
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        return core, pool_id

    def test_get_pool_returns_handle(self):
        """get_pool() returns a Pool handle for a registered pool."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        assert pool.engine_pool_id == pool_id

    def test_get_pool_unknown_returns_none(self):
        """get_pool() returns None for unknown pool ID."""
        core = Bot()
        assert core.get_pool(999) is None

    def test_pool_calculate_tokens_out(self):
        """Pool handle delegates calculation to Bot."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None

        # Python reference: V2 exact-in(100, 1000, 2000, 3/1000) = 181
        result = pool.calculate_tokens_out(zero_for_one=True, amount_in=100)
        assert result == 181

    def test_pool_calculate_tokens_in(self):
        """Pool handle delegates exact-out calculation to Bot."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None

        # Python reference: V2 exact-out(50, 1000, 2000, 3/1000) = 26
        result = pool.calculate_tokens_in(zero_for_one=True, amount_out=50)
        assert result == 26

    def test_pool_sees_updates(self):
        """Pool handle reads current state after update."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)

        # Before update
        result_before = pool.calculate_tokens_out(zero_for_one=True, amount_in=100)
        assert result_before == 181

        # Update reserves
        core.update_v2_pool(
            address=self.POOL_ADDR,
            reserve0=2000,
            reserve1=1000,
            block_number=42,
        )

        # After update: Python: V2 exact-in(100, 2000, 1000, 3/1000) = 47
        result_after = pool.calculate_tokens_out(zero_for_one=True, amount_in=100)
        assert result_after == 47


class TestPoolHandleState:
    """Pool state read getters + per-handle mutations."""

    POOL_ADDR = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    TOKEN0_ADDR = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    TOKEN1_ADDR = "0xcccccccccccccccccccccccccccccccccccccccc"
    FACTORY_ADDR = "0xdddddddddddddddddddddddddddddddddddddddd"

    def _make_core_with_pool(self) -> tuple[Bot, int]:
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        return core, pool_id

    def test_pool_reads_genesis_reserves_and_block(self):
        """The handle reads the registration state (genesis) directly."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        view = pool.reserve_pair()
        assert view.reserve0 == 1000
        assert view.reserve1 == 2000
        assert view.update_block == 0  # update_block defaults to 0 at registration

    def test_pool_snapshot_is_atomic(self):
        """snapshot() reads reserves+block under one read guard (atomicity).

        The companion's simulate_* methods build a state object from this
        single snapshot so a Rust-side pump apply can't interleave between
        separate reserve0/reserve1 reads.
        """
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        core.dispatch_log(
            address=self.POOL_ADDR,
            block_number=10,
            **v2_sync(reserve0=2000, reserve1=1000),
        )

        view = pool.reserve_pair()
        assert (view.reserve0, view.reserve1, view.update_block) == (2000, 1000, 10)

    def test_pool_snapshot_returns_none_for_v3(self):
        """snapshot() returns None for non-V2 pools (no V2 state to read)."""
        core = Bot()
        pool_id, _ = core.register_v3_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            fee=3000,
            tick_spacing=60,
            factory=self.FACTORY_ADDR,
            sqrt_price_x96=79228162514264337593543950336,
            liquidity=1000000,
            tick=0,
        )
        pool = core.get_pool(pool_id)
        assert pool is not None
        with pytest.raises(ValueError, match="reserve-pair"):
            pool.reserve_pair()

    def test_pool_sync_updates_state(self):
        """A dispatched Sync journals + lands the new state on the handle."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        assert pool.journal_len() == 1  # genesis

        core.dispatch_log(
            address=self.POOL_ADDR,
            block_number=10,
            **v2_sync(reserve0=2000, reserve1=1000),
        )
        view = pool.reserve_pair()
        assert view.reserve0 == 2000
        assert view.reserve1 == 1000
        assert view.update_block == 10
        assert pool.journal_len() == 2  # genesis + block-10 transition

    def test_pool_handle_sync_is_equivalent_to_pybot_update(self):
        """A dispatched Sync and Bot.update_v2_pool land the same state."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        core.dispatch_log(
            address=self.POOL_ADDR,
            block_number=10,
            **v2_sync(reserve0=2000, reserve1=1000),
        )

        core2 = Bot()
        pool_id2, _ = core2.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        core2.update_v2_pool(self.POOL_ADDR, 2000, 1000, 10)
        pool2 = core2.get_pool(pool_id2)
        assert pool2 is not None
        assert (
            pool.reserve_pair().reserve0,
            pool.reserve_pair().reserve1,
            pool.reserve_pair().update_block,
        ) == (
            pool2.reserve_pair().reserve0,
            pool2.reserve_pair().reserve1,
            pool2.reserve_pair().update_block,
        )

    def test_reorg_log_restores_the_pre_block_state(self):
        """A removed Sync log rolls the pool back through its journal."""
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        # Genesis@0 (1000,2000); block-10 after (2000,1000); block-20 after (3000,500).
        core.dispatch_log(
            address=self.POOL_ADDR, block_number=10, **v2_sync(reserve0=2000, reserve1=1000)
        )
        reorged = v2_sync(reserve0=3000, reserve1=500)
        core.dispatch_log(address=self.POOL_ADDR, block_number=20, **reorged)

        # The block-20 event is reorged away → the state lands at block 10.
        assert (
            core.dispatch_reorg_log(address=self.POOL_ADDR, block_number=20, **reorged)
            == "restored"
        )
        view = pool.reserve_pair()
        assert (view.reserve0, view.reserve1, view.update_block) == (2000, 1000, 10)

    def test_reorg_log_at_registration_is_a_too_deep_refusal(self):
        """A removed log at the genesis block has no prior state → ValueError.

        Production shuts the pump down on this (a too-deep reorg cannot be
        restored); the FFI surfaces it as a refusal and leaves state untouched.
        """
        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None
        with pytest.raises(ValueError, match="NoStatePriorToBlock"):
            core.dispatch_reorg_log(
                address=self.POOL_ADDR, block_number=0, **v2_sync(reserve0=1000, reserve1=2000)
            )
        view = pool.reserve_pair()
        assert (view.reserve0, view.reserve1) == (1000, 2000)


class TestTokenHandle:
    """Test the thin Token handle over Bot."""

    TOKEN_ADDR = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"  # ruff: ignore[hardcoded-password-string] -- an on-chain address constant, not a credential

    def test_register_and_get_token(self):
        """Can register and retrieve a token handle."""
        core = Bot()
        token = core.register_token(
            address=self.TOKEN_ADDR,
            name="Wrapped Ether",
            symbol="WETH",
            decimals=18,
            chain_id=1,
        )
        # register_token returns the Erc20Token handle; the getters read
        # Rust-owned metadata back through Bot's token map.
        assert token is not None
        assert token.address == self.TOKEN_ADDR  # alloy preserves checksum case
        assert token.symbol == "WETH"
        assert token.decimals == 18
        assert token.name == "Wrapped Ether"

        retrieved = core.get_token(self.TOKEN_ADDR)
        assert retrieved is not None
        assert retrieved.symbol == "WETH"
        assert retrieved.decimals == 18

    def test_get_unknown_token_returns_none(self):
        """get_token() returns None for unregistered address."""
        core = Bot()
        assert core.get_token(self.TOKEN_ADDR) is None


class TestV2SwapEncoding:
    """Test V2 swap calldata encoding through Bot."""

    POOL_ADDR = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    TOKEN0_ADDR = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    TOKEN1_ADDR = "0xcccccccccccccccccccccccccccccccccccccccc"
    FACTORY_ADDR = "0xdddddddddddddddddddddddddddddddddddddddd"
    RECIPIENT = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

    def _make_core_with_pool(self) -> tuple[Bot, int]:
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        return core, pool_id

    def test_encode_swap_zero_for_one(self):
        """Encode a token0→token1 swap (amount1Out nonzero)."""
        core, pool_id = self._make_core_with_pool()
        result = core.encode_swap(
            pool_id, zero_for_one=True, amount_out=181, recipient=self.RECIPIENT
        )
        to_hex, calldata_hex, value = result

        # Selector is 022c0d9f
        assert calldata_hex.startswith("0x022c0d9f")
        # Value is 0 (no ETH sent)
        assert value == 0
        # Token address matches pool address
        assert to_hex == self.POOL_ADDR

    def test_encode_swap_matches_python_reference(self):
        """Full byte-level comparison against pinned eth_abi-derived reference bytes."""

        core, pool_id = self._make_core_with_pool()
        result = core.encode_swap(
            pool_id, zero_for_one=True, amount_out=181, recipient=self.RECIPIENT
        )
        _, calldata_hex, _ = result

        # Oracle-built reference calldata: the ABI encoding of
        # swap(uint256,uint256,address,bytes) with args 0, 181, self.RECIPIENT, b"".
        expected = (
            "0x"
            + encode_function_calldata(
                function_prototype="swap(uint256,uint256,address,bytes)",
                function_arguments=[0, 181, self.RECIPIENT, b""],
            ).hex()
        )
        assert calldata_hex == expected

    def test_encode_swap_one_for_zero(self):
        """Encode a token1→token0 swap (amount0Out nonzero)."""

        core, pool_id = self._make_core_with_pool()
        result = core.encode_swap(
            pool_id, zero_for_one=False, amount_out=181, recipient=self.RECIPIENT
        )
        _, calldata_hex, _ = result

        # Oracle-built reference calldata: the ABI encoding of
        # swap(uint256,uint256,address,bytes) with args 0, 181, self.RECIPIENT, b"".
        expected = (
            "0x"
            + encode_function_calldata(
                function_prototype="swap(uint256,uint256,address,bytes)",
                function_arguments=[181, 0, self.RECIPIENT, b""],
            ).hex()
        )
        assert calldata_hex == expected

    def test_encode_swap_unknown_pool_returns_none(self):
        """encode_swap returns None for unknown pool ID."""
        core = Bot()
        result = core.encode_swap(999, zero_for_one=True, amount_out=100, recipient=self.RECIPIENT)
        assert result is None

    def test_pool_handle_encode_swap(self):
        """Pool handle can also encode swaps."""

        core, pool_id = self._make_core_with_pool()
        pool = core.get_pool(pool_id)
        assert pool is not None

        result = pool.encode_swap(zero_for_one=True, amount_out=181, recipient=self.RECIPIENT)
        _, calldata_hex, _ = result

        # Oracle-built reference calldata: the ABI encoding of
        # swap(uint256,uint256,address,bytes) with args 0, 181, self.RECIPIENT, b"".
        expected = (
            "0x"
            + encode_function_calldata(
                function_prototype="swap(uint256,uint256,address,bytes)",
                function_arguments=[0, 181, self.RECIPIENT, b""],
            ).hex()
        )
        assert calldata_hex == expected


class TestV2ReorgJournal:
    """Test V2 pool state history through Bot."""

    POOL_ADDR = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    TOKEN0_ADDR = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    TOKEN1_ADDR = "0xcccccccccccccccccccccccccccccccccccccccc"
    FACTORY_ADDR = "0xdddddddddddddddddddddddddddddddddddddddd"

    def _make_core_with_pool(self) -> tuple[Bot, int]:
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        return core, pool_id

    def test_initial_journal_has_genesis_delta(self):
        """Registration seeds a genesis delta at the update block (len 1)."""
        core, pool_id = self._make_core_with_pool()
        # update_block defaults to 0 — the genesis delta lands there.
        assert core.v2_journal_len(pool_id) == 1

    def test_update_appends_to_journal(self):
        """Each update pushes a new transition delta after the genesis."""
        core, pool_id = self._make_core_with_pool()
        assert core.v2_journal_len(pool_id) == 1  # genesis

        core.update_v2_pool(self.POOL_ADDR, 2000, 1000, 10)
        assert core.v2_journal_len(pool_id) == 2  # genesis + block-10

        core.update_v2_pool(self.POOL_ADDR, 3000, 500, 20)
        assert core.v2_journal_len(pool_id) == 3

    def test_same_block_replaces_current(self):
        """Updating at the same block replaces the newest delta wholesale."""
        core, pool_id = self._make_core_with_pool()
        core.update_v2_pool(self.POOL_ADDR, 2000, 1000, 10)
        assert core.v2_journal_len(pool_id) == 2  # genesis + block-10

        # Same-block update replaces the block-10 delta (genesis survives).
        core.update_v2_pool(self.POOL_ADDR, 2500, 750, 10)
        assert core.v2_journal_len(pool_id) == 2  # still 2 (genesis + block-10)

    def test_v2_journal_len_is_absent_for_an_unregistered_pool(self):
        """An id the V2 verb does not serve reports ABSENT, never 0.

        A journal of unknown length is not an empty journal: returning 0 for
        both made an unregistered pool indistinguishable from one with nothing
        journaled.
        """
        core = Bot()
        assert core.v2_journal_len(999) is None


class TestV3PoolState:
    """Test V3 pool registration, update, and reorg journal through Bot."""

    POOL_ADDR = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    TOKEN0_ADDR = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    TOKEN1_ADDR = "0xcccccccccccccccccccccccccccccccccccccccc"
    FACTORY_ADDR = "0xdddddddddddddddddddddddddddddddddddddddd"

    # sqrt(1.0) * 2^96 ≈ 79228162514264337593543950336
    SQRT_PRICE_X96 = 79228162514264337593543950336

    def _make_core_with_v3_pool(self) -> tuple[Bot, int]:
        core = Bot()
        pool_id, _ = core.register_v3_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            fee=3000,
            tick_spacing=60,
            factory=self.FACTORY_ADDR,
            sqrt_price_x96=self.SQRT_PRICE_X96,
            liquidity=1000000,
            tick=0,
        )
        return core, pool_id

    def test_register_v3_pool(self):
        """Can register a V3 pool and it gets a pool ID."""
        core, pool_id = self._make_core_with_v3_pool()
        assert pool_id >= 1
        assert core.pool_count() == 1

    def test_register_v3_and_v2_coexist(self):
        """V2 and V3 pools can coexist in the same Bot."""
        core = Bot()
        v2_id, _ = core.register_v2_pool(
            address="0x1111111111111111111111111111111111111111",
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        v3_id, _ = core.register_v3_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            fee=3000,
            tick_spacing=60,
            factory=self.FACTORY_ADDR,
            sqrt_price_x96=self.SQRT_PRICE_X96,
            liquidity=1000000,
            tick=0,
        )
        assert v2_id != v3_id
        assert core.pool_count() == 2

    def test_update_v3_pool_changes_journal(self):
        """Each V3 update pushes a delta to the journal."""
        core, pool_id = self._make_core_with_v3_pool()
        assert core.v3_journal_len(pool_id) == 0

        core.update_v3_pool(
            address=self.POOL_ADDR,
            sqrt_price_x96=self.SQRT_PRICE_X96 + 1000,
            liquidity=2000000,
            tick=10,
            block_number=42,
        )
        assert core.v3_journal_len(pool_id) == 1

    def test_register_v3_pool_seeds_tick_data_atomically(self):
        """register_v3_pool seeds tick_data inline — no separate update_tick_data.

        Reproduces the rolling-start race (ADR-006): under the bypass path the
        builder called ``py_bot.register_v3_pool`` (empty tick_data) THEN
        ``update_tick_data`` to seed the snapshot. Because ``resume()`` runs
        before ``build_paths``, a pump Mint/Burn arriving between register and
        seed was applied to the (empty) tick_data then CLOBBERED by the seed
        overwrite — a lost update the on-chain verify reproduces. Folding the
        seed into ``register_v3_pool`` (one BotState lock) closes the window:
        the pool is never visible to the pump in an unseeded state, so pump
        events always land on top of the seed, never to be overwritten.
        """
        core = Bot()
        seed_tick = -60
        seed_rows: dict[int, tuple[int, int, int]] = {
            seed_tick: (1_000_000, 1_000_000, 100),
            60: (1_000_000, -1_000_000, 100),
        }
        pool_id, _ = core.register_v3_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            fee=3000,
            tick_spacing=60,
            factory=self.FACTORY_ADDR,
            sqrt_price_x96=self.SQRT_PRICE_X96,
            liquidity=1_000_000,
            tick=0,
            tick_data=seed_rows,
            update_block=100,
        )
        pool = core.get_pool(pool_id)
        assert pool is not None

        # The seed landed inline — NO update_tick_data call was made. If the
        # seed were lost (empty tick_data), this snapshot is empty.
        assert pool.concentrated_liquidity().tick_data == seed_rows

        # update_block advanced to the seed block (not the hardcoded 0).
        view = pool.concentrated_liquidity()
        assert view.update_block == 100

    def test_register_v3_pool_inline_seed_survives_concurrent_update(self):
        """A pump liquidity update after the inline seed is NOT clobbered.

        This is the core race-closure assertion: with the seed folded into
        registration, a liquidity update applied AFTER register (simulating a
        pump burn landing during build_paths) survives — there is no later
        ``update_tick_data`` overwrite to discard it.
        """
        core = Bot()
        seed_rows: dict[int, tuple[int, int, int]] = {
            0: (1_000_000, 1_000_000, 100),
            60: (1_000_000, -1_000_000, 100),
        }
        pool_id, _ = core.register_v3_pool(
            address=self.POOL_ADDR,
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            fee=3000,
            tick_spacing=60,
            factory=self.FACTORY_ADDR,
            sqrt_price_x96=self.SQRT_PRICE_X96,
            liquidity=1_000_000,
            tick=0,
            tick_data=seed_rows,
            update_block=100,
        )
        pool = core.get_pool(pool_id)
        assert pool is not None

        # Pump-phase burn at a later block: applies on top of the seed.
        core.dispatch_log(
            address=self.POOL_ADDR,
            block_number=150,
            **v3_burn(tick_lower=0, tick_upper=60, amount=500_000),
        )
        snapshot = pool.concentrated_liquidity().tick_data
        # The burn SURVIVED — tick 0's gross halved from the seed's 1_000_000
        # to 500_000 at the burn's block (150). If the seed had been applied
        # AFTER the burn (the clobber shape), gross would still be 1_000_000
        # and the block would be the seed's 100.
        assert snapshot[0][0] == 500_000
        assert snapshot[0][2] == 150

    def test_update_v3_same_block_replaces_delta(self):
        """Same-block V3 update replaces the current delta."""
        core, pool_id = self._make_core_with_v3_pool()
        core.update_v3_pool(self.POOL_ADDR, self.SQRT_PRICE_X96 + 1000, 2000000, 10, 42)
        assert core.v3_journal_len(pool_id) == 1

        # Same-block update replaces
        core.update_v3_pool(self.POOL_ADDR, self.SQRT_PRICE_X96 + 2000, 3000000, 20, 42)
        assert core.v3_journal_len(pool_id) == 1  # Still 1, not 2

    def test_v3_journal_len_is_absent_for_an_unregistered_pool(self):
        """An id the V3 verb does not serve reports ABSENT, never 0."""
        core = Bot()
        assert core.v3_journal_len(999) is None

    def test_journal_len_distinguishes_absent_from_an_empty_journal(self):
        """A registered pool's empty journal is 0; an absent one is None.

        The contract is absent-vs-empty, not one total count: a newly
        registered V3 pool journals nothing (0), while the same read for an id
        this session never registered is None.
        """
        core, pool_id = self._make_core_with_v3_pool()
        assert core.v3_journal_len(pool_id) == 0
        assert core.v3_journal_len(999) is None

        pool = core.get_pool(pool_id)
        assert pool is not None
        assert pool.journal_len() == 0

    def test_v2_journal_len_is_absent_for_a_v3_pool(self):
        """The V2 verb does not serve a V3 id: absent, not an empty journal."""
        core, pool_id = self._make_core_with_v3_pool()
        assert core.v2_journal_len(pool_id) is None

    def test_v3_journal_len_is_absent_for_a_v2_pool(self):
        """The V3 verb does not serve a V2 id: absent, not an empty journal."""
        core = Bot()
        pool_id, _ = core.register_v2_pool(
            address="0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            token0=self.TOKEN0_ADDR,
            token1=self.TOKEN1_ADDR,
            reserve0=1000,
            reserve1=2000,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory=self.FACTORY_ADDR,
        )
        assert core.v3_journal_len(pool_id) is None


class TestDexIdentityPresets:
    """DEX identity presets exposed via the Rust extension.

    The Python seam (`dex_identity(variant)` → `DexIdentity`) exposes the
    Rust-core `DexIdentity` preset registry so a Python builder can
    resolve a DEX's canonical-chain deployment data (factory, deployer, init
    hash, default fees, reserve ABI shape) without a Python-side preset table.
    The field values MUST match the Python ClassVars they supersede — these
    tests cross-check the seam's output against the verified source values
    (the same values the Rust unit tests assert, re-verified through the FFI).
    """

    def test_uniswap_v2_preset(self) -> None:
        """UniswapV2 (Ethereum mainnet) — UNISWAP_V2_MAINNET_POOL_INIT_HASH + 3/1000 fee."""
        from tests.helpers.seam import dex_identity

        ident = dex_identity("uniswap-v2")
        assert ident is not None
        assert ident.variant == "uniswap-v2"
        assert ident.factory == "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"
        assert ident.deployer == ident.factory  # Uniswap V2 uses factory as deployer
        assert (
            ident.init_hash == "0x96e8ac4277198ff8b6f785478aa9a39f403cb768dd02cbee326c3e7da348845f"
        )
        # Fraction(3, 1000) fee → RETAINED fraction (997, 1000).
        assert ident.fee_token0 == (997, 1000)
        assert ident.fee_token1 == (997, 1000)
        assert ident.reserves_abi == ["uint112", "uint112"]

    def test_pancakeswap_v2_preset_uses_pancakeswap_reserves_struct_and_fee(self) -> None:
        """PancakeSwap — FEE=Fraction(25,10000) → gamma (9975, 10000) + 3-tuple reserves."""
        from tests.helpers.seam import dex_identity

        ident = dex_identity("pancakeswap-v2")
        assert ident is not None
        assert ident.factory == "0x1097053Fd2ea711dad45caCcc45EfF7548fCB362"
        assert (
            ident.init_hash == "0x57224589c67f3f30a6b0d7a1b54cf3153ab84563bc609ef41dfb34f8b2974d2d"
        )
        # Fraction(25, 10000) fee → RETAINED fraction (10000-25, 10000) = (9975, 10000).
        assert ident.fee_token0 == (9975, 10000)
        assert ident.fee_token1 == (9975, 10000)
        # Pancake's RESERVES_STRUCT_TYPES override = 3-tuple (uint32 blockTimestampLast).
        assert ident.reserves_abi == ["uint112", "uint112", "uint32"]

    def test_camelot_v2_volatile_preset_matches_init_hash_classvar(self) -> None:
        """Camelot (Arbitrum) — CAMELOT_ARBITRUM_POOL_INIT_HASH + 0.3% default volatile fee."""
        from tests.helpers.seam import dex_identity

        ident = dex_identity("camelot-v2-volatile")
        assert ident is not None
        assert ident.factory == "0x6EcCab422D763aC031210895C81787E87B43A652"
        assert (
            ident.init_hash == "0xa856464ae65f7619087bc369daaf7e387dae1e5af69cfa7935850ebf754b04c1"
        )
        # token0FeePercent=300 over FEE_DENOMINATOR=100000 → 0.3% → gamma (99700, 100000).
        assert ident.fee_token0 == (99700, 100000)
        assert ident.fee_token1 == (99700, 100000)

    def test_aerodrome_v2_volatile_fee_denominator_is_10000(self) -> None:
        """Aerodrome — FEE_DENOMINATOR=10000 (acceptance criterion from the slice spec)."""
        from tests.helpers.seam import dex_identity

        ident = dex_identity("aerodrome-v2-volatile")
        assert ident is not None
        assert ident.factory == "0x420DD381b31aEf6683db6B902084cB0FFECe40Da"
        # aerodrome/pools.py FEE_DENOMINATOR=10000 (the denominator component).
        assert ident.fee_token0[1] == 10000
        assert ident.fee_token1[1] == 10000
        assert ident.variant == "aerodrome-v2-volatile"

    def test_aerodrome_v2_rows_have_no_init_hash_budget(self) -> None:
        """Both Aerodrome rows answer a typed absence for ``init_hash``."""
        from tests.helpers.seam import dex_identity

        for variant in ("aerodrome-v2-volatile", "aerodrome-v2-stable"):
            ident = dex_identity(variant)
            assert ident is not None, f"preset missing for {variant}"
            # Aerodrome pools are EIP-1167 clones addressed through the
            # factory's `implementation_address`, so the row has no CREATE2
            # init-hash budget: the seam answers `None`, never a zero digest a
            # CREATE2 derivation would consume.
            assert ident.init_hash is None, f"{variant} must carry no init-hash budget"

    def test_lookup_is_case_insensitive(self) -> None:
        from tests.helpers.seam import dex_identity

        lower = dex_identity("uniswap-v2")
        upper = dex_identity("UNISWAP-V2")
        mixed = dex_identity("Uniswap-V2")
        assert lower is not None
        assert upper is not None
        assert mixed is not None
        assert lower.factory == upper.factory == mixed.factory

    def test_unknown_variant_returns_none(self) -> None:
        """An unrecognized variant returns None — not a PanicException."""
        from tests.helpers.seam import dex_identity

        assert dex_identity("curve") is None
        assert dex_identity("") is None
        assert dex_identity("uniswap") is None  # missing -v2 suffix

    def test_all_eight_variants_resolvable(self) -> None:
        """Every preset variant in the slice spec resolves through the seam."""
        from tests.helpers.seam import dex_identity

        for variant in [
            "uniswap-v2",
            "sushiswap-v2",
            "pancakeswap-v2",
            "swapbased-v2",
            "camelot-v2-volatile",
            "camelot-v2-stable",
            "aerodrome-v2-volatile",
            "aerodrome-v2-stable",
        ]:
            ident = dex_identity(variant)
            assert ident is not None, f"preset missing for {variant}"
            assert ident.variant == variant
            # Every preset's deployer currently equals its factory (verified:
            # all V2 v2_deployments entries use deployer=None → "use factory").
            assert ident.deployer == ident.factory, f"deployer mismatch for {variant}"
            # A row with a CREATE2 init-hash budget answers a 0x-prefixed
            # 64-hex digest; the Aerodrome rows answer the typed absence.
            if variant.startswith("aerodrome-"):
                assert ident.init_hash is None, f"{variant} must carry no init hash"
            else:
                assert ident.init_hash is not None, f"{variant} must carry an init hash"
                assert ident.init_hash.startswith("0x")
                assert len(ident.init_hash) == 66

    def test_view_is_frozen(self) -> None:
        """The DexIdentity view is read-only (frozen pyclass)."""
        from tests.helpers.seam import DexIdentity, dex_identity

        ident = dex_identity("uniswap-v2")
        assert ident is not None
        assert isinstance(ident, DexIdentity)
        with pytest.raises(AttributeError):
            ident.factory = "0x0"  # type: ignore[misc]

    def test_repr(self) -> None:
        from tests.helpers.seam import dex_identity

        ident = dex_identity("uniswap-v2")
        assert ident is not None
        assert (
            repr(ident)
            == 'DexIdentity(variant="uniswap-v2", factory=0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f)'  # ruff: ignore[line-too-long] -- the expected-output row is one line by construction
        )

    def test_pyconstructor_builds_custom_identity(self) -> None:
        """The DexIdentity #[new] constructor builds a custom identity view."""
        from tests.helpers.seam import DexIdentity

        ident = DexIdentity(
            factory="0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f",
            init_hash="0x96e8ac4277198ff8b6f785478aa9a39f403cb768dd02cbee326c3e7da348845f",
            fee_token0=(997, 1000),
            fee_token1=(997, 1000),
            variant="uniswap-v2",
        )
        assert ident.factory == "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"
        assert ident.deployer == ident.factory  # default: deployer = factory
        assert ident.variant == "uniswap-v2"
        assert ident.fee_token0 == (997, 1000)
        # No reserves_abi kwarg → Standard shape (2-tuple).
        assert ident.reserves_abi == ["uint112", "uint112"]

    def test_pyconstructor_accepts_a_typed_absence_for_init_hash(self) -> None:
        """``init_hash=None`` builds a view for a variant with no hash budget."""
        from tests.helpers.seam import DexIdentity

        ident = DexIdentity(
            factory="0x420DD381b31aEf6683db6B902084cB0FFECe40Da",
            init_hash=None,
            fee_token0=(0, 10000),
            fee_token1=(0, 10000),
            variant="aerodrome-v2-volatile",
        )
        assert ident.init_hash is None
        assert ident.variant == "aerodrome-v2-volatile"

    def test_pyconstructor_refuses_a_zero_init_hash(self) -> None:
        """A zero digest is the sentinel the typed absence replaced — refused."""
        from tests.helpers.seam import DexIdentity

        with pytest.raises(ValueError, match="init_hash=None"):
            DexIdentity(
                factory="0x" + "aa" * 20,
                init_hash="0x" + "00" * 32,
                fee_token0=(997, 1000),
                fee_token1=(997, 1000),
                variant="uniswap-v2",
            )

    def test_pyconstructor_pancakeswap_reserves_abi_and_unknown_variant(self) -> None:
        """PancakeStyle 3-tuple + unknown-variant ValueError paths."""
        from tests.helpers.seam import DexIdentity

        ident = DexIdentity(
            factory="0x1097053Fd2ea711dad45caCcc45EfF7548fCB362",
            init_hash="0x" + "ab" * 32,
            fee_token0=(9975, 10000),
            fee_token1=(9975, 10000),
            variant="pancakeswap-v2",
            reserves_abi=["uint112", "uint112", "uint32"],
        )
        assert ident.reserves_abi == ["uint112", "uint112", "uint32"]
        assert ident.variant == "pancakeswap-v2"

        # Unknown variant → ValueError (no PanicException).
        # The refusal wording is the Rust door's own; this case pins the type.
        with pytest.raises(ValueError):  # ruff: ignore[pytest-raises-too-broad]
            DexIdentity(
                factory="0x" + "aa" * 20,
                init_hash="0x" + "ab" * 32,
                fee_token0=(1, 2),
                fee_token1=(1, 2),
                variant="nonexistent-dex",
            )


class TestPyBotCalcRefusals:
    """Every non-computed read refuses through the Bot facade — never a zero quote.

    The PyBot facade (``Bot.calculate_tokens_out``/``calculate_tokens_in``)
    shares the pool-handle cluster's typed refusals, so a failing pool cannot
    masquerade as a valid zero quote at this surface either. Only a
    successfully computed zero returns ``0``.
    """

    TOKEN0 = "0x" + "a" * 40
    TOKEN1 = "0x" + "b" * 40

    def _v2(self, core: Bot, *, reserve0: int = 1000, reserve1: int = 2000) -> int:
        return core.register_v2_pool(
            address="0x" + "1" * 40,
            token0=self.TOKEN0,
            token1=self.TOKEN1,
            reserve0=reserve0,
            reserve1=reserve1,
            gamma_numer0=997,
            fee_denom0=1000,
            gamma_numer1=997,
            fee_denom1=1000,
            factory="0x" + "2" * 40,
        )[0]

    def _sparse_v3(self, core: Bot, *, tick_data_fetcher=None) -> int:
        return core.register_v3_pool(
            address="0x" + "c" * 40,
            token0=self.TOKEN0,
            token1=self.TOKEN1,
            fee=3000,
            tick_spacing=60,
            factory="0x" + "d" * 40,
            sqrt_price_x96=1 << 96,
            liquidity=1_000_010_000_000,
            tick=0,
            tick_data_fetcher=tick_data_fetcher,
        )[0]

    def test_unknown_pool_refuses_in_both_directions(self):
        core = Bot()
        for refused in (
            lambda: core.calculate_tokens_out(999, zero_for_one=True, amount_in=100),
            lambda: core.calculate_tokens_in(999, zero_for_one=True, amount_out=100),
        ):
            with pytest.raises(ValueError, match=r"is not registered"):
                refused()

    def test_overdraw_refuses_not_zero(self):
        core = Bot()
        pool_id = self._v2(core)
        # amount_out == reserve1 (the output reserve for zero_for_one=True).
        with pytest.raises(ValueError, match=r"not computable"):
            core.calculate_tokens_in(pool_id, zero_for_one=True, amount_out=2000)

    def test_math_overflow_refuses_not_zero(self):
        core = Bot()
        pool_id = self._v2(core)
        with pytest.raises(ValueError, match=r"overflowed uint256"):
            core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=2**250)

    def test_computed_zero_succeeds(self):
        core = Bot()
        pool_id = self._v2(core)
        assert int(core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=0)) == 0
        assert int(core.calculate_tokens_in(pool_id, zero_for_one=True, amount_out=0)) == 0

    def test_fetch_exhausted_refuses(self):
        core = Bot()
        pool_id = self._sparse_v3(core)
        with pytest.raises(ValueError, match=r"recovery exhausted"):
            core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=1000)

    def test_fetch_failed_refuses(self):
        def failing_fetcher(word: int, block: int) -> dict[int, tuple[int, int, int]]:
            raise RuntimeError

        core = Bot()
        pool_id = self._sparse_v3(core, tick_data_fetcher=failing_fetcher)
        with pytest.raises(ValueError, match=r"fetch failed"):
            core.calculate_tokens_out(pool_id, zero_for_one=True, amount_in=1000)
