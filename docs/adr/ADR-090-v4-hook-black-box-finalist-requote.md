# ADR-090: V4 hooked pools — the black-box finalist re-quote tier

## Status

Accepted (2026-11-02).

## Context

A quarter of all V4 liquidity is invisible to the solver. The live DB census
(182,733 V4 pools): 46,528 pools carry hooks (25.5%), of which **44,344 pools
across 10,628 distinct hooks** are amount-modifying (`AMOUNT_MODIFYING_HOOK_MASK
= 0xCC` — beforeSwap/afterSwap and their return-delta bits, per ADR-037). Since
ADR-037 these pools are admitted at registration with `Caveats::HOOKED_POOL` but
**excluded from solving at hop projection**: the white-box concentrated-liquidity
math cannot price an arbitrary hook's amount deltas, so the search tier never
generates a candidate through them.

Two established facts shape the remedy:

1. **The blindness is only in the search tier.** The dispatch pipeline is
   search (white-box ranking) → finalists → EVM verification frame → dispatch.
   The verification frame already executes the real PoolManager and hook
   contracts, so it is hook-exact today. What is missing is that search never
   proposes hooked candidates.
2. **Exact black-box quoting is already built and measured.** The evm2 pilot
   (ADR-089) executes real contracts with 0-wei parity against white-box on
   unhooked V2/V3/V4 legs at ~72µs/path warm (JIT, AOT store). The per-anchor
   prefetch (`sim/prefetch.rs`) reads a path's guaranteed slots in one RPC
   batch; the access-list capture (`sim/capture/access_list_slots.rs`) learns
   the slots a frame actually touched.

The correctness subtlety: a hook's internal state changes through arbitrary
storage writes invisible to the event stream, so hook state can never be
event-maintained the way pool state is. The tier's answer: cache the learned
slot *set* per hook, but read the slot *values* fresh from the node at the
solve's anchor on every quote — values are never cached across anchors.

**F2 search-tier hook charges (census).** The hook-fee census that motivated the
recorded per-direction charge: for hook-carried (dynamic or amount-modifying)
pools a naive fee-0 search overestimated by 1.0–1.5% for 44.7% of the
population and 0–42% across the long tail, against arb edges of a few bps; 44%
of the census's pool-direction walks refused outright; the biggest hook
family's pools recorded 149.22 bps across all ten sampled pools; and 330 pools
in the census database were genuine hookless zero-fee pools, where fee 0 is
the truth. The durable contract is that an unmeasured hook-carried charge is
`HookFeeUnmeasured`, never fee 0.

## Decision

**The hybrid (Option C): approximate search, exact finalist re-quote.**

1. **Admission.** Hop projection stops excluding amount-modifying hooked V4
   pools. Search ranks their candidates by standard concentrated-liquidity
   math — an approximation that ignores the hook's deltas, which is exactly
   the mis-pricing `Caveats::HOOKED_POOL` already signals.
2. **The finalist re-quote.** Before a candidate enters the EVM verification
   frame, any leg through an amount-modifying hooked pool is re-quoted
   black-box: the real PoolManager and hook contracts execute under evm2 at
   the solve's anchor block (Quoter pattern — execute-then-revert), and the
   candidate's expected output is replaced with the exact figure. The
   canonical Quoter runtime runs at a neutral scratch address, because a hook
   can special-case the canonical Quoter address and behave differently for
   the executor. Candidates whose exact quote no longer clears the bar die
   here instead of wasting a verification slot. A reverted quote rejects the
   candidate; an unavailable quoting capability does not fabricate an exact
   figure or authorize approximate execution.
3. **Hook state freshness.** The first black-box quote for a hook captures
   its touched-slot set (the access-list capture); the set persists keyed by
   hook (and spec) so steady-state re-quotes join the one-batch prefetch.
   Values come from the node at the anchor, every time.
