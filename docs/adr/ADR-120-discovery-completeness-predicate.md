# ADR-120 — Discovery completeness is a two-sided predicate

- Status: **accepted (implemented; live Base V4 registry run completed with 0 pending pools and the property matrix binding P1–P4); amended 2026-12-15 to bind the durable scan frontier and target-scoped UntilTarget completeness (ADR-119 amendment U4/U9); amended 2026-12-16: v24 implements `exchange_discovery_state` (durable frontier + genesis claim), chain-qualified doors, claim-only classification, and target-scoped UntilTarget**
- Decided: during `ITMPEG` boundary 6
- Supersedes: nothing
- Related: [ADR-119](ADR-119-moving-pin-pool-synchronization.md) (the coordinator this predicate governs), [ADR-073](ADR-073-central-dispatch-census.md) (the census whose scan is broader than its rule)

## Context

Boundary 6 routed all three pool families through one coordinator entry point. That entry must decide, per run, whether discovery was **complete** — whether the pools in the store are the pools the chain has.

Across six review rounds the same defect class recurred, and — this is the part worth recording — it recurred **in both directions**:

| Direction | Symptom | Rounds |
|---|---|---|
| too eager | the run reports `Complete` with unscanned history | `a1`–`a4` |
| too strict | the run reports `DiscoveryIncomplete` **forever** | `a5` |

Each round found one instance at a different boundary: an empty live set, a creation outside the lookback window, an unavailable range, a creation at genesis, a partially discovered candidate set, and then a `reported` count taken before its scope filter. Every one was patched. The oscillation between the two directions is the tell: **the predicate was being fixed by shape, not stated as a property.**

## Decision

Discovery completeness is a **two-sided predicate**, named and falsifiable. Both sides are the acceptance target — not the code shape that happens to implement them.

Let `outstanding = reported − view.total()`, where `reported` is the factory's candidate count **scoped to this exchange and family**, and `view.total()` is the number of reconciled rows.

- **P1 (safety — never eager):** a run never reports `Complete` while `outstanding > 0`.
- **P2 (liveness — never strict):** `Complete` is reachable when `outstanding == 0`.

Two supporting invariants make P1 and P2 decidable:

- **P3 (scope):** `reported` counts only addresses in **this exchange's own scope**. A factory shared with another exchange may neither inflate nor deflate this exchange's count.
- **P4 (overshoot):** `reconciliation_overshoot` — `view.total() − reported` — is zero whenever the store holds no row outside the census. A non-zero value is **recorded**, never silently reconciled.

### Why both sides

A one-sided predicate is the failure mode this ADR exists to prevent. Safety alone is satisfied by a rule that always refuses; liveness alone by a rule that always accepts. Six rounds of evidence say a completeness rule stated in one direction will be fixed toward the other and call itself done.

P2 is not a nicety: a run that can never complete blocks the operator's only signal that the store is caught up. **A rule that never completes is as wrong as one that always does.**

### What binds each property

Each property is to be bound to tests over **all three families** (V2, V3, V4) and **all scope cases**, so a new family or a new scope case cannot silently open a hole:

- **P1** × { empty registry, creation outside the window, unavailable range, creation at genesis, partial discovery, shared factory, row-less candidate }
- **P2** × { fully reconciled set, genuinely empty factory, shared factory with both exchanges reconciled }

Written as a property matrix — parameterised over family and scope case — rather than a list of hand-written cases a future variant can be forgotten from.

## Consequences

- The predicate, not the implementation shape, is what a reviewer falsifies. A refactor that preserves P1–P4 is safe; one that does not is a regression regardless of how correct it looks.
- A new pool family must appear in the property matrix before it can claim completeness. That is the cost of P1/P2 being family-uniform.
- Scope must be computable **per address**, not as a raw factory total. A raw total is undecidable against a shared factory: it cannot say whose candidate an address is.
- A consistency contradiction becomes visible rather than absorbed. `saturating_sub` hides overshoot; recording it does not.
- The cells no test can close are named here, not implied by a test list: the three `SilentlyTruncatedRange` cells (limit 1, once per family) and the five V4 factory-scoped cells (limit 4 — `P1`/`SharedFactory`, `P1`/`RowLessCandidate`, `P2`/`SharedFactoryBothReconciled`, `P3`/`SharedFactory`, `P3`/`SharedFactoryBothReconciled`). The matrix fails if a cell is marked `permanent` without a limit stated here to match it.

## Amendment (2026-12-15) — durable scan frontier and target-scoped completeness

The predicate P1–P4 is unchanged. The unified pool-sync contract in
[ADR-119](ADR-119-moving-pin-pool-synchronization.md)'s 2026-12-15 amendment
binds how it is evaluated:

