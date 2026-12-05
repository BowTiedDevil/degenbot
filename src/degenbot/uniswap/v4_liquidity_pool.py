"""UniswapV4Pool: concentrated liquidity AMM companion over a Pool handle.

The V4 companion sits on the same `Pool` handle topology as the V3
companion. Rust `BotState` is the single source of
truth for V4 mutable state (scalars, tick data, reorg journal); this companion
reads it through `self._py_pool` (atomic `snapshot_v3()` for scalars — already
V3/V4-generic via `get_v3_or_v4_pool` — + `tick_data()`/`tick_bitmap` for the
 tick maps). The companion is a READ surface: state moves on the pump's own
door (`Bot.dispatch_log` → `LogDispatcher` decode → apply), never through a
companion write method.

There is no `_state_mgr` / `_state_cache` / `state_cache_depth`: the
`StateCache` temporal-navigation layer lives in Rust (journal +
discard/restore).

V4-specific identity (pool_id, pool_manager_address, pool_key, hook_address)
stays Python-side — matches V3 keeping tokens/factory/fee Python-side; the
fee/state-view values read off the handle (self-describing, ADR-085 D4). The hook
permission table and the amount-modifying classification live in Rust
(`degenbot_pools`), surfaced through the handle
(`Pool.active_hook_permissions` / `Pool.amount_modifying_hook_permissions`),
and the admission verdicts come from `Bot.register_v4_pool`.

Checked words (a tick-data fetcher probed `tickBitmap(word)` and the on-chain
bitmap was zero) are tracked in Rust `known_bitmap_words` (Sparse only — see
the V3 companion's sparse-map note); `tick_bitmap` surfaces the known word
positions as a `set[int]` so the fetch loop breaks with no client-side bitmap
shadow.
"""

from __future__ import annotations

import dataclasses
from enum import StrEnum
from typing import TYPE_CHECKING, Any, Self, cast

from degenbot.abi import encode
from degenbot.checksum_cache import get_checksum_address
from degenbot.constants import ZERO_ADDRESS
from degenbot.crypto import keccak256
from degenbot.erc20 import Erc20Token, NativeToken, wrap_token_handle
from degenbot.exceptions import DegenbotValueError
from degenbot.uniswap.concentrated_liquidity_base import ConcentratedLiquidityBase
from degenbot.uniswap.v4_pool_calc import UniswapV4PoolCalc
from degenbot.uniswap.v4_pool_quoter import UniswapV4SwapQuoter
from degenbot.uniswap.v4_pool_state import V4PoolState
from degenbot.uniswap.v4_types import (
    UniswapV4PoolKey,
    UniswapV4PoolState,
)
from degenbot.utils.bytes import to_0x_hex


def v4_currency(token: Erc20Token | NativeToken) -> ChecksummedAddress:
    """Return the V4 `Currency` spelling of `token` — the protocol's wire view.

    One of exactly three places the conceptual native token becomes V4's
    `address(0)` currency (ADR-097 D3): PoolKey/pool-id derivation. The
    inverse translation (zero -> `NativeToken`) happens only at the V4
    identity getters; generic inputs never carry the raw spelling.

    Returns:
        The V4 `Currency` — an address, ``address(0)`` for the native token.

    """
    return ZERO_ADDRESS if isinstance(token, NativeToken) else token.address


if TYPE_CHECKING:
    from degenbot.types import Pool
    from degenbot.types.chain import ChecksummedAddress


@dataclasses.dataclass(slots=True)
class SwapResult:
    """SwapResult class."""

    sqrt_price_x96: int
    tick: int
    liquidity: int


@dataclasses.dataclass(slots=True, frozen=True)
class SwapDelta:
    """SwapDelta class."""

    currency0: int
    currency1: int

    @property
    def amount_in(self) -> int:
        """The deposited token amount."""
        return -min(self.currency0, self.currency1)

    @property
    def amount_out(self) -> int:
        """The withdrawn token amount."""
        return max(self.currency0, self.currency1)


@dataclasses.dataclass(slots=True, frozen=True)
class ProtocolFee:
    """ProtocolFee class."""

    zero_for_one: int
    one_for_zero: int


@dataclasses.dataclass(slots=True, frozen=True)
class Slot0:
    """Slot0 class."""

    sqrt_price_x96: int
    tick: int
    protocol_fee: ProtocolFee
    lp_fee: int


NATIVE_CURRENCY_ADDRESS = ZERO_ADDRESS


