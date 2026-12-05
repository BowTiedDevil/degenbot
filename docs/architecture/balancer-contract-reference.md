# Balancer V2 contract reference — the pinned sources the math leaf ports

`degenbot-math`'s Balancer leaf is a set of direct Solidity ports. This page records WHICH deployed libraries each port mirrors, the rounding generations that differ between them, and the frozen oracle that keeps the port honest. Cited from `rust/crates/foundation/degenbot-math/src/balancer/*`, `tests/oracle_crosscheck_balancer.rs`, and `scripts/oracles/generate_balancer_snapshot.py`.

## The pinned sources

| Vendored source | Package | Version | Ported to |
|---|---|---|---|
| `FixedPoint.sol` | `pkg/solidity-utils` | 4.0.0 | `degenbot_math::balancer::fixed_point` |
| `LogExpMath.sol` | `pkg/solidity-utils` | 4.0.0 | `degenbot_math::balancer::log_exp_math` |
| `WeightedMath.sol` | `pkg/pool-weighted` | 2.0.1 | `degenbot_math::balancer::weighted_math` |
| `StableMath.sol` | `pkg/pool-stable` | 0.1.0 | `degenbot_math::balancer::stable_math` |

The vendored tree lives under `tier3-oracle/lib/balancer-src/` (`solidity-utils/contracts/math/`, plus the vendored pool packages), so a port can always be re-read against the exact source it mirrors rather than against a website. The versions above are the pin: a re-vendor moves them, and the version line and this table move together.

## The variant axes

Two deployed generations round differently, and the differences are carried as separate oracle rows rather than averaged away:

| Axis | Values | Where it applies |
|---|---|---|
| `PowVersion` | `V1` — the general `LogExpMath.pow` path with its `MAX_POW_RELATIVE_ERROR` bound; `V2` — adds the `y == ONE / TWO / FOUR` fast paths | `pow_down`, `pow_up`, and every `WeightedMath` row |
| `round_up` | `True` / `False` | the `StableMath` invariant: `P_D` accumulation always rounds down; the deployed `P_D` accumulation may round either way |

`PowVersion` is a real on-chain distinction (the fast paths change the last digits for those exponents), not a performance switch. A caller never picks a variant by hand: the pool's own identity carries it.

## What the leaf may and may not do

- **No I/O, no pyo3, no tokio.** The leaf depends only on `alloy::primitives`, so a `cargo add degenbot` consumer can price a Balancer swap with no runtime at all.
- **Notation mirrors the Solidity.** Single-letter locals (`x`, `y`, `a`, `p_d`, `series_sum`) and index-based loops are deliberate: these are 1:1 ports, and renaming them would break the correspondence a reviewer checks. The lint allows in the module header exist for that reason, not as a convenience.
- **Errors mirror reverts.** An overflow check is the Solidity `require`, and it surfaces as `BalancerMathError` rather than a panic, so the `get_dy` layer can map it to a typed Python exception at the FFI seam.

## The frozen oracle

| Artifact | Home |
|---|---|
| Snapshot (parity ground truth) | `rust/crates/foundation/degenbot-math/tests/oracle_balancer_snapshot.txt` |
| Generator | `scripts/oracles/generate_balancer_snapshot.py` |
| Reference math (an independent Python port of the same Solidity) | `scripts/oracles/balancer_{fixed_point,log_exp_math,weighted_math,stable_math}_reference.py` |
| Replay | `rust/crates/foundation/degenbot-math/tests/oracle_crosscheck_balancer.rs` |

Row format, one record per line, LF-terminated, no blank lines:

```text
<tag> <args...> = <result>
<tag> <args...> = ERROR:<REASON>
```

Balance/weight vectors render as `[a,b]` (no spaces), the pow generation as `V1`/`V2`, signed results with a leading `-`. The reference imports nothing from the Rust leaf it checks, so a drifted port shows up as a diff instead of as a slow rot nobody notices.

```bash
just py python scripts/oracles/generate_balancer_snapshot.py           # write
just py python scripts/oracles/generate_balancer_snapshot.py --check   # compare byte-for-byte
```

`--out` writes a fresh body (default `target/oracle-regen/`); the committed snapshot is read-only ground truth. `--check` is what makes "the leaf moved" distinguishable from "the reference was never faithful". Regenerability and the retired-reference rule are ADR-092's: the Python reference is a test oracle with no production standing, not a driver module.

## Owner

- **Maintainer:** the `degenbot-math` Balancer leaf owner.
- **Truth of the pin:** `tier3-oracle/lib/balancer-src/` and the versions in this table.
- **Truth of the parity contract:** the snapshot + `oracle_crosscheck_balancer.rs` (frozen) and ADR-020's on-chain accuracy oracle (live bytecode, the complement to the frozen one). Decision record: ADR-092.
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