4. **Caveat and execution semantics.** `Caveats::HOOKED_POOL` remains on the
   search-tier approximation and on any path whose hooked legs were *not*
   black-box re-quoted (tier unavailable, hook not yet learned). A finalist
   whose hooked legs were all re-quoted at the anchor carries an exact quote;
   the caveat no longer applies to the quote (settlement risk is the
   verification frame's domain, unchanged). Execution requires every hooked
   leg to carry an exact, sender-honest quote. Approximate, unavailable,
   refused, and cold-start-empty plans are search-only and cannot enter the
   verification frame or delivery.

Rejected alternatives: admission-only (A — ranking distortion wastes finalist
slots on hook-fee paths and misses hook-discount alpha), black-box in the
search fan-out (B — 72µs × candidate volume, mostly spent on candidates that
never final). The residual cost of C is missed alpha from approximately-ranked
hooked candidates that never reach the final — inherent to any
approximate-ranking scheme, bounded by the search breadth, and the bot's other
candidates still compete.

## Consequences

- ~24% of V4 liquidity becomes eligible for exact quoting (44,344 pools at
  the census date). Sender-dependent, reverting, or otherwise non-executable
  directions are rejected rather than admitted under a canonical-Quoter
  illusion.
- The tier is the first production use of the ADR-089 fidelity machinery and
  creates the seam the dynamic-fee unlock (~489k path-facing pools, rejected
  at registration today) plugs into as a later phase: `beforeSwap`-computed
  fees are exact by construction under black-box execution, but admission
  requires the registration path to stop refusing `DynamicFee` — a separate
  decision, not made here.
- Cost is bounded by finalist volume: one black-box leg quote (~72µs warm at
  the pilot measurement) per hooked leg per finalist, plus a one-batch
  prefetch per anchor. Measured (H4): 1,000 re-quotes over the census's 42
  quotable hooked pools at one archive anchor give p50 71µs / p95 168µs /
  p99 232µs with **zero** RPC reads per quote once the anchor's storage is
  in the memo, and p50 3.6ms / p95 8.4ms (~17 serial reads per leg) without
  it. The memo is what the "~72µs warm" figure rests on, so the re-quote
  joined it: an anchor's reads — its inline sims' and its earlier re-quotes' —
  now serve every later leg quote at that block, and the frame's null caller
  is seeded rather than fetched. The residual cold tail is one hook's first
  re-quote per anchor: p50 ~4.4ms / p95 ~7.8ms, its own ~4–32 slot reads.
- The tier's contracts are not in the durable AOT store, and H4 measured the
  cost of that as ~60µs per re-quote (p95 233µs interpreted vs 168µs AOT;
  p50 129µs vs 71µs), with no compile stall either way — the JIT defers a miss
  to the interpreter in worker-pool mode. So no boot-time prep was wired for
  them and the store stays the executor's; prep cost for reference: PoolManager
  0.7s + V4 Quoter 0.2s, and 0.05–0.9s per hook.
- A batch quoter is not demanded: with the memo the per-leg cost is 71µs p50,
  of which frame execution is ≤~42µs (the per-anchor scrub floor), so folding
  N legs into one frame would save at most that — it would not touch the
  storage term that dominated before the memo.

## Chunks

- **H1** — the black-box V4 leg primitive: `(pool_manager, pool_key,
  zero_for_one, amount_in, anchor)` → exact `amount_out` via evm2 execution
  of the real PoolManager through the Quoter pattern. Parity-tested against
  the on-chain V4 Quoter at the anchor for a census of real hooked pools
  (top hooks by pool count plus a long-tail sample).
- **H2** — hook slot learning: per-hook touched-slot capture → persistent
  prefetch facts; cold-start pays serial RPC fallback once per hook.
- **H3** — search/finalist integration: hop-projection admission, the
  finalist re-quote, the caveat semantics above.
- **H4** — performance: AOT coverage for PoolManager and the top hooks,
  re-quote p95 measured at production finalist rates, batch quoting only if
  the measurement demands it.
