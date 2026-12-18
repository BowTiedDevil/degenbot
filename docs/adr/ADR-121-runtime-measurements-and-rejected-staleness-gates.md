# ADR-121: Runtime measurements, rejected gates, and adoption verdicts

**Status: accepted (measurement record).** Records the soak and live-run
measurements moved out of `allocator_ctrl.rs`, `solve_cycle/resolve.rs`,
`swap_event.rs`, `v4_hook_fee.rs`, `retry_policy.rs`, and
`divergence_probe.rs`; the code keeps only the durable rule.

## Context

Several runtime decisions rested on measurements and spike verdicts recorded
only in comments next to the code. Per `docs/comments.md`, measurements and
decision rationale live in `docs/adr/`; the source keeps the present-tense
invariant.

## Measurements

### mimalloc purge delay (`allocator_ctrl.rs`)

On a 12s-cadence chain the mimalloc default purge delay (~10ms) discarded freed
pages between blocks and re-faulted them at the next burst: every block's
transient working set (~194 MiB average, worst ~670 MiB) produced
**49,612 ± 39,893 minor faults per block**, paid at burst start — the worst
moment for solve-phase p95.

The `madv-free` matrix arm (`MI_OPTION_PURGE_DECOMMITS` set to 0, lazy
`MADV_FREE` reclaim instead of `MADV_DONTNEED`) measured **5,598 faults/block
vs 49,612** at default, with the best `on_drain` p95 of all arms and an RSS
delta that stays fully reclaimable. The T3 matrix arm measured **-89 percent
refault churn**.

Decision: a purge delay on the order of a few block intervals keeps the working
set resident across blocks while still self-correcting — retention stays bounded
by the actual working set, not scaled by arena count (no glibc-style arena
ratchet).

### solve-time freshness gates (`solve_cycle/resolve.rs`)

A per-path `update_block`-MIX freshness gate was attempted and reverted: it
deferred every legitimate single-pool-update arb (Sync pool A, solve against a
stable reference pool B at an older `update_block`). A zero-tolerance
`update_block` check cannot distinguish "this pool had no block-N event"
(normal) from "this pool is genuinely far behind" (missed swap events), so its
false-positive rate is catastrophic.

A bounded-window gate deferred a whole path on any co-hop trailing >10 blocks;
because `update_block` is a last-activity clock, a quiet-but-current pool was
falsely deferred (**3,550 proved live**).

Decision: no solve-time staleness gate. `deferred_paths` is reserved for the
genuinely illegitimate future-price case; genuine chain/solver divergence is
left to the ADR-021 verifier, which fatal-aborts loudly.

### V4 swap capture correctness and reverted-frame over-capture (`swap_event.rs`)

A `swap_capture_correctness` mainnet probe verified captured V4 swaps
(emitter = the PoolManager address, the post-swap
`sqrtPriceX96`/`liquidity`/`tick`, and the `int128` amounts) byte-match the
onchain receipt across V2/V3/V4 families.

`log_full` fires per LOG opcode BEFORE the enclosing frame's revert resolves,
so a swap emitted in a reverting sub-call (common in V4's unlock/settle/take
callback flow and router revert-retry) was over-captured versus the committed
receipt. The `FrameStack` open/stage/close protocol now drops reverted-frame
swaps from the committed sink; `log_full_count` still counts every hook firing
so parity tests of the hook stay green.

### V4 hook-fee census (`v4_hook_fee.rs`)

The dynamic-fee census measured the hook-carried pool population and validated
the `implied_pips` derivation against static-fee controls:

- The census population was 32,358 pools; every pool in it has
  `hooks & 0xCC != 0`. The 330 hookless zero-fee pools are priced by their key
  fee and are not hook-carried.
- 44% of the census's pool-direction walks were refused outright by the chain.
- Searching an unmeasured direction at fee 0 systematically overestimates by
  1.0–1.5% for the four most-populous hooks (44.7% of the population) and by
  0–42% across the long tail.
- Five anchors over a 3,612-second hour (one pool per top hook, both
  directions) read flat to the hundredth of a bip: 5 of 5 series flat, 0/5
  moved. Hence `HOOK_FEE_REFRESH_BLOCKS = 7_200`; a record is superseded on a
  disagreeing measurement (`agrees`) or past the refresh horizon (`is_due`).

### Retry-layer adoption verdicts (`retry_policy.rs`)

- **alloy 2.4.2 `transports::layers::RetryBackoffLayer` rejected**: it only
  `trace!`s retries (no leveled records, no provider `{context}` labels), has
  no per-attempt deadline knob, its `initial_backoff` is a fixed base that is
  explicitly "not an exponential base", exhaustion collapses typed errors into a
  `custom_str`, and it is replay-unsafe for the non-idempotent
  `eth_sendRawTransaction` path. Do not re-litigate without alloy API changes
  (per-attempt observer hooks, policy flexibility, error-preserving exhaustion).
- **`backoff` crate NOT adopted**: not a workspace dependency; its error wrapper
  would collapse typed `ProviderError`s; its jitter is a multiplicative
  `randomization_factor` rather than the additive tenacity-style jitter this
  policy uses (adopting it would change the curves); and it cannot wrap the
  per-call `tokio::time::timeout`.

### PancakeSwap V3 canonical-slot divergence (`divergence_probe.rs`)

Probing pool `0x1ac1A8FE` with the canonical Uniswap liquidity slot 4 (observed
at 19:03 in the live soak) fabricated a `[sim-divergence]`: the PancakeSwap V3
fork layout has a two-word `slot0`, liquidity at slot 5, and the ticks base at
6. The family-aware row table now decides the layout, so canonical indices
return `None` for a PancakeSwap V3 pool and a test pins it.
