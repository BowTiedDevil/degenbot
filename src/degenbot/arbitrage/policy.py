"""Path-composition rejection predicates.

A :class:`~degenbot.arbitrage.EngineRegistry` can refuse an
:func:`~degenbot.arbitrage.EngineRegistry.register_path` candidate by
*policy* — token denylist/allowlist, hop-count min/max, min-liquidity gate,
duplicate-pool guard. This is the distinct, policy-layer concern; the Rust
core's pool *admission* floor (hooked/dynamic-fee V4 refusal, surfaced as
``HookedPoolRejectedError` / ``DynamicFeePoolRejectedError``) stays in the
Rust core (ADR-005 standalone-core constraint).

The rule set is the CORE's (`CrawlPathPolicy` over a
`PathCompositionView`): this module adapts a driver's `(pool, zero_for_one)`
sequence into the view's hop facts, drives the core through the FFI, and
renders the core's typed refusal as a member of the
:class:`~degenbot.exceptions.PathRejectedError` family (subclassing
:class:`~degenbot.exceptions.ArbitrageError`, NOT ``ValueError``) so callers
classify by type — the same typed-exception pattern used for pool admission +
verification.

The predicate is a pluggable protocol: callers inject a
:class:`PathPolicy` (or any structural implementation of
:class:`PathCompositionPredicate`) into ``EngineRegistry``.
"""

from __future__ import annotations

import dataclasses
import itertools
import sys
from typing import TYPE_CHECKING, Protocol, runtime_checkable

from degenbot.arbitrage import PathCompositionView
from degenbot.builders.erc20_builder import NATIVE_SENTINEL_ADDRESSES
from degenbot.checksum_cache import get_checksum_address
from degenbot.erc20 import Erc20Token
from degenbot.exceptions import (
    DegenbotValueError,
    DuplicatePoolError,
    HopCountExceededError,
    HopCountInsufficientError,
    InsufficientLiquidityError,
    LiquidityUnmeasuredError,
    TokenDenylistedError,
)
from degenbot.uniswap.v2_liquidity_pool import UniswapV2Pool
from degenbot.uniswap.v3_liquidity_pool import UniswapV3Pool
from degenbot.uniswap.v4_liquidity_pool import UniswapV4Pool
from degenbot.utils.bytes import to_0x_hex

if TYPE_CHECKING:
    from collections.abc import Callable, Sequence

    from degenbot.types.chain import ChecksummedAddress

__all__ = [
    "NoOpPathPredicate",
    "PathCompositionPredicate",
    "PathPolicy",
    "touched_tokens",
]

#: The concrete pool union ``register_path`` accepts.
type ArbPathPool = UniswapV2Pool | UniswapV3Pool | UniswapV4Pool


@runtime_checkable
class PathCompositionPredicate(Protocol):
    """Pluggable path-composition policy.

    Evaluate a path candidate ``(pool, zero_for_one)`` sequence. Accept by
    returning ``None``; reject by raising a
    :class:`~degenbot.exceptions.PathRejectedError` subtype. Rejections
    propagate out of
    :meth:`~degenbot.arbitrage.EngineRegistry.register_path` so callers
    classify by type.
    """

    def evaluate(self, pools_and_zfos: Sequence[tuple[ArbPathPool, bool]]) -> None:
        """Evaluate the path; raise ``PathRejectedError`` to reject."""
        ...


class NoOpPathPredicate:
    """Default predicate — accepts every path (no policy enforced)."""

    def evaluate(
        self,
        pools_and_zfos: Sequence[tuple[ArbPathPool, bool]],
    ) -> None:
        """Accept the path (no-op)."""
        # Intentionally empty: the default predicate enforces no policy.


def _policy_address(token: ChecksummedAddress | str) -> ChecksummedAddress:
    """Return the checksummed token address a policy entry names.

    Returns:
        The checksummed address the entry names.

    Raises:
        DegenbotValueError: If the entry is a raw protocol native-asset
            sentinel — one protocol's wire spelling, never a way to name the
            native asset in an input (ADR-097 D1).

    """
    address = get_checksum_address(token)
    if address in NATIVE_SENTINEL_ADDRESSES:
        msg = (
            f"Policy token {address} is a protocol native-asset sentinel, "
            "not a token contract address; name the native asset through "
            "NativeToken (Bot.get_native_token)."
        )
        raise DegenbotValueError(message=msg)
    return address


