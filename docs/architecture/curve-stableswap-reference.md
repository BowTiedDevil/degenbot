# Curve StableSwap contract reference — the pool versions and variant axes the leaf ports

`degenbot-math`'s Curve leaf is a set of direct Vyper ports plus the address→variant dispatch that decides which port a given pool needs. This page records the axes, where each lives, and the frozen oracle. Cited from `degenbot-math/src/curve/{stableswap,curve_dy_calculator}.rs`, `degenbot-pools/src/sim/curve_strategies.rs`, `tests/oracle_crosscheck_curve.rs`, and `scripts/oracles/generate_curve_snapshot.py`.

## The ported contract functions

The invariant solvers are 1:1 ports of the deployed Curve V1 `StableSwap` Vyper math: `get_D`, `get_y`, `get_y_D`, `newton_y`, `calc_withdraw_one_coin`, and the reduction coefficient. Arithmetic is EVM-exact integer math over `U256`; a Vyper `assert` on an index or safety bound, a checked-arithmetic overflow, and a 255-iteration non-convergence bail each surface as a `CurveMathError` value rather than a panic.

## The variant axes

Curve's pool versions disagree about details (an `A_PRECISION` divisor present or absent, which `D`/`D'` step, which `get_dy` shape, whether the fee applies before or after rate conversion). Each axis is an explicit enum, and each enum's discriminants are a shared contract with the Python `degenbot.curve.types` mirrors — 1-based, written out, so an insertion can never renumber a deployed pool's strategy.

| Axis | Members | Meaning |
|---|---|---|
| `DVariant` | `STANDARD`, `VARIANT_ALPHA`, `VARIANT_ALPHA_DP_ALPHA`, `VARIANT_DP_ALPHA`, `VARIANT_BETA_DP`, `VARIANT_GAMMA_DP` | which D-step / D'-step pair the pool's `_get_d` uses |
| `YVariant` | `STANDARD` (amp WITH the `A_PRECISION` divisor), `VARIANT_0`, `VARIANT_1` (amp WITHOUT it) | the `get_y` shape |
| `YDVariant` | `STANDARD`, `VARIANT_0` | the `get_y_D` shape |
| `SwapStyle` | `STANDARD`, `RATE_ADJUSTED`, `RAW_BALANCE`, `CRYPTO`, `LIVE_ADMIN`, `LIVE_ADMIN_DYNAMIC`, `LIVE_ADMIN_DYNAMIC_PRECISION`, `LIVE_ADMIN_ORACLE`, `NO_ONE_FEE_RATE`, `CYTOKEN`, `RATE_ADJUSTED_NO_ONE` | the `get_dy` computation path (which balances are read, where rates apply, whether the fee is static, off-peg dynamic, or oracle-supplied) |
| `MetapoolRateStyle` | `STANDARD`, `PRECISION_VP`, `REDEMPTION_VP` | how a metapool's base-pool rate is composed |
| `MetapoolUnderlyingStyle` | `STANDARD`, `REDEMPTION`, `PRECISION_VP` | how the underlying path treats the base-pool LP token |
| `LendingRateStyle` | `NONE`, `CTOKEN`, `YTOKEN`, `CYTOKEN`, `AETH`, `RETH`, `ORACLE` | how a lending pool's coin rate accrues |

`SwapStyle` selects a calculator, not a branch inside one: `StandardDyCalculator`, `LiveAdminDynamicDyCalculator`, `CryptoDyCalculator`, the two metapool calculators (`MetapoolDyCalculator`, `MetapoolUnderlyingDyCalculator`), and the dynamic-fee helper are separate ports over one pre-resolved `DyCalculationInputs` snapshot. Rates and per-coin precisions arrive RESOLVED: the contract reads them from its own storage, which is I/O the caller owns, so the leaf stays pure. The only external surface a calc path touches is the base pool, expressed as the sync `CurveBasePoolPort` trait (the Rust twin of the Python `BasePoolPort` protocol) — the bot's `CurvePoolsState` implements it and tests use a canned stub.

## Address → variant resolution

`degenbot-pools::sim::curve_strategies` owns the address→strategy dispatch as pure-Rust static maps producing the typed discriminants at construction. Two properties matter and are stated where the maps live:

- the dispatch **transliterates** the Python address-based classification without re-verifying each address against on-chain source (the Python provenance warning is preserved rather than silently dropped);
- an unlisted address falls through to the `STANDARD`/`NONE` defaults, which is why a pool's address classification is frozen at registration and never re-resolved.

No in-repo capture or golden verifies per-address table membership today; the
table's correctness is inherited from the Python classification. Establishing
that provenance requires an external on-chain/captured sweep per pool and is
recorded as the legitimate external boundary of this module, not fabricated
data.

## The frozen oracle

| Artifact | Home |
|---|---|
| Snapshot | `rust/crates/foundation/degenbot-math/tests/oracle_curve_snapshot.txt` |
| Generator | `scripts/oracles/generate_curve_snapshot.py` |
| Reference math (independent Python port of the same Vyper) | `scripts/oracles/curve_stableswap_reference.py` |
| Replay | `rust/crates/foundation/degenbot-math/tests/oracle_crosscheck_curve.rs` |

Row format is the same as the Balancer snapshot (`<tag> <args...> = <result>`, or `= ERROR:<REASON>`), with balance vectors as `[a,b,c]` and variant enums as their 1-based `u8` discriminants:

```bash
just py python scripts/oracles/generate_curve_snapshot.py           # write
just py python scripts/oracles/generate_curve_snapshot.py --check   # compare byte-for-byte
```

`--out` writes a fresh body (default `target/oracle-regen/`); the committed snapshot is read-only ground truth (ADR-092).

## Where the Python and Rust surfaces meet

`src/degenbot/curve/types.py` mirrors the Rust enums member-for-member, and `tests/curve/test_curve_discriminant_mirror.py` pins every member: a discriminant is a contract shared with the core, not a local choice, so it is tested rather than trusted.

## Documented legitimate external items

- **Address → strategy provenance:** the address tables in
  `degenbot-pools::sim::curve_strategies` are an unverified transliteration of
  the Python classification; verifying each entry needs external on-chain
  source/captured provenance not vendored in-repo.
- **`fee_gamma == 0` reduction guard:** both `stableswap_reduction_coefficient`
  implementations skip the division when `fee_gamma == 0`, returning raw `K`.
  Settling whether the deployed Vyper contract divides unconditionally needs an
  external Vyper source diff; the frozen oracle
  (`reduction [300000000000000000000,500000000000000000000,400000000000000000000] 0 3 =
  937500000000000000`) currently pins the guard, so it is retained as a
  documented external item pending that diff.

## Owner

- **Maintainer:** the `degenbot-math` Curve leaf owner (the ports) with the `degenbot-pools` owner for the address→strategy maps.
- **Truth of the variants:** the Rust enums in `degenbot-math/src/curve/` and the Python mirrors; the tables above are their reviewable summary.
- **Truth of the parity contract:** the frozen snapshot + `oracle_crosscheck_curve.rs`, and ADR-020's live-bytecode oracle. Decision record: ADR-092.
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
