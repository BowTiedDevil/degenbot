"""Tier-3 companion gate - python Balancer companions vs the rust engine.

The rust engine (degenbot-pools simulate_balancer_weighted/stable_swap) is
pinned byte-for-byte to canonical Solidity (balancer-v2-monorepo cores
vendored @ f8b6f44) by rust/crates/foundation/degenbot-pools/tests/
tier3_balancer_swap_vs_reference_bytecode.rs. This gate pins the PYTHON companion methods
to that same engine across a decimals/weights/fee/pow-version/amount grid,
which transitively pins them to canonical Solidity.

(Executing the solidity harness directly from python was attempted: anvil
1.7.1 raises EVM error StackOverflow on the committed solc-0.7 runtime
bytecode even on legacy hardfork specs, while the in-process EVM the rust
test drives runs it fine.)

Acceptance gate for the thin-shell migration: every commit
that touches the Balancer companions keeps this green.
"""

from __future__ import annotations

from fractions import Fraction
from typing import TYPE_CHECKING, Any

import pytest

from degenbot.balancer.types import BalancerV2StablePoolExternalUpdate
from degenbot.exceptions import DegenbotValueError, SwapMathOverflowError
from degenbot.exceptions.pool import ExternalUpdateError, StaleRateResult
from tests.helpers.balancer_pool_factory import (
    make_balancer_stable_pool,
    make_balancer_weighted_pool,
)
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import Bot

# Max 0.25: beyond 30% of balance_in the pool & engine correctly revert
# (on-chain MAX_IN_RATIO constraint) — out-of-domain inputs are not parity rows.
_MULTS = (0.000001, 0.001, 0.01, 0.1, 0.25)
_VAULT = "0xBA12222222228d8Ba445958a75a0704d566BF2C8"

INVARIANT_V1 = 1
INVARIANT_V2 = 2


def _addr(prefix: int) -> str:
    from tests.helpers.seam import to_checksum_address

    return to_checksum_address("0x" + f"{prefix:08x}" + "00" * 16)


def _token(bot: Bot, decimals: int, tag: int) -> Any:
    return make_erc20(
        bot,
        _addr(0x1000 + tag * 0x100 + decimals),
        name=f"T{decimals}_{tag}",
        symbol=f"T{decimals}_{tag}",
        decimals=decimals,
        chain_id=31337,
    )


def _sf(decimals: int) -> int:
    return 10 ** (18 - decimals)


if TYPE_CHECKING:
    from collections.abc import Callable


def _assert_stable_quote_parity(
    engine_call: Callable[[], int],
    companion_call: Callable[[], int],
    *,
    context: str,
    unwrap_stale: bool = False,
) -> None:
    """Assert numeric parity, or both sides refuse with SwapMathOverflowError."""

    def _companion() -> int:
        try:
            return companion_call()
        except StaleRateResult as stale:
            if not unwrap_stale:
                raise
            return stale.amount_out

    try:
        engine = engine_call()
    except SwapMathOverflowError:
        with pytest.raises(SwapMathOverflowError):
            _companion()
        return
    companion = _companion()
    assert companion == engine, f"{context}: py={companion} engine={engine}"