def _hop_wire_tokens(pool: ArbPathPool) -> tuple[str, str]:
    """Return the ``(token0, token1)`` wire addresses a hop's pool holds.

    Each leg carries the wire spelling its pool's protocol gives it — the key
    space the core's ``touched_tokens`` reads off the view's hop facts. A V4
    pair's key already carries its currencies (a native leg is that protocol's
    ``address(0)`` currency there); a raw sentinel never NAMES the native
    asset in a policy input (ADR-097 D1), and :func:`_policy_address` refuses
    one there.

    Returns:
        The pool's ``(token0, token1)`` wire addresses, in on-chain order.

    """
    if isinstance(pool, UniswapV4Pool):
        return pool.pool_key.currency0, pool.pool_key.currency1
    # A V2/V3 pair holds only ERC-20 contracts — the native asset gets a wire
    # spelling only from a protocol that carries one (the V4 currencies above)
    # (ADR-097 D3).
    assert isinstance(pool.token0, Erc20Token)
    assert isinstance(pool.token1, Erc20Token)
    return pool.token0.address, pool.token1.address


def _hop_facts(
    pool: ArbPathPool,
    zfo: bool,  # ruff:ignore[boolean-type-hint-positional-argument]
    liquidity_of: Callable[[ArbPathPool], int] | None,
) -> dict[str, object]:
    """Return one hop's composition facts, the core view's input.

    The family tag, the pool id, and the duplicate-guard identity all come from
    the pool's own registered identity, so this adapter never derives a family
    or an id of its own.

    Returns:
        The hop's facts, keyed as ``PathCompositionView.from_hops`` reads
        them.

    """
    token0, token1 = _hop_wire_tokens(pool)
    facts: dict[str, object] = {
        "pool_id": pool.engine_pool_id,
        "family": pool.engine_family,
        "zero_for_one": zfo,
        "token0": token0,
        "token1": token1,
        "liquidity": None if liquidity_of is None else liquidity_of(pool),
    }
    if isinstance(pool, UniswapV4Pool):
        # A V4 pool's identity is its own pool id: one ``PoolManager`` hosts
        # many pools, so its address is not unique per pool.
        facts["address"] = None
        facts["v4_pool_id"] = to_0x_hex(pool.pool_id)
    else:
        facts["address"] = get_checksum_address(pool.address)
        facts["v4_pool_id"] = None
    return facts


def _hop_direction_tokens(pool: ArbPathPool, zfo: bool) -> tuple[str, str]:  # ruff:ignore[boolean-type-hint-positional-argument]
    """Return one hop's direction-filtered ``(token_in, token_out)`` wire pair.

    Returns:
        The input and output token wire spellings for the hop orientation.

    """
    token0, token1 = _hop_wire_tokens(pool)
    return (token0, token1) if zfo else (token1, token0)


def _validate_hop_continuity(
    pools_and_zfos: Sequence[tuple[ArbPathPool, bool]],
) -> None:
    """Refuse a driver path whose hops do not chain.

    Raises:
        DegenbotValueError: When one hop's output token differs from the next
            hop's input token.

    """
    hops = list(pools_and_zfos)
    for index, ((pool, zfo), (next_pool, next_zfo)) in enumerate(itertools.pairwise(hops)):
        _token_in, token_out = _hop_direction_tokens(pool, zfo)
        next_in, _next_out = _hop_direction_tokens(next_pool, next_zfo)
        if get_checksum_address(token_out) != get_checksum_address(next_in):
            msg = (
                f"Path hops do not chain at hop {index}: output {token_out} "
                f"does not match next input {next_in}"
            )
            raise DegenbotValueError(message=msg)


def _composition_view(
    pools_and_zfos: Sequence[tuple[ArbPathPool, bool]],
    liquidity_of: Callable[[ArbPathPool], int] | None = None,
) -> PathCompositionView:
    """Return the core composition view of a path candidate.

    Returns:
        The view the core evaluates and reads touched tokens from.

    """
    _validate_hop_continuity(pools_and_zfos)
    return PathCompositionView.from_hops([
        _hop_facts(pool, zfo, liquidity_of) for pool, zfo in pools_and_zfos
    ])


def touched_tokens(pools_and_zfos: Sequence[tuple[ArbPathPool, bool]]) -> list[str]:
    """Return the ordered, de-duplicated token addresses a path touches.

    Captures the input token (first hop's ``token_in``) + every hop's
    ``token_out`` (which includes all intermediate connecting tokens and the
    final profit token). Order: input first, then each hop's output in path
    order; duplicates removed preserving first occurrence. The core answers the
    fold (``touched_tokens`` in ``policy.rs``) and this wrapper renders each
    wire spelling as a checksummed address.

    Returns:
        The ordered, de-duplicated list of touched token addresses (input +
        intermediates + profit token).

    """
    return [
        get_checksum_address(token) for token in _composition_view(pools_and_zfos).touched_tokens()
    ]