class Hooks(StrEnum):
    """The v4-core hook permissions, by name.

    The members are a vocabulary, not a bitmask: the Rust core owns the one
    interpretation of a hook address's low 16 bits (which bit names which
    permission, and which permissions can change a swap's amounts), and this
    companion reads the active set off the handle
    (``Pool.active_hook_permissions`` / ``Pool.amount_modifying_hook_permissions``).
    A member's value is therefore its own name.
    """

    # ref: https://github.com/Uniswap/v4-core/blob/main/src/libraries/Hooks.sol
    BEFORE_INITIALIZE = "BEFORE_INITIALIZE"
    AFTER_INITIALIZE = "AFTER_INITIALIZE"
    BEFORE_ADD_LIQUIDITY = "BEFORE_ADD_LIQUIDITY"
    AFTER_ADD_LIQUIDITY = "AFTER_ADD_LIQUIDITY"
    BEFORE_REMOVE_LIQUIDITY = "BEFORE_REMOVE_LIQUIDITY"
    AFTER_REMOVE_LIQUIDITY = "AFTER_REMOVE_LIQUIDITY"
    BEFORE_SWAP = "BEFORE_SWAP"
    AFTER_SWAP = "AFTER_SWAP"
    BEFORE_DONATE = "BEFORE_DONATE"
    AFTER_DONATE = "AFTER_DONATE"
    BEFORE_SWAP_RETURNS_DELTA = "BEFORE_SWAP_RETURNS_DELTA"
    AFTER_SWAP_RETURNS_DELTA = "AFTER_SWAP_RETURNS_DELTA"
    AFTER_ADD_LIQUIDITY_RETURNS_DELTA = "AFTER_ADD_LIQUIDITY_RETURNS_DELTA"
    AFTER_REMOVE_LIQUIDITY_RETURNS_DELTA = "AFTER_REMOVE_LIQUIDITY_RETURNS_DELTA"