class TestWeightedCompanionVsEngine:
    """WeightedPool: python companion == rust engine (both directions)."""

    @pytest.mark.parametrize(("d0", "d1"), [(18, 18), (18, 6), (6, 18), (8, 18), (18, 8)])
    @pytest.mark.parametrize(("w0", "w1"), [(50, 50), (80, 20), (20, 80)])
    @pytest.mark.parametrize("fee_frac", [Fraction(0), Fraction(3, 1000), Fraction(7, 10000)])
    @pytest.mark.parametrize("pow_version", [1, 2])
    def test_given_in_matches_engine(
        self,
        d0: int,
        d1: int,
        w0: int,
        w1: int,
        fee_frac: Fraction,
        pow_version: int,
    ) -> None:
        bot = Bot()
        t0, t1 = _token(bot, d0, 1), _token(bot, d1, 2)
        balances = [10_000 * 10**d0, 10_000 * 10**d1]
        weights = [w0 * 10**16, w1 * 10**16]
        lp = make_balancer_weighted_pool(
            _addr(0xAA01 + pow_version),
            pool_id=bytes([pow_version]) + bytes(range(31)),
            vault=_VAULT,
            tokens=[t0, t1],
            balances=balances,
            fee=fee_frac,
            weights=weights,
            pow_version=pow_version,
        )
        for i, zfo in ((0, True), (1, False)):
            t_in, t_out = (t0, t1)[i], (t0, t1)[1 - i]
            for mult in _MULTS:
                amount = int(balances[i] * mult)
                engine = lp._py_pool.calculate_tokens_out(zero_for_one=zfo, amount_in=amount)
                calc = lp.calculate_tokens_out_from_tokens_in(
                    token_in=t_in,
                    token_out=t_out,
                    token_in_quantity=amount,
                )
                assert calc == engine, (
                    f"dec=({d0},{d1}) w=({w0},{w1}) fee={fee_frac} pow={pow_version} "
                    f"mult={mult}: py={calc} engine={engine}"
                )

    def test_multitoken_pairs_match_engine_pair_surface(self) -> None:
        """A 3-token weighted pool: every pair via the N-token engine surface."""
        bot = Bot()
        decs = (18, 6, 8)
        tokens = [_token(bot, d, i + 3) for i, d in enumerate(decs)]
        balances = [50_000 * 10**d for d in decs]
        weights = [33 * 10**16, 33 * 10**16, 34 * 10**16]
        lp = make_balancer_weighted_pool(
            _addr(0xAB03),
            pool_id=b"\x03" + bytes(range(31)),
            vault=_VAULT,
            tokens=tokens,
            balances=balances,
            fee=Fraction(3, 1000),
            weights=weights,
            pow_version=2,
        )
        for i, j in ((0, 1), (1, 2), (0, 2), (2, 0), (2, 1)):
            for mult in _MULTS:
                amount = int(balances[i] * mult)
                engine = lp._py_pool.calculate_tokens_out_for_pair(
                    index_in=i,
                    index_out=j,
                    amount_in=amount,
                )
                calc = lp.calculate_tokens_out_from_tokens_in(
                    token_in=tokens[i],
                    token_out=tokens[j],
                    token_in_quantity=amount,
                )
                assert calc == engine, f"pair({i},{j}) mult={mult}: py={calc} engine={engine}"

    def test_given_out_matches_engine_pair_surface(self) -> None:
        """Given-out: python companion == engine pair surface (both pow versions).

        The recorded on-chain GIVEN_OUT reference lands with the harness
        inGivenOut entries (tier3 proptest); this row pins python == engine.
        """
        bot = Bot()
        d0, d1 = 18, 6
        t0, t1 = _token(bot, d0, 1), _token(bot, d1, 2)
        balances = [10_000 * 10**d0, 10_000 * 10**d1]
        for pow_version, fee_frac in ((1, Fraction(0)), (2, Fraction(3, 1000))):
            lp = make_balancer_weighted_pool(
                _addr(0xCC00 + pow_version),
                pool_id=bytes([0x40 + pow_version]) + bytes(range(31)),
                vault=_VAULT,
                tokens=[t0, t1],
                balances=balances,
                fee=fee_frac,
                weights=[50 * 10**16, 50 * 10**16],
                pow_version=pow_version,
            )
            for i, zfo in ((0, True), (1, False)):
                t_in, t_out = (t0, t1)[i], (t0, t1)[1 - i]
                out_balance = balances[1 - i]
                for mult in _MULTS:
                    amount_out = int(out_balance * mult)
                    engine = lp._py_pool.calculate_tokens_in_for_pair(
                        index_in=i,
                        index_out=1 - i,
                        amount_out=amount_out,
                    )
                    calc = lp.calculate_tokens_in_from_tokens_out(
                        token_in=t_in,
                        token_out=t_out,
                        token_out_quantity=amount_out,
                    )
                    assert calc == engine, (
                        f"given-out pow={pow_version} zfo={zfo} mult={mult}: "
                        f"py={calc} engine={engine}"
                    )