def _raise_refusal(refusal: dict[str, object]) -> None:
    """Raise the typed rejection the core's refusal names.

    The verdict is the core's, so the refusal's ``kind`` picks the
    ``PathRejectedError`` subtype that renders it — never a message a caller
    would have to parse.

    Raises:
        HopCountInsufficientError: The path is below the core's minimum hops.
        HopCountExceededError: The path exceeds the core's maximum hops.
        TokenDenylistedError: A touched token is denylisted, or absent from a
            configured allowlist.
        DuplicatePoolError: The path repeats a pool identity.
        InsufficientLiquidityError: A hop's liquidity reading is below the
            floor.
        LiquidityUnmeasuredError: The floor was configured but a hop carried
            no liquidity reading.
        DegenbotValueError: The core answered a refusal this driver does not
            know.

    """
    kind = refusal["kind"]
    if kind == "hop-count-insufficient":
        raise HopCountInsufficientError(
            hop_count=int(str(refusal["hops"])),
            min_hops=int(str(refusal["min"])),
        )
    if kind == "hop-count-exceeded":
        raise HopCountExceededError(
            hop_count=int(str(refusal["hops"])),
            max_hops=int(str(refusal["max"])),
        )
    if kind == "token-denylisted":
        raise TokenDenylistedError(token=get_checksum_address(str(refusal["token"])))
    if kind == "duplicate-pool":
        address = refusal.get("address")
        identity = (
            get_checksum_address(str(address))
            if address is not None
            else str(refusal["v4_pool_id"])
        )
        raise DuplicatePoolError(pool=identity)
    if kind == "insufficient-liquidity":
        raise InsufficientLiquidityError(
            liquidity=int(str(refusal["liquidity"])),
            min_liquidity=int(str(refusal["min"])),
        )
    if kind == "liquidity-unmeasured":
        raise LiquidityUnmeasuredError(pool_id=int(str(refusal["pool_id"])))
    msg = f"The core answered a path verdict this driver does not know: {refusal!r}"
    raise DegenbotValueError(message=msg)


@dataclasses.dataclass(frozen=True)
class PathPolicy:
    """Composable path-composition policy implementing the predicate protocol.

    Every rule is opt-in via its fields; the defaults accept any path. The
    rules are the CORE's (``CrawlPathPolicy`` over the view this module
    adapts), evaluated in the core's fixed order so the *first* violation raises
    (deterministic for callers' classification):

    1. hop-count bounds (min then max)
    2. token denylist / allowlist
    3. duplicate-pool guard
    4. min-liquidity gate (only when ``liquidity_of`` is supplied)

    Token-address inputs are normalized by checksum so denylist/allowlist
    entries supplied in any case match the hops' wire token addresses. A raw
    protocol sentinel is refused loudly (ADR-097 D1): one protocol's wire
    spelling is never a way to name the native asset in an input.

    The library deliberately does NOT encode pool-type-specific liquidity
    math (V2 reserves vs. V3/V4 ``liquidity``/``sqrt_price_x96``). Supply a
    ``liquidity_of`` callable that returns the liquidity proxy for a pool, or
    leave it ``None`` to disable the gate explicitly (the no-extractor
    policy sends no floor to the core). When an extractor IS supplied, every
    hop must be measured: an extractor returning ``None`` leaves the hop
    unmeasured and the configured floor refuses it
    (``LiquidityUnmeasuredError``).
    """

    disallowed_tokens: frozenset[str] = frozenset()
    allowed_tokens: frozenset[str] | None = None
    min_hops: int = 1
    max_hops: int = sys.maxsize
    min_liquidity: int = 0
    liquidity_of: Callable[[ArbPathPool], int] | None = None
    reject_duplicate_pools: bool = True

    def evaluate(self, pools_and_zfos: Sequence[tuple[ArbPathPool, bool]]) -> None:
        """Evaluate all enabled rules; raise on the first violation.

        The core evaluates the view and names the first rule it refuses, so a
        violation surfaces as that rule's ``PathRejectedError` subtype: hop
        count (``HopCountInsufficientError`` / ``HopCountExceededError``), the
        token filter (``TokenDenylistedError`` for a denylisted token or one
        absent from an allowlist), the duplicate-pool guard
        (``DuplicatePoolError``), or the liquidity floor
        (``InsufficientLiquidityError``).
        """
        refusal = _composition_view(pools_and_zfos, self.liquidity_of).evaluate(self._policy_data())
        if refusal is not None:
            _raise_refusal(refusal)

    def _policy_data(self) -> dict[str, object]:
        """Return the policy as the data dict the core's parse reads.

        Returns:
            The policy's rules, its token sets normalized by checksum.

        """
        return {
            "min_hops": self.min_hops,
            "max_hops": self.max_hops,
            "disallowed_tokens": sorted(_policy_address(token) for token in self.disallowed_tokens),
            "allowed_tokens": (
                None
                if self.allowed_tokens is None
                else sorted(_policy_address(token) for token in self.allowed_tokens)
            ),
            # No extractor => the gate is explicitly off: omit the floor
            # instead of shipping min_liquidity with unmeasured hops.
            "min_liquidity": self.min_liquidity if self.liquidity_of is not None else 0,
            "reject_duplicate_pools": self.reject_duplicate_pools,
        }
