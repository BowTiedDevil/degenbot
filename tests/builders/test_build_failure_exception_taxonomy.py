"""The build-failure taxonomy is typed across the FFI: classify by data, not prose.

``Bot.build_pool`` can fail before admission is ever decided, and every
pre-admission arm is classifiable by exception TYPE plus the typed ``kind`` /
``detail`` data stamped on the instance by the PyO3 adapter (``kind`` is a
``BuildFailureKind`` member — the closed arm vocabulary; ``detail`` is the
refusal's structured source rendering):

``ValueError``
└─ ``PoolRegistrationError``
   ├─ ``SpecViolationError``      — out of spec (permanent: the pool is refused)
   ├─ ``PoolBuildRpcError``       — the provider read failed (transient: retry)
   └─ ``PoolBuildDecodeError``    — the read answered a value no pool can hold
                                    (permanent for that state: retry re-reads it)

One ``except PoolRegistrationError:`` still covers the whole taxonomy; the
three subclasses plus ``kind`` let a caller choose retry-vs-skip without
parsing the message. The DB and transient arms map to ``PoolRegistrationError``
itself with ``kind`` ``Db`` / ``Transient`` (never a plain ``RuntimeError``),
and every arm — including those two — is pinned class/kind/detail/message by
the Rust ``map_build_failure`` rendering table. The message is the FINAL text,
rendered once upstream: nothing downstream strips a prefix or re-derives a
classification from prose.

The driver here is an ``OfflineProvider`` cassette for a Balancer V2 weighted
pool: a Balancer pool carries no ``factory()`` getter, so the type resolver
identifies it by ``getPoolId()`` + ``getNormalizedWeights()`` and the build then
reads the Vault's ``getPoolTokens``, the pool's ``getSwapFeePercentage``, and
per-token ``decimals()``. Leaving one read unrecorded is a genuine transport
fault; a recorded token reporting more than 18 decimals is a genuine decode
fault; a pool on the broken-pool set is a genuine spec refusal.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from types import SimpleNamespace

import pytest

import degenbot.bot._bot as bot_module
import degenbot.exceptions
from degenbot.bot import Bot
from degenbot.types.pool_type import PoolFamily, PoolTypeDescriptor
from degenbot.crypto import function_selector
from degenbot.exceptions import (
    DegenbotValueError,
    PoolBuildDecodeError,
    PoolBuildRpcError,
    PoolRegistrationError,
    SpecViolationError,
)
from degenbot.provider import OfflineProvider
from tests.helpers.seam import (
    BuildFailureKind,
    PoolBuildDecodeError,
    PoolBuildRpcError,
)

if TYPE_CHECKING:
    import pathlib

# An arbitrary Balancer weighted pool (not on the broken-pool set).
POOL = "0x" + "aa" * 20
TOKEN0 = "0x" + "b0" * 20
TOKEN1 = "0x" + "b1" * 20
# `balancer/deployments.py::BALANCER_V2_VAULT_ADDRESS` — the singleton Vault.
VAULT = "0xBA12222222228d8Ba445958a75a0704d566BF2C8"
POOL_ID = "11" * 32
BLOCK = 100
# A Balancer weighted pool whose own `getSwapEnabled()` reports swaps disabled
# at the contract (BAL#327).
BROKEN_POOL = "0x753BD6a5bF0b14ae7e5d2877e5cD6a3398aA2AAB"

_ONE = 10**18

# The shipped chain-1 Balancer weighted factory rows (the membership walk's
# candidate set).
_BALANCER_WEIGHTED_FACTORIES = (
    "0x8E9aa87E45e92bad84D5F8DD1bff34Fb92637dE9",
    "0xcC508a455F5b0073973107Db6a878DdBDab957bC",
    "0x5Dd94Da3644DDD055fcf6B3E1aa310Bb7801EB8b",
    "0x897888115Ada5773E02aA29F775430BFB5F34c51",
    "0xA5bf2ddF098bb0Ef6d120C98217dD6B141c74EE0",
)


def _selector(signature: str) -> str:
    """4-byte function selector (lowercase hex, ``0x``-prefixed)."""
    return "0x" + function_selector(signature).hex()


def _word_uint(value: int) -> str:
    """A 32-byte ABI ``uint256`` word (hex, no ``0x``)."""
    return f"{value:064x}"


def _word_address(address: str) -> str:
    """A 20-byte address left-padded to a 32-byte ABI ``address`` word."""
    return "000000000000000000000000" + address.lower()[2:]


def _call_key(to: str, signature: str, arg: str = "") -> str:
    """The ``OfflineProvider`` ``(to, calldata)`` ``eth_call`` lookup key."""
    return f"{to.lower()}:{_selector(signature)}{arg}"


def _pool_tokens_return(tokens: list[str], balances: list[int]) -> str:
    """ABI-encode the Vault's ``(address[], uint256[], uint256)`` return tuple."""
    head = _word_uint(0x60) + _word_uint(0xC0) + _word_uint(0)
    arrays = _word_uint(len(tokens)) + "".join(_word_address(t) for t in tokens)
    values = _word_uint(len(balances)) + "".join(_word_uint(b) for b in balances)
    return head + arrays + values