- **Durable scan frontier.** Discovery completeness is evaluated against one
durable, canonical-hash-bearing per-exchange scan frontier
`(scanned_block, scanned_hash, scanned_origin)` in `exchange_discovery_state`,
not a process-local scan receipt. The table also holds the independent
historical start-of-history claim `covered_from_genesis`; the frontier is
separate from per-pool coverage and is never a liquidity completeness stamp.
A frontier rewind/reorg is accepted only after canonical verification and
classifies affected pools per pool.
- **Target-scoped `UntilTarget`.** One-shot completion considers only pools
discovered at or before the resolved target. Post-target creations remain
durable pending work for the next invocation/follow and are reported truthfully;
they must not block `UntilTarget` indefinitely. `Forever` is the policy that
absorbs continuous new pools.
- **Unchanged limits.** Known limits 1–5 below still apply, including the lack
of factory enumeration for V4 and canonical V3 factories and the undetectable
withheld `Initialize`; the durable frontier records what was scanned, not proof
about what the chain withheld.

At v24 this amendment is implemented; the boundary-14 process-local receipt /
legacy exchange-marker split is retired. `exchanges` is configuration only
(`id, chain_id, name, active, factory, deployer`); `discovered_from_genesis` and
`exchange_scan_frontiers` are replaced by one row per exchange in
`exchange_discovery_state(exchange_id PRIMARY KEY, covered_from_genesis DEFAULT
0, scanned_block, scanned_hash, scanned_origin)`.

The two facts are independent and written by column-preserving upserts: the
frontier writer inserts an absent row with `covered_from_genesis=0` and the
scanned triple and on conflict updates only the scanned triple; the claim
writer inserts/updates only `covered_from_genesis=1` and preserves the scanned
triple. Every read and write door is chain-qualified against `exchanges(chain_id, id)`
in the same transaction: a wrong-chain or absent exchange returns typed
`DbError::MissingRow`, writes nothing, and is never classified as `never_scanned`
or genesis.

Absent row means never scanned. A present row with `covered_from_genesis=1` and
a NULL scanned triple is the valid positive claim-only state: `exchange_sync_status`
exposes `discovery_state_present=1`, `discovery_from_genesis=1`,
`discovery_scanned=0` with NULL scanned fields, and `degenbot pool status` /
`degenbot database status` classify it as `claim_only` and render
`from genesis: yes; scan frontier unavailable (claim retained)` — never `never scanned`.
`frontier_unavailable` defensively preserves a present row with
`covered_from_genesis=0` and a NULL triple; `scanned` names a non-null triple.
Target-scoped `UntilTarget` is implemented: completion considers only pools
discovered at or before the resolved target, post-target creations remain
durable pending work, and `Forever` absorbs continuous churn. P1–P4 and known
limits 1–5 are unchanged.

## Known limits

1. **A node that silently serves a truncated range** — one that omits logs rather than refusing — cannot be detected here. Only explicit refusals are caught. P1 holds against refusals and against any range the client can observe.
2. **A row-less address from a shared factory** is attributed to the enumerating exchange. Two exchanges sharing a factory would each count it. This biases toward `outstanding > 0` — the *incomplete* direction — so P2 is not violated but may be delayed. The attribution is an ambiguity, not a resolution.
3. P1 is stated over the **scanned interval**, not the head height. `covered_history` means the interval began at block 0; the two coincide only while the interval is genesis-inclusive.
4. **V4 and canonical V3 factories have no factory enumeration.** The `PoolManager` exposes no factory-level listing — no census door reports how many pools exist — so `reported` is 0 for V4 and per-candidate reconciliation cannot apply to that family. Canonical V3 factories expose only `getPool(token0, token1, fee)`; their `allPairs`/`allPools` enumeration selectors revert at every height. The V3 coordinator probes the enumerator and, on that revert, falls back to its committed V3 rows and log discovery with the same no-candidate completeness shape as V4 (`reported` equals the committed census rows and there are no factory candidates). The property matrix's V3 candidate cells remain bound over an enumerating factory fixture; for a canonical non-enumerating V3 factory, completeness rests on `covered_history` and the absence of `range_unavailable` alone, exactly as for V4. Consequence: every scope case that presupposes a candidate list is undecidable for V4 — `SharedFactory`, `SharedFactoryBothReconciled` and `RowLessCandidate` — and those cells stand as `permanent` in the property matrix rather than as open work. This is a property of the family, not a workaround: no amount of V4 code makes a factory census exist.
5. **A withheld `Initialize` on the V4 path is undetectable.** This is the composition of limits 4 and 1: V4 has no enumeration to reconcile against, and a truncated log range is indistinguishable from an empty one. A V4 run can therefore report `Complete` with a pool silently absent. Observed against the deployed `PoolManager` (`0x000000000004444c5dc75cB358380D2e3De08A90`): `poolsLength()`, `numPools()`, `poolCount()`, `nextPoolId()`, `allPoolsLength()`, `getPoolCount()` and `stateView()` all revert while `owner()` answers, so the reverts mean *no such function on the real contract* rather than a dead address. No in-lane mechanism can close the gap; the standing evidence is the red tripwire `a_v4_half_discovered_pool_is_not_silently_absent` in `coordinator_run_contract`. A possible future mitigation, recorded and deliberately not built: chunk the scan and treat a suspiciously round chunk count as a truncation *signal* — heuristic, not proof.

## Historical

None. This ADR records the predicate as decided during boundary 6 rather than as a revision of an earlier statement.
