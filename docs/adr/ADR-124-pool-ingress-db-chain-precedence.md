# ADR-124 — Pool ingress stages tick maps with one Db → Chain precedence

- Status: **accepted (implemented)**
- Decides: tick-map staging has one home and one `Db → Chain` precedence; the historical staging splits are retired
- Related: [ADR-061](ADR-061-pool-ingress-plane-capability.md) (pool ingress plane), [ADR-122](ADR-122-planning-workspace-explicit-state-admission.md) (workspace admission), [ADR-004](ADR-004-cl-tickmap-typed-boundary.md) (typed tick-map boundary)

## Context

Before this module the tree carried four V3 tick-map staging implementations with two precedence semantics: the settlement registration arms (`tick_assembly` / `pool_builder`) staged `Db → Chain`, while the backrun cold-hop ladder and the touched-anchor window merge staged Chain-only with a current-word ± 1 clamp. A wide/full-range depositor (the live feed's dominant anchor family) then entered the frame sandbox with an empty or one-sided map, and every anchored chain rejected `sequence_unavailable` — the pool entered state through a different module than the one whose data the resolver needed.

## Decision

`PoolIngress::admit` is the single home for pool-state admission into a planning workspace. A concentrated-liquidity request stages the tick map with `Db → Chain` precedence, reads chain scalars when asked, merges a replayed overlay when present, samples the staged map under the caller's stance, and registers. The Db arm is `TickMapDb::fetch_liquidity_map`; the Chain arm is the sparse single-word bootstrap in `tick_assembly`. Callers never read tick words themselves, and the family × origin verb matrix does not exist. Db and Chain read failures propagate loudly rather than degrading to a solver-unsafe sparse state.