def _blocks(
    *,
    pool: str = POOL,
    token0_decimals: int = 18,
    swap_enabled: bool = True,
    omit: str | None = None,
) -> dict[str, dict]:
    """One recorded block serving the reads a weighted-pool build makes."""
    calls = {
        # The identity ladder's own reads (recorded like the real chain
        # answers them for a Balancer pool): `factory()` reverts (a deployed
        # Balancer pool carries no getter), and every registered Balancer
        # factory answers `isPoolFromFactory` with a revert/false.
        _call_key(pool, "factory()"): None,
        _call_key(pool, "getPoolId()"): POOL_ID,
        # A single dynamic return value encodes as an offset word plus the array.
        _call_key(pool, "getNormalizedWeights()"): (
            _word_uint(0x20) + _word_uint(2) + _word_uint(5 * 10**17) + _word_uint(5 * 10**17)
        ),
        _call_key(VAULT, "getPoolTokens(bytes32)", POOL_ID): _pool_tokens_return(
            [TOKEN0, TOKEN1], [_ONE, 2 * _ONE]
        ),
        _call_key(pool, "getSwapFeePercentage()"): _word_uint(10**16),
        # The pool's own swap gate: the only input to the broken-pool verdict.
        _call_key(pool, "getSwapEnabled()"): _word_uint(int(swap_enabled)),
        _call_key(TOKEN0, "decimals()"): _word_uint(token0_decimals),
        _call_key(TOKEN1, "decimals()"): _word_uint(18),
    }
    for factory in _BALANCER_WEIGHTED_FACTORIES:
        calls[_call_key(factory, "isPoolFromFactory(address)", _word_address(pool))] = None
    if omit is not None:
        del calls[omit]
    return {str(BLOCK): {"timestamp": 1_700_000_000, "calls": calls, "code": {}}}


def _bot(tmp_path: pathlib.Path, blocks: dict[str, dict]) -> Bot:
    """A forkless Bot whose single provider serves one recorded block."""
    return Bot(
        chain_id=1,
        provider=OfflineProvider(chain_id=1, blocks=blocks),
        database=str(tmp_path / "build.db"),
    )


# ---------------------------------------------------------------------------
# Hierarchy: one parent, three distinguishable subclasses.
# ---------------------------------------------------------------------------


def test_build_failure_classes_are_exported_ffi_types_under_one_parent() -> None:
    """Both new classes are the FFI pyclasses and ride the admission parent."""
    assert degenbot.exceptions.PoolBuildRpcError is PoolBuildRpcError
    assert degenbot.exceptions.PoolBuildDecodeError is PoolBuildDecodeError
    assert degenbot.exceptions.BuildFailureKind is BuildFailureKind
    for exc_type in (PoolBuildRpcError, PoolBuildDecodeError):
        assert issubclass(exc_type, PoolRegistrationError), exc_type
        # `PoolRegistrationError` roots at ValueError, so the broad
        # `except ValueError:` net in `build_paths` still catches these.
        assert issubclass(exc_type, ValueError), exc_type
    assert not issubclass(PoolBuildRpcError, PoolBuildDecodeError)
    assert not issubclass(PoolBuildDecodeError, PoolBuildRpcError)
    assert not issubclass(PoolBuildRpcError, SpecViolationError)
    assert not issubclass(PoolBuildDecodeError, SpecViolationError)


# ---------------------------------------------------------------------------
# Seam-triggered arms: the actual `Bot.build_pool` path.
# ---------------------------------------------------------------------------


def _assert_stamps_the_data_interface(exc: BaseException) -> None:
    """The seam stamps exactly the typed `kind` / `detail` data on the instance."""
    assert set(vars(exc)) == {"kind", "detail"}, sorted(vars(exc))


