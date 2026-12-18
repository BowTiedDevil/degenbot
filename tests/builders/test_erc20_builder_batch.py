"""Erc20Builder.build_many rides the core's batch construction entry.

`build_many` is the batch call shape over the SAME per-token core `build`
uses (`Bot.build_erc20_tokens` -> `build_erc20_metadata_batch`): one result
per input address, in input order, each token's DB-first / fallback /
write-back / registration completing independently. The Python-side batch
DB/network/fallback/registration choreography is retired onto those core
entries (ADR-023 A6).

"""

from __future__ import annotations

import json

import pytest

from degenbot.builders.erc20_builder import Erc20Builder
from degenbot.checksum_cache import get_checksum_address
from degenbot.crypto import function_selector
from degenbot.exceptions import DegenbotValueError
from degenbot.registry import TokenRegistry
from tests.helpers.seam import AlloyProvider as RustAlloyProvider
from tests.helpers.seam import Bot

TOKEN_A = "0x00000000000000000000000000000000000000A1"  # ruff: ignore[hardcoded-password-string] -- an on-chain address constant, not a credential
TOKEN_B = "0x00000000000000000000000000000000000000B1"  # ruff: ignore[hardcoded-password-string] -- an on-chain address constant, not a credential


def _abi_string(value: str) -> str:
    """ABI-encode a top-level `string` return as a no-0x hex string."""
    size = len(value)
    return (
        (32).to_bytes(32, "big")
        + size.to_bytes(32, "big")
        + value.encode()
        + b"\0" * ((32 - (size % 32)) % 32)
    ).hex()


def _abi_uint(value: int) -> str:
    """ABI-encode a single `uint256` return as a no-0x hex string."""
    return value.to_bytes(32, "big").hex()


def _selector_key(address: str, signature: str) -> str:
    """The offline call-map key `0x<addr>:0x<selector>`."""
    addr = address.lower().removeprefix("0x")
    return f"0x{addr}:0x{function_selector(signature).hex()}"


def _metadata_calls(address: str, name: str, symbol: str, decimals: int) -> dict[str, str]:
    """The three canonical metadata reads keyed by `0x<addr>:0x<selector>`."""
    return {
        _selector_key(address, "name()"): _abi_string(name),
        _selector_key(address, "symbol()"): _abi_string(symbol),
        _selector_key(address, "decimals()"): _abi_uint(decimals),
    }


def _reverting_metadata_calls(address: str) -> dict[str, None]:
    """Recorded reverts for a token's three metadata getters and fallback spellings."""
    return {
        _selector_key(address, "name()"): None,
        _selector_key(address, "NAME()"): None,
        _selector_key(address, "symbol()"): None,
        _selector_key(address, "SYMBOL()"): None,
        _selector_key(address, "decimals()"): None,
        _selector_key(address, "DECIMALS()"): None,
    }


def _offline(code: dict[str, str], calls: dict[str, str | None]) -> RustAlloyProvider:
    return RustAlloyProvider.offline_from_json_string(
        json.dumps({
            "chain_id": 1,
            "block_number": 100,
            "timestamp": 1_700_000_000,
            "calls": calls,
            "code": code,
        })
    )


def test_build_many_resolves_each_token_in_order() -> None:
    """Two registry-missing tokens resolve through one core batch call, in order."""
    py_bot = Bot(chain_id=1)
    provider = _offline(
        code={TOKEN_A.lower(): "6080", TOKEN_B.lower(): "6080"},
        calls={
            **_metadata_calls(TOKEN_A, "Alpha", "ALPHA", 18),
            **_metadata_calls(TOKEN_B, "Beta", "BETA", 6),
        },
    )
    py_bot.attach_construction_io(provider, None)
    tokens = TokenRegistry(py_bot=py_bot)
    erc20 = Erc20Builder(default_chain_id=1, tokens=tokens, py_bot=py_bot)

    t_a, t_b = erc20.build_many([TOKEN_A, TOKEN_B], chain_id=1, silent=True)

    assert t_a.address == get_checksum_address(TOKEN_A)
    assert t_b.address == get_checksum_address(TOKEN_B)
    assert (t_a.name, t_b.name) == ("Alpha", "Beta")
    assert (t_a.symbol, t_b.symbol) == ("ALPHA", "BETA")
    assert (t_a.decimals, t_b.decimals) == (18, 6)
    # Registration is per token and complete before the call returns.
    assert py_bot.get_token(TOKEN_A) is not None
    assert py_bot.get_token(TOKEN_B) is not None


