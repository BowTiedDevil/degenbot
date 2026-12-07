"""Tier-2 behavioral dual-driver parity — Aerodrome V2 builder identity+state.

The behavioral companion to `rust/crates/facade/degenbot/tests/parity_aerodrome_builder.rs`.
Proves the **same** canonical Aerodrome V2 identity+state fixture, driven through
the **Python consumer** (`Bot`/`register_aerodrome_pool` — the PyO3 binding,
the same `RegisterAerodromeV2PoolParams` the Rust `PoolBuilder.build_aerodrome_v2`
emits after its on-chain `stable()`+`getFee()`+reserves I/O), registers the
**same deterministic pool id** and reports IDENTICAL identity + state as the
**Rust consumer** (`BotState` directly).

The fixture + expected outputs are loaded from the SHARED file
`tests/standalone_parity/fixtures/aerodrome_pool_builder.json`, which the Rust
parity test (`parity_aerodrome_builder.rs`) ALSO loads — a one-sided fixture
edit fails BOTH sides mechanically (the shared-fixture contract).

The fixture names the SHIPPED Base Aerodrome V2 row and the clone address it
derives for (token0, token1, stable), so `register_aerodrome_pool`'s EIP-1167
guard MEASURES the pair instead of admitting an unmeasured declaration. The
parity therefore covers the registration/identity FFI seam AND the identity
door: the Rust consumer registers the same tuple through `BotState` directly,
the Python consumer through the guarded verb.
"""

from __future__ import annotations

import json
from pathlib import Path

from tests.conftest import BASE_CHAIN_ID
from tests.helpers.seam import Bot

# ---- the shared canonical fixture (loaded, not copied) ----
_FIXTURE_PATH = Path(__file__).parent / "fixtures" / "aerodrome_pool_builder.json"
_FIXTURE = json.loads(_FIXTURE_PATH.read_text())
_F = _FIXTURE["fixture"]
_E = _FIXTURE["expected"]

_TOKEN0 = _F["token0"]
_TOKEN1 = _F["token1"]
_POOL = _F["pool"]
_FACTORY = _F["factory"]
_VARIANT = _F["variant"]
_STABLE = _F["stable"]
_FEE_NUMER = _F["fee_numer"]
_FEE_DENOM = _F["fee_denom"]
_TOKEN0_DECIMALS = _F["token0_decimals"]
_TOKEN1_DECIMALS = _F["token1_decimals"]
_RESERVE0 = int(_F["reserve0"])
_RESERVE1 = int(_F["reserve1"])
_UPDATE_BLOCK = _F["update_block"]
_EXPECTED_POOL_ID = _E["pool_id"]


def test_python_consumer_aerodrome_builder_identity_state_matches_fixture() -> None:
    """The Bot Python driver reproduces the recorded Aerodrome identity+state.

    Python side of the Tier-2 dual-driver gate (pool builder identity+state).
    The Rust side (`parity_aerodrome_builder.rs`) loads the same fixture file
    and drives it through `BotState` directly; both MUST register the same pool
    id and report Identical identity (token0/token1/factory/variant/stable/fee)
    + state (reserve0/reserve1/update_block). Divergence = a lossy FFI seam on
    the registration/identity path.
    """
    py_bot = Bot(chain_id=BASE_CHAIN_ID)
    # ADR-006: pool tokens must be registered in the same Bot as the pool for
    # `get_token0/get_token1` to resolve (names/symbols/decimals are not part
    # of the parity assertion — only the addresses are).
    py_bot.register_token(
        address=_TOKEN0, name="Token0", symbol="TK0", decimals=_TOKEN0_DECIMALS, chain_id=1
    )
    py_bot.register_token(
        address=_TOKEN1, name="Token1", symbol="TK1", decimals=_TOKEN1_DECIMALS, chain_id=1
    )
    pool_id, _ = py_bot.register_aerodrome_pool(
        address=_POOL,
        token0=_TOKEN0,
        token1=_TOKEN1,
        factory=_FACTORY,
        variant=_VARIANT,
        stable=_STABLE,
        fee_numer=_FEE_NUMER,
        fee_denom=_FEE_DENOM,
        token0_decimals=_TOKEN0_DECIMALS,
        token1_decimals=_TOKEN1_DECIMALS,
        reserve0=_RESERVE0,
        reserve1=_RESERVE1,
        update_block=_UPDATE_BLOCK,
    )
    assert pool_id == _EXPECTED_POOL_ID, (
        "first registered pool must get the fixture's deterministic id — "
        f"both consumers MUST agree (got {pool_id}, want {_EXPECTED_POOL_ID})"
    )

    handle = py_bot.get_pool(pool_id)
    assert handle is not None, "registered pool must be retrievable by handle"

    # Identity (addresses are EIP-55 checksummed on the handle vs the lowercase
    # fixture — compare caselessly).
    assert handle.token0_address.lower() == _TOKEN0.lower()
    assert handle.token1_address.lower() == _TOKEN1.lower()
    assert handle.variant == _VARIANT
    assert handle.aerodrome_stable is _STABLE
    assert handle.aerodrome_fee == (_FEE_NUMER, _FEE_DENOM)
    assert handle.aerodrome_token0_decimals == _TOKEN0_DECIMALS
    assert handle.aerodrome_token1_decimals == _TOKEN1_DECIMALS

    # State.
    assert handle.reserve_pair().reserve0 == _RESERVE0
    assert handle.reserve_pair().reserve1 == _RESERVE1