class TestStableCompanionVsEngine:
    """StablePool: python companion == rust engine (V1 + V2 invariants)."""

    def test_composable_v1_matches_engine(self) -> None:
        """ComposableStablePool (INVARIANT_V1, BPT in balances)."""
        bot = Bot()
        tokens = [
            _token(bot, 18, 9),
            _token(bot, 6, 10),
            make_erc20(bot, _addr(0xBEEF), name="BPT", symbol="BPT", decimals=18, chain_id=31337),
        ]
        balances = [25_000 * 10**18, 25_000 * 10**6, 12_345 * 10**18]
        lp = make_balancer_stable_pool(
            _addr(0xBB02),
            pool_id=bytes(range(32)),
            vault=_VAULT,
            tokens=tokens,
            balances=balances,
            fee=Fraction(1, 1000),
            amp=250 * 1000,
            scaling_factors=[_sf(18), _sf(6), _sf(18)],
            bpt_idx=2,
            invariant_version=INVARIANT_V1,
        )
        for i, zfo in ((0, True), (1, False)):
            t_in, t_out = tokens[i], tokens[1 - i]
            for mult in _MULTS:
                amount = int(balances[i] * mult)
                _assert_stable_quote_parity(
                    lambda zfo=zfo, amount=amount: lp._py_pool.calculate_tokens_out(
                        zero_for_one=zfo,
                        amount_in=amount,
                    ),
                    lambda t_in=t_in, t_out=t_out, amount=amount: (
                        lp.calculate_tokens_out_from_tokens_in(
                            token_in=t_in,
                            token_out=t_out,
                            token_in_quantity=amount,
                        )
                    ),
                    context=f"composable V1 zfo={zfo} mult={mult}",
                    unwrap_stale=True,
                )

    def test_metastable_v2_matches_engine(self) -> None:
        """MetaStablePool (INVARIANT_V2) with explicit scaling factors."""
        bot = Bot()
        tokens = [_token(bot, 18, 11), _token(bot, 18, 12)]
        balances = [100_000 * 10**18, 100_000 * 10**18]
        lp = make_balancer_stable_pool(
            _addr(0xBB03),
            pool_id=bytes(range(32)),
            vault=_VAULT,
            tokens=tokens,
            balances=balances,
            fee=Fraction(4, 10000),
            amp=1000 * 1000,
            scaling_factors=[_sf(18), _sf(18)],
            bpt_idx=None,
            invariant_version=INVARIANT_V2,
        )
        for i, zfo in ((0, True), (1, False)):
            t_in, t_out = tokens[i], tokens[1 - i]
            for mult in _MULTS:
                amount = int(balances[i] * mult)
                _assert_stable_quote_parity(
                    lambda zfo=zfo, amount=amount: lp._py_pool.calculate_tokens_out(
                        zero_for_one=zfo,
                        amount_in=amount,
                    ),
                    lambda t_in=t_in, t_out=t_out, amount=amount: (
                        lp.calculate_tokens_out_from_tokens_in(
                            token_in=t_in,
                            token_out=t_out,
                            token_in_quantity=amount,
                        )
                    ),
                    context=f"metastable V2 zfo={zfo} mult={mult}",
                )

    def test_plain_2021_v2_multitoken_matches_engine(self) -> None:
        """Plain 2021 StablePool (INVARIANT_V2, no BPT, 3 tokens).

        The deployed 2021-06 StableMath is the roundUp P_D revision
        (INVARIANT_V2); this drives the multi-token pair surface through both
        companion methods in both directions.
        """
        bot = Bot()
        decs = (18, 6, 8)
        tokens = [_token(bot, d, i + 20) for i, d in enumerate(decs)]
        balances = [100_000 * 10**18, 100_000 * 10**6, 50_000 * 10**8]
        lp = make_balancer_stable_pool(
            _addr(0xBB04),
            pool_id=b"\x04" + bytes(range(31)),
            vault=_VAULT,
            tokens=tokens,
            balances=balances,
            fee=Fraction(1, 1000),
            amp=250 * 1000,
            scaling_factors=[_sf(d) for d in decs],
            bpt_idx=None,
            invariant_version=INVARIANT_V2,
        )
        for i, j in ((0, 1), (1, 0), (1, 2), (2, 1)):
            for mult in _MULTS:
                amount_in = int(balances[i] * mult)
                _assert_stable_quote_parity(
                    lambda i=i, j=j, amount_in=amount_in: lp._py_pool.calculate_tokens_out_for_pair(
                        index_in=i,
                        index_out=j,
                        amount_in=amount_in,
                    ),
                    lambda i=i, j=j, amount_in=amount_in: lp.calculate_tokens_out_from_tokens_in(
                        token_in=tokens[i],
                        token_out=tokens[j],
                        token_in_quantity=amount_in,
                    ),
                    context=f"plain 2021 V2 given-in pair({i},{j}) mult={mult}",
                )
                amount_out = int(balances[j] * mult)
                _assert_stable_quote_parity(
                    lambda i=i, j=j, amount_out=amount_out: (
                        lp._py_pool.calculate_tokens_in_for_pair(
                            index_in=i,
                            index_out=j,
                            amount_out=amount_out,
                        )
                    ),
                    lambda i=i, j=j, amount_out=amount_out: lp.calculate_tokens_in_from_tokens_out(
                        token_in=tokens[i],
                        token_out=tokens[j],
                        token_out_quantity=amount_out,
                    ),
                    context=f"plain 2021 V2 given-out pair({i},{j}) mult={mult}",
                )