def test_build_many_refuses_a_token_whose_decimals_read_fails() -> None:
    """An unanswered `decimals()` is a REFUSAL, not a plausibly-registered 18.

    `decimals` is the scale factor a pool's amounts are converted with, so a
    failed read has no truthful stand-in: registering "the usual 18" would make
    it indistinguishable from a real 18-decimal measurement for every later
    reader. The token is refused and never reaches the Rust registry of record.
    """
    py_bot = Bot(chain_id=1)
    provider = _offline(
        code={TOKEN_A.lower(): "6080"},
        calls={
            **_metadata_calls(TOKEN_A, "Alpha", "ALPHA", 18),
            _selector_key(TOKEN_A, "decimals()"): None,
            _selector_key(TOKEN_A, "DECIMALS()"): None,
        },
    )
    py_bot.attach_construction_io(provider, None)
    tokens = TokenRegistry(py_bot=py_bot)
    erc20 = Erc20Builder(default_chain_id=1, tokens=tokens, py_bot=py_bot)

    with pytest.raises(DegenbotValueError, match="decimals"):
        erc20.build_many([TOKEN_A], chain_id=1, silent=True)

    assert py_bot.get_token(TOKEN_A) is None


def test_build_many_isolates_a_broken_token() -> None:
    """One unbuildable token is a failure of that entry alone — no all-or-nothing.

    The token that resolved stays registered when the batch surfaces the
    failure.
    """
    py_bot = Bot(chain_id=1)
    provider = _offline(
        code={TOKEN_A.lower(): "6080"},
        calls={
            **_metadata_calls(TOKEN_A, "Alpha", "ALPHA", 18),
            **_reverting_metadata_calls(TOKEN_B),
        },
    )
    py_bot.attach_construction_io(provider, None)
    tokens = TokenRegistry(py_bot=py_bot)
    erc20 = Erc20Builder(default_chain_id=1, tokens=tokens, py_bot=py_bot)

    with pytest.raises(DegenbotValueError, match=TOKEN_B):
        erc20.build_many([TOKEN_A, TOKEN_B], chain_id=1, silent=True)

    assert py_bot.get_token(TOKEN_A) is not None
    assert py_bot.get_token(TOKEN_B) is None


def test_build_many_duplicates_get_or_create() -> None:
    """A repeated address resolves to one canonical token, twice in order."""
    py_bot = Bot(chain_id=1)
    provider = _offline(
        code={TOKEN_A.lower(): "6080"},
        calls=_metadata_calls(TOKEN_A, "Alpha", "ALPHA", 18),
    )
    py_bot.attach_construction_io(provider, None)
    tokens = TokenRegistry(py_bot=py_bot)
    erc20 = Erc20Builder(default_chain_id=1, tokens=tokens, py_bot=py_bot)

    first, second = erc20.build_many([TOKEN_A, TOKEN_A], chain_id=1, silent=True)

    assert first is second


def test_build_many_refuses_raw_native_sentinels() -> None:
    """A raw sentinel is not a token contract address — loud, before any I/O."""
    py_bot = Bot(chain_id=1)
    tokens = TokenRegistry(py_bot=py_bot)
    erc20 = Erc20Builder(default_chain_id=1, tokens=tokens, py_bot=py_bot)

    for sentinel in ("0x0000000000000000000000000000000000000000", "0x" + "Ee" * 20):
        with pytest.raises(DegenbotValueError, match="native-asset sentinel"):
            erc20.build_many([sentinel], chain_id=1, silent=True)