def test_transport_fault_raises_pool_build_rpc_error(tmp_path: pathlib.Path) -> None:
    """An unreachable read is the retryable class — classified by data, not prose."""
    bot = _bot(tmp_path, _blocks(omit=_call_key(POOL, "getSwapFeePercentage()")))

    with pytest.raises(PoolBuildRpcError) as exc_info:
        bot.build_pool(POOL, state_block=BLOCK)

    exc = exc_info.value
    assert type(exc) is PoolBuildRpcError
    _assert_stamps_the_data_interface(exc)
    assert exc.kind == BuildFailureKind.Rpc
    assert isinstance(exc.detail, str)
    assert "getSwapFeePercentage" not in exc.detail  # the selector is what surfaces
    assert str(exc) == exc.detail  # the reason is the whole final message
    assert not isinstance(exc, PoolBuildDecodeError)


def test_a_typo_variant_kind_refuses_at_the_construction_boundary(
    tmp_path: pathlib.Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A pre-existing typo DB kind names itself instead of building a generic V2.

    The classified variant collapses every unknown spelling into ONE value, so
    the descriptor's raw override is the only fact that can name what reached
    the boundary. The resolver and the descriptor are doubles here: what is
    under test is the boundary's refusal, not the identity ladder it feeds.
    """
    descriptor = PoolTypeDescriptor(
        family=PoolFamily.CONSTANT_PRODUCT,
        variant="aerodrom",
        kind="aerodrom_v2",
        factory=None,
    )
    bot = _bot(tmp_path, _blocks())
    monkeypatch.setattr(bot_module, "descriptor_for_identity", lambda _identity: descriptor)
    monkeypatch.setattr(
        bot,
        "_io",
        SimpleNamespace(
            resolve_pool_identity=lambda **_kwargs: SimpleNamespace(factory=None),
            get_block_number=lambda: BLOCK,
        ),
    )

    with pytest.raises(DegenbotValueError) as exc_info:
        bot.build_pool(POOL, state_block=BLOCK)

    message = exc_info.value.message or ""
    assert repr("aerodrom") in message
    assert repr("aerodrome") in message
    assert "near-miss" in message


def test_decode_fault_raises_pool_build_decode_error(tmp_path: pathlib.Path) -> None:
    """A read that answers an impossible value is the permanent class."""
    bot = _bot(tmp_path, _blocks(token0_decimals=20))

    with pytest.raises(PoolBuildDecodeError) as exc_info:
        bot.build_pool(POOL, state_block=BLOCK)

    exc = exc_info.value
    assert type(exc) is PoolBuildDecodeError
    _assert_stamps_the_data_interface(exc)
    assert exc.kind == BuildFailureKind.Decoding
    assert "has 20 decimals (> 18, unsupported)" in exc.detail, exc.detail
    assert str(exc) == exc.detail  # the reason is the whole final message
    assert not isinstance(exc, PoolBuildRpcError)


def test_spec_refusal_still_raises_spec_violation_error(tmp_path: pathlib.Path) -> None:
    """The spec arm keeps its class and names its reason as data."""
    bot = _bot(tmp_path, _blocks(pool=BROKEN_POOL, swap_enabled=False))

    with pytest.raises(SpecViolationError) as exc_info:
        bot.build_pool(BROKEN_POOL, state_block=BLOCK)

    exc = exc_info.value
    assert type(exc) is SpecViolationError
    _assert_stamps_the_data_interface(exc)
    assert exc.kind == BuildFailureKind.Spec
    assert exc.detail == "balancer broken pool"
    assert str(exc) == f"pool build refused: out of spec ({exc.detail})"
    assert not isinstance(exc, (PoolBuildRpcError, PoolBuildDecodeError))


@pytest.mark.parametrize(
    ("blocks", "pool", "expected_kind"),
    [
        (
            _blocks(omit=_call_key(POOL, "getSwapFeePercentage()")),
            POOL,
            BuildFailureKind.Rpc,
        ),
        (_blocks(token0_decimals=20), POOL, BuildFailureKind.Decoding),
        (
            _blocks(pool=BROKEN_POOL, swap_enabled=False),
            BROKEN_POOL,
            BuildFailureKind.Spec,
        ),
    ],
    ids=["transport", "decode", "spec"],
)
def test_one_except_covers_the_whole_build_taxonomy(
    tmp_path: pathlib.Path,
    blocks: dict[str, dict],
    pool: str,
    expected_kind: BuildFailureKind,
) -> None:
    """One `except PoolRegistrationError:` still catches every build refusal."""
    bot = _bot(tmp_path, blocks)

    with pytest.raises(PoolRegistrationError) as exc_info:
        bot.build_pool(pool, state_block=BLOCK)

    assert exc_info.value.kind == expected_kind
    assert isinstance(exc_info.value.detail, str)