def test_stable_external_update_refuses_an_amp_change() -> None:
    """An update carrying a new A is refused, never applied with A dropped."""
    bot = Bot()
    tokens = [_token(bot, 18, 40), _token(bot, 18, 41)]
    balances = [100_000 * 10**18, 100_000 * 10**18]
    lp = make_balancer_stable_pool(
        _addr(0xBB05),
        pool_id=b"\x05" + bytes(range(31)),
        vault=_VAULT,
        tokens=tokens,
        balances=balances,
        fee=Fraction(1, 1000),
        amp=1000 * 1000,
        scaling_factors=[_sf(18), _sf(18)],
        bpt_idx=None,
        invariant_version=INVARIANT_V2,
    )
    new_balances = [balances[0] + 1, balances[1]]
    with pytest.raises(ExternalUpdateError, match="amp"):
        lp.external_update(
            BalancerV2StablePoolExternalUpdate(
                block_number=1,
                balances=new_balances,
                amp=2000 * 1000,
            )
        )
    assert lp.amp == 1000 * 1000
    assert lp.balances == tuple(balances)
    lp.external_update(
        BalancerV2StablePoolExternalUpdate(
            block_number=1,
            balances=new_balances,
            amp=1000 * 1000,
        )
    )
    assert lp.balances == tuple(new_balances)


def test_weighted_companion_refuses_an_unknown_pow_version() -> None:
    """The companion's ``pow_version`` is an enum, not a boolean flag.

    A registered identity whose discriminant is neither 1 (V1) nor 2 (V2) must
    raise: rendering it as V2 silently selects V2's rounding in the swap math,
    so a drifted discriminant would trade on the wrong FixedPoint revision.
    """
    bot = Bot()
    t0, t1 = _token(bot, 18, 30), _token(bot, 18, 31)
    with pytest.raises(DegenbotValueError, match="pow_version"):
        make_balancer_weighted_pool(
            _addr(0xAE01),
            pool_id=b"\x63" + bytes(range(31)),
            vault=_VAULT,
            tokens=[t0, t1],
            balances=[10_000 * 10**18, 10_000 * 10**18],
            fee=Fraction(0),
            weights=[5 * 10**17, 5 * 10**17],
            pow_version=3,
            py_bot=bot,
        )
