# The V4 PoolManager storage layout

The pinned slot math for a Uniswap V4 pool inside the `PoolManager` singleton. One table owns it (`degenbot_pools::state::{slot_layout, v4_storage_slots}`), and both directions — packing engine state into on-chain words, and decoding journalled/chain words back into typed state — call the same rows, so pack and decode cannot drift.

Cited from `degenbot-substrate::divergence_probe`, `degenbot-simulation`'s journal post-state extractors and swap capture, `degenbot-pools`' stale-state confirmation, and ADR-055 D3.

## The base slot

`_pools` is a mapping at the PoolManager's top-level slot **6**:

```text
poolId  = keccak256(abi.encode(poolKey))
poolKey = (currency0, currency1, fee, tickSpacing, hooks)
S_state = keccak256(abi.encode(poolId, uint256(6)))      # Pool.State base
```

`poolId` is the engine's `V4PoolIdentity.pool_id` (already-computed bytes). A V4 pool is identified by the `(PoolManager, poolId)` pair, never by an address-like pool handle.

## `Pool.State` fields

Every field is its own storage slot (v4-core `Pool.sol`):

| Offset | Field | Engine field |
|---:|---|---|
| +0 | `Slot0 slot0` (packed) | `sqrt_price_x96`, `tick`, `protocol_fee`, lp `fee` |
| +1 | `feeGrowthGlobal0X128` | NOT tracked (zero-filled) |
| +2 | `feeGrowthGlobal1X128` | NOT tracked (zero-filled) |
| +3 | `liquidity` (`uint128`) | `liquidity` |
| +4 | `ticks` mapping base | `tick_data` (gross + net) |
| +5 | `tickBitmap` mapping base | synthesized from `tick_data` keys |
| +6 | `positions` mapping | NOT tracked (not read by `swap`) |

Per-entry slots nest under the mapping bases the same way Solidity does:

```text
tick(tick)          = keccak256(abi.encode(int24  tick) . abi.encode(uint256(S_state + 4)))
tickBitmap(word)    = keccak256(abi.encode(int16  word) . abi.encode(uint256(S_state + 5)))
```

## `Slot0` bit layout

Least-significant-bit first, from v4-core `types/Slot0.sol`:

| Bits | Field |
|---|---|
| `[0..160)` | `uint160 sqrtPriceX96` (Q64.96) |
| `[160..184)` | `int24 tick` |
| `[184..208)` | `uint24 protocolFee` — low 12 bits `0→1`, high 12 bits `1→0` (matches the engine's `protocol_fee: u32` packing, `get_zero_for_one_fee | (get_one_for_zero_fee << 12)`) |
| `[208..232)` | `uint24 lpFee` |
| `[232..256)` | unused (24 bits) |

**`lpFee` is the swap's LP-fee source, and it is not the key's `fee` in general.** `Pool.swap` charges `calculateSwapFee(protocolFeeDir, lpFee)`, where `lpFee` is the `beforeSwap` hook's override when it returned one, else THIS word. `initialize` seeds the word from `key.fee`, and only a dynamic-fee pool's hook may move it (`updateDynamicLPFee` is hook-only and reverts unless `key.fee.isDynamicFee()`). So a static pool's word IS its key fee, and a dynamic pool's word is whatever its hook last set.

## What is NOT in this layout

The PoolManager's `locked` flag and the `CurrencyDelta` transient balances live in EIP-1153 transient storage (`TSTORE`/`TLOAD`), not in `Slot0` and not in `Pool.State`. The Tier-3b end-to-end oracle therefore handles the `unlock` entry and the transient seed itself; the slot encoders do not encode them, and `swap()` writes its own `CurrencyDelta` during settle, so nothing needs pre-seeding.

## Consumers

| Direction | Consumer |
|---|---|
| pack (typed → words) | the divergence probe's on-chain word encoders and the sim-anchor projection |
| decode (words → typed) | the journal post-state extractors and the swap-capture post-state |

Both call `degenbot_pools::state::slot_layout` / `v4_storage_slots`; a call site that re-derives a slot index is how layout drift returns (the fork-pool classification incident, where a pool read through canonical Uniswap indices misreads every field). Unknown poolIds NEVER fabricate state: an empty known set or a slot matching no known poolId stays `Unsupported`.

## Evidence that the layout is true

- **The protocol-fee row is pinned by a real pool.** A V4 pool with `PoolKey.fee = 3000` and `protocolFee = 0x001f41f4` (a 500-pip direction fee) charges `calculateSwapFee(500, 3000) = 3499` pips. The on-chain actual output is 25,885 base units; the lpFee-only prediction is 25,898. `v4_stale_state_confirmation` pins BOTH sides, so a regression that reads `key.fee` where the layout says `Slot0.lpFee` fails loudly instead of looking "almost right".
- **Storage reads are cited per test** using the derivation above (`cast storage` against a history node at a named block), so a reader can re-read the same words the test asserts.
- **V4 capture correctness** is proven byte-for-byte against onchain receipts (emitter = the PoolManager, post-swap `sqrtPriceX96`/`liquidity`/`tick`, and the `int128` amounts) across V2/V3/V4 families.

## Owner

- **Maintainer:** the `degenbot-pools` state owner (`slot_layout` / `v4_storage_slots` are the single source), with `degenbot-simulation` owning the decode-direction consumers.
- **Truth of the decisions:** ADR-055 D3 (V4 as a first-class pending-transaction substrate; the "layout nobody pinned" premise is revoked) and ADR-105 (block-anchored, event-sourced chain state).
- **Truth of the numbers:** the slot table in `v4_storage_slots.rs` and its round-trip tests. This page is the explanation, not a second table.
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