class UniswapV4Pool(
    V4PoolState,
    UniswapV4PoolCalc,
    ConcentratedLiquidityBase,
):
    """A Uniswap V4 concentrated-liquidity pool companion over a ``Pool`` handle.

    Rust owns the mutable state (scalars + tick data + reorg journal) as
    ``V4PoolState``; this companion reads it through ``self._py_pool`` (one
    atomic ``snapshot_v3()`` for scalars — already V3/V4-generic via
    ``get_v3_or_v4_pool`` — + ``tick_data_snapshot()`` /
    ``tick_data()``/``tick_bitmap`` for the tick maps). V4-specific identity
    (pool_id, pool_manager, pool_key, hooks,
    protocol_fee, lp_fee, state_view_address) stays Python-side — matches V3.

    Construct via the V4 builder (which registers in Rust and hands the handle
    here); tests use ``make_v4_pool``.

    Hook permissions: a hook address's low 16 bits are its permission bitmask,
    and the core owns the one reading of them. ``active_hooks`` and the
    swap-modifying set the quoter verdicts on are both the core's answers, read
    off the handle; the companion holds no bit arithmetic of its own.

    Hook admission: pools with amount-modifying hooks and pools keyed at the
    dynamic-fee sentinel (`fee == 0x800000`, the exact v4-core
    `LPFeeLibrary.DYNAMIC_FEE_FLAG`) are ADMITTED in Rust
    (`BotState::register_v4_pool`) since ADR-037 / F1 — their simulations carry
    `Caveats::HOOKED_POOL` and their search-time charge is the last measured hook
    charge per direction. This companion therefore holds them like any other V4
    pool.
    """

    type PoolState = UniswapV4PoolState

    # Instance attributes set in `from_handle` (the only construction seam).
    _py_pool: Pool
    _pool_id: bytes
    _pool_manager_address: ChecksummedAddress
    hook_address: ChecksummedAddress
    _state_view_address: ChecksummedAddress
    active_hooks: frozenset[Hooks]
    _swap_hooks: frozenset[Hooks]
    _token0: Erc20Token | NativeToken
    _token1: Erc20Token | NativeToken
    _pool_key: UniswapV4PoolKey
    name: str
    protocol_fee: ProtocolFee
    lp_fee: int
    _initial_state_block: int

    def __init__(self, *args: Any, **kwargs: Any) -> None:  # ruff:ignore[unused-method-argument]
        """Direct construction is forbidden.

        ``UniswapV4Pool`` is a Python companion over a Rust-owned
        ``Pool`` handle. The handle can only be produced by
        registering a pool in a ``Bot`` — there is no way for a caller to
        hand-build one. Use the registered entry points instead:

        - Production: ``Bot.build_pool(address)``
        - Tests: ``make_v4_pool(...)``

        Both register the pool in Rust, obtain the ``Pool``
        handle, and wrap it via :meth:`from_handle` (mirroring Polars'
        ``_from_pydf`` seam).

        Raises:
            TypeError: Always. Direct construction is not supported.

        """
        msg = (
            f"{type(self).__name__} cannot be constructed directly. "
            "Use Bot.build_pool(address) (production) or make_v4_pool(...) "
            "(tests) to register the pool in Rust and obtain the "
            "Pool handle to wrap."
        )
        raise TypeError(msg)

    @classmethod
    def from_handle(cls, py_pool: Pool) -> Self:
        """Wrap a Rust-owned ``Pool`` handle as a Python companion.

        Internal seam (ADR-005, Polars-style ``_from_pydf`` pattern). The
        handle is self-describing: every identity field (pool_manager,
        pool_id, pool_key, hooks, tokens, fee, tick_spacing) is read off it
        — no identity is passed as constructor args. Rust owns the mutable
        state (slot0 + tick_data + reorg journal) as ``V4PoolState`` and the
        immutable registration metadata as ``V4PoolIdentity``; this companion
        reads both through ``self._py_pool``.

        Protocol fee / LP fee / state_view_address are read off the handle
        like every identity field (the handle is self-describing, ADR-085
        D4) — no builder-supplied override threads them.

        Returns:
            A ``cls`` instance wrapping ``py_pool``.

        Raises:
            DegenbotValueError: If the handle is not a V4-family pool.

        """
        self = cls.__new__(cls)
        self._py_pool = py_pool

        # Species guard: `concentrated_liquidity()` is shape-level (it spans V3
        # and V4), so the arm cannot separate this companion from its sibling —
        # the tag is the class-dispatch decision.
        if py_pool.pool_family != "v4":
            msg = (
                "Pool handle is not a V4-family pool "
                f"(got pool_family {py_pool.pool_family!r}); "
                "UniswapV4Pool.from_handle requires a handle "
                "registered via register_v4_pool"
            )
            raise DegenbotValueError(message=msg)

        # Identity — all read off the handle (no shadow kwargs).
        self._pool_id = py_pool.pool_id
        self._pool_manager_address = get_checksum_address(py_pool.pool_manager_address)
        raw_hook = py_pool.hook_address
        self.hook_address = get_checksum_address(raw_hook) if raw_hook else ZERO_ADDRESS
        self._state_view_address = ZERO_ADDRESS
        self.active_hooks = frozenset(Hooks[name] for name in py_pool.active_hook_permissions)
        self._swap_hooks = frozenset(
            Hooks[name] for name in py_pool.amount_modifying_hook_permissions
        )

        py_token0 = py_pool.get_token0()
        py_token1 = py_pool.get_token1()
        if py_token0 is None or py_token1 is None:
            msg = (
                "pool tokens must be registered in the same Bot as the pool "
                "(ADR-006): get_token0/get_token1 returned None"
            )
            raise DegenbotValueError(message=msg)
        self._token0 = wrap_token_handle(py_token0)
        self._token1 = wrap_token_handle(py_token1)

        view = py_pool.concentrated_liquidity()
        self._pool_key = UniswapV4PoolKey(
            currency0=v4_currency(self._token0),
            currency1=v4_currency(self._token1),
            fee=view.fee,
            tick_spacing=view.tick_spacing,
            hooks=self.hook_address,
        )

        # Verify pool ID — the handle's pool_id is authoritative (Rust-stored).
        assert self.pool_id == (
            calculated_id := keccak256(
                encode(
                    types=["address", "address", "uint24", "int24", "address"],
                    args=[
                        self.pool_key.currency0,
                        self.pool_key.currency1,
                        self.pool_key.fee,
                        self.pool_key.tick_spacing,
                        self.pool_key.hooks,
                    ],
                ),
            )
        ), (
            f"Supplied pool ID {to_0x_hex(self.pool_id)} does not match calculated ID {to_0x_hex(calculated_id)}, {self.pool_key=}"  # ruff:ignore[line-too-long]
        )

        self.name = f"{self._token0}-{self._token1} ({self.__class__.__name__}, id={to_0x_hex(self.pool_id)})"  # ruff:ignore[line-too-long]

        # Protocol fee / LP fee / state view — read off the SAME handle as
        # every identity field (the handle is self-describing: the core's
        # state machine owns the packed slot0.protocolFee, the pool key owns
        # the static LP fee, and the manager's state-view registration owns
        # the StateView address).
        packed_protocol_fee = py_pool.protocol_fee
        self.protocol_fee = ProtocolFee(
            zero_for_one=packed_protocol_fee & 0xFFF,
            one_for_zero=packed_protocol_fee >> 12,
        )
        self.lp_fee = py_pool.lp_fee
        state_view = py_pool.state_view_address
        self._state_view_address = get_checksum_address(state_view) if state_view else ZERO_ADDRESS
        self._initial_state_block = self._py_pool.concentrated_liquidity().update_block

        return self

    def __eq__(self, other: object) -> bool:
        """Check equality with another object.

        Returns:
            True if the other object is the same pool, False otherwise.

        """
        if isinstance(other, type(self)):
            return self._pool_id == other.pool_id
        return NotImplemented

    def __hash__(self) -> int:
        """Hash.

        Returns:
            The hash of the pool ID.

        """
        return hash(self._pool_id)

    def __repr__(self) -> str:  # pragma: no cover
        """Return the canonical string representation.

        Returns:
            The string representation of the pool.

        """
        return f"{self.__class__.__name__}(id={to_0x_hex(self.pool_id)}, token0={self._token0}, token1={self._token1}, fee={self.fee}, tick spacing={self.tick_spacing})"  # ruff:ignore[line-too-long]

    def __str__(self) -> str:
        """Return the canonical string representation.

        Returns:
            The pool name string.

        """
        return self.name

    @property
    def swap_quoter(self) -> UniswapV4SwapQuoter:
        """The pool's swap quoter.

        Built over the pool's live reads and handle, so a replaced read or
        handle is always honoured.

        Returns:
            The V4 swap quoter for this pool.

        """
        return UniswapV4SwapQuoter(
            self,
            self._py_pool,
            swap_hooks=self._swap_hooks,
        )

    def calculate_tokens_in_from_tokens_out(
        self,
        token_out: Erc20Token | NativeToken,
        token_out_quantity: int,
        override_state: UniswapV4PoolState | None = None,
    ) -> int:
        """Calculate tokens in from tokens out.

        Returns:
            The required input token amount.

        """
        return self.swap_quoter.exact_out(
            token_out,
            token_out_quantity,
            override_state=override_state,
        )

    def calculate_tokens_out_from_tokens_in(
        self,
        token_in: Erc20Token | NativeToken,
        token_in_quantity: int,
        override_state: UniswapV4PoolState | None = None,
    ) -> int:
        """Calculate tokens out from tokens in.

        Returns:
            The expected output token amount.

        """
        return self.swap_quoter.exact_in(
            token_in,
            token_in_quantity,
            override_state=override_state,
        )

    @property
    def address(self) -> ChecksummedAddress:
        """Address.

        Returns:
            The pool manager address.

        """
        return self._pool_manager_address

    @property
    def pool_id(self) -> bytes:
        """Pool id.

        Returns:
            The pool ID bytes.

        """
        return self._pool_id

    @property
    def pool_key(self) -> UniswapV4PoolKey:
        """Pool key.

        Returns:
            The V4 pool key struct.

        """
        return self._pool_key

    @property
    def sqrt_price_x96(self) -> int:
        """Sqrt price x96.

        Returns:
            The current sqrt price as a Q64.96 value (from Rust).

        """
        return cast("int", self._py_pool.concentrated_liquidity().sqrt_price_x96)

    @property
    def state(self) -> UniswapV4PoolState:
        """State.

        Returns:
            The current pool state, built from one atomic Rust scalar snapshot
            (``_py_pool.snapshot_v3()`` — V3/V4-generic — ) + the tick-map
            snapshots.

        Raises:
            DegenbotValueError: If the pool is not registered in Rust.

        """
        try:
            view = self._py_pool.concentrated_liquidity()
        except ValueError as exc:
            msg = "No V4 pool state available (pool not registered in Rust)"
            raise DegenbotValueError(message=msg) from exc
        return cast(
            "UniswapV4PoolState",
            self.PoolState.__value__(
                id=self.pool_id,
                address=self._pool_manager_address,
                liquidity=view.liquidity,
                sqrt_price_x96=view.sqrt_price_x96,
                tick=view.tick,
                tick_bitmap=self.tick_bitmap,
                tick_data=self.tick_data,
                block=view.update_block,
            ),
        )

    @property
    def tick_spacing(self) -> int:
        """Tick spacing.

        Returns:
            The tick spacing for the pool (Python-side identity).

        """
        return self.pool_key.tick_spacing

    @property
    def fee(self) -> int:
        """Fee.

        Returns:
            The fee in pips (Python-side identity).

        """
        return self.pool_key.fee
