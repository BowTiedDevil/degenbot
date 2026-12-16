# ADR-120 — Discovery completeness is a two-sided predicate

- Status: **accepted (implemented; live Base V4 registry run completed with 0 pending pools and the property matrix binding P1–P4); amended 2026-12-15 to bind the durable scan frontier and target-scoped UntilTarget completeness (ADR-119 amendment U4/U9); amended 2026-12-16: v24 implements `exchange_discovery_state` (durable frontier + genesis claim), chain-qualified doors, claim-only classification, and target-scoped UntilTarget; amended 2026-12-16: legacy adoption baseline recorded as a durable discovery fact separate from genesis coverage, with the named `baseline_covered`/forward-complete predicate (design; implementation pending schema v25)**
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

## Amendment (2026-12-16) — legacy adoption baseline and forward completeness (schema v25 design; implementation pending)

**Status of this amendment: accepted design contract for the schema v25 cards; implementation pending.** P1–P4 and the 2026-12-15 amendment are unchanged.

### R1 — The discovery baseline is a durable fact separate from genesis coverage and the scan frontier

A verified legacy adoption baseline (ADR-119 amendment W9) is one durable per-exchange discovery fact `(legacy_adopted_block, legacy_adopted_hash, source)` on the discovery-state home, independent of:

- `covered_from_genesis` (the historical block-0 claim), and
- the scanned frontier `(scanned_block, scanned_hash, scanned_origin)`.

Adopting a baseline never sets `covered_from_genesis=1`, never writes a `genesis` scanned origin, never fabricates a claim, and never claims block-0 coverage. A baseline says only that the exchange's adopted stamped subjects are trustworthy at `(B, H)` and that forward discovery may anchor above the family lookback. A baseline-anchored scan has origin `windowed` and its scanned triple records what it actually scanned.

### R2 — P1 and P2 restated and unchanged

- **P1 (safety — never eager):** a run never reports `Complete` while `outstanding > 0`.
- **P2 (liveness — never strict):** `Complete` is reachable when `outstanding == 0`.
- **P3 (scope)** and **P4 (overshoot)** are unchanged.

Adoption/baseline state neither relaxes nor replaces P1–P4: an adopted exchange still runs the same factory/candidate reconciliation and its known-limit shape (V4 and non-enumerating V3 have no candidate census; completeness for them rests on verified coverage plus absence of `range_unavailable`). A baseline is not a candidate census and never reduces `outstanding`.

### R3 — Named `baseline_covered` / forward-complete predicate

For a **coordinator/run/lifecycle evaluation with a resolved target/head**, `baseline_covered` is a named boolean predicate, true iff **all** hold (condition 1 is this pass's live canonical verification result, not merely a stored one):

1. **Verified canonical baseline.** A legacy adoption baseline exists, its canonical verification result is `verified` (not merely stored), and it is not durably `legacy_baseline_invalidated`.
2. **Scan floor above lookback.** The baseline block `B` is strictly greater than the family discovery lookback (`B > lookback`, so `B - lookback > 0`; `anchor_within_lookback` did not fire) and the effective scan floor used by the forward scan is at least `B - lookback` (never `0` or below `B - lookback`). No live cursor whose required floor is `<= lookback` was admitted; any such cursor is excluded and marked `resnapshot_required` (ADR-119 W9/W10).
3. **Forward scan reaches target/head.** A durable non-null canonical scan frontier exists, is canonical-hash-verified at its block, is chain-linked from the baseline/anchor (no fork, stale, or unanchored boundary), and reaches the target: `scanned_block >= target.block` for `UntilTarget`, or `scanned_block >= observed canonical head` for `Forever`/a reporting pass. No range gap or scan refusal is recorded over `[scan_floor, scanned_block]`.
4. **No blocking exclusions.** No exchange-level legacy refusal state (`legacy_adoption_required`, `legacy_baseline_invalidated`); no recorded scan-level exclusion/refusal (`range_unavailable` or equivalent) over the forward interval; no baseline/frontier coordinate that failed canonical verification. An `unavailable`/wrong-chain verification aborts without writing and cannot make the predicate true — it reports false with the unverified reason.

**Scope of the predicate.** `baseline_covered` describes **forward discovery coverage** from the baseline floor. Per-subject liquidity states (`pending`, `resnapshot_required`, NULL-stamp/unadmitted subjects) are **not** blocking exclusions for `baseline_covered`; they are reported independently by the liquidity counts and require normal snapshots. `baseline_covered=true` never implies `covered_from_genesis=true` and never implies all subjects are ready.

**Read-only status semantics (stored predicate, no RPC).** `degenbot pool status` and `degenbot database status --json` issue no RPC, resolve no target/head, and cannot live-verify a chain. In those surfaces `baseline_covered` is the **stored forward-completeness fact**: true iff the durable baseline's stored `legacy_baseline_verification = verified`, it is not durably `legacy_baseline_invalidated`, `B > family lookback` (local family configuration), the stored scan frontier is non-null with no stored scan gap/exclusion over its interval, and no stored blocking legacy state exists. It does not assert target/head reach and does not claim a live canonical re-verification; "verified legacy baseline" in ADR-119 W11 rows 3–5 means exactly this stored fact. Coordinator/run/lifecycle reports evaluate the full four-condition predicate including resolved target/head reach and this pass's live canonical verification result. Both contexts expose the stored `legacy_baseline_verification` field so the basis is visible.

### R4 — Discovery state, run/lifecycle reports, and status

- Status/report JSON exposes `baseline_covered` (bool) plus the independent legacy/discovery fields from ADR-119 W11 (`discovery_from_genesis=false` unless an independent genesis claim exists; `discovery_scanned*`/`discovery_origin` from the real frontier; `legacy_baseline_block|hash|source|verification`, `legacy_baseline_invalidated`, `legacy_adoption_required`, `resolved_by_resnapshot`). Read-only status evaluates the stored predicate above with no RPC; run/lifecycle reports evaluate the full live predicate after canonical re-verification and resolved target/head reach.
- **Homogeneous predicate.** A run's discovery-complete outcome for an exchange is true iff EITHER the existing genesis-scoped discovery predicate holds (P1/P2 with genesis-inclusive coverage) OR `baseline_covered` holds. In the second case the report must carry `baseline_covered: true` and `discovery_from_genesis: false`, name the baseline coordinate/hash/source and the scan frontier, and render `forward-complete from legacy baseline at block N (not genesis coverage)` — never `from genesis: yes`. `discovery_state` classification follows ADR-119 W11 (`baseline_scanned`, `claim_baseline`, `baseline_only`, `resolved_by_resnapshot`, etc.) so status and run reports never disagree.
- **Coordinator anchoring.** An adopted exchange with verified canonical baseline `B` and live cursors at/near `B` selects `after_block = B - family_lookback` (never `0`, never below `B - lookback`); it requests no block-0 V4 state logs. `anchor_within_lookback` (`B <= lookback`) refuses typed with zero scan and no genesis claim. Live cursors below the baseline or with required floor `<= lookback` are defensively excluded and marked `resnapshot_required`; they never lower the scan to block 0 and never allow skipping `(C, B]`.
- **Lifecycle, RunStop, and discovery-complete reporting tests.** A baseline-completed run reports forward completeness from the baseline with `baseline_covered=true`, `covered_from_genesis` untouched at 0, and `discovery_from_genesis=false`; a run missing any R3 condition reports incomplete (never a false `Complete`), and status classification agrees with ADR-119 W11.

### R5 — Reorg/stale handling and known limits

- **Reorged/stale baseline.** If canonical verification of the adopted baseline is `mismatch` (noncanonical/reorged), the coordinator durably marks `legacy_baseline_invalidated`, `baseline_covered` is false, status is `legacy_baseline_invalidated`, and the exchange refuses with a typed error naming `degenbot pool adopt-legacy --resnapshot-unresolved` (zero scan/genesis claim). Recovery is `--resnapshot-unresolved` (ADR-119 W10), preserving independent real cursors and discovery claim/frontier; normal snapshots then proceed with no legacy baseline and no genesis claim.
- **Unverified baseline.** In a coordinator/run pass, `unavailable`/transport error/wrong-chain verification aborts with **zero writes** and the baseline unchanged (never durably invalidates or anchors on unverified evidence); that pass's `baseline_covered` is not certified (reported false with the unverified reason) until a later verification succeeds. A changed/reorged scan frontier or broken chain linkage drops the live `baseline_covered` to false until a re-verified forward scan; run/lifecycle evaluation never reuses a prior pass's `baseline_covered` across verification. Read-only status performs no verification and reports the stored `baseline_covered` fact from durable rows; it can therefore show the stored fact as true until a coordinator pass durably records invalidation or a newer frontier (see known limit 4).
- **Resolution.** A `resolved_by_resnapshot` exchange has no baseline; `baseline_covered` is false until a new valid adoption baseline exists (there is no fabricated baseline). Its independent claim/frontier remain whatever they were before resolution.
- **Known limits.** (1) Baseline coverage starts at the baseline floor; blocks before `B` are never claimed or scanned, and adopted subjects rely on verified stamps/maps at `B`; unadmitted NULL-stamp/V2 subjects stay pending/resnapshot. (2) ADR-120 known limits 1–5 are unchanged: no enumeration for V4 or canonical V3, undetectable withheld `Initialize`/truncated ranges, row-less attribution ambiguity, P1 stated over the scanned interval, and the permanent V4 candidate cells. (3) `baseline_covered` is a forward-discovery predicate only — not liquidity completeness (subject counts still govern readiness) and never block-0 completeness. (4) A stale/reorged baseline is detectable only through canonical verification in a coordinator/run pass (or adoption); read-only status reports stored facts and cannot distinguish a baseline that has just been reorged on-chain from a current one until the coordinator observes it and durably invalidates it or records a newer frontier.

## Known limits

1. **A node that silently serves a truncated range** — one that omits logs rather than refusing — cannot be detected here. Only explicit refusals are caught. P1 holds against refusals and against any range the client can observe.
2. **A row-less address from a shared factory** is attributed to the enumerating exchange. Two exchanges sharing a factory would each count it. This biases toward `outstanding > 0` — the *incomplete* direction — so P2 is not violated but may be delayed. The attribution is an ambiguity, not a resolution.
3. P1 is stated over the **scanned interval**, not the head height. `covered_history` means the interval began at block 0; the two coincide only while the interval is genesis-inclusive.
4. **V4 and canonical V3 factories have no factory enumeration.** The `PoolManager` exposes no factory-level listing — no census door reports how many pools exist — so `reported` is 0 for V4 and per-candidate reconciliation cannot apply to that family. Canonical V3 factories expose only `getPool(token0, token1, fee)`; their `allPairs`/`allPools` enumeration selectors revert at every height. The V3 coordinator probes the enumerator and, on that revert, falls back to its committed V3 rows and log discovery with the same no-candidate completeness shape as V4 (`reported` equals the committed census rows and there are no factory candidates). The property matrix's V3 candidate cells remain bound over an enumerating factory fixture; for a canonical non-enumerating V3 factory, completeness rests on `covered_history` and the absence of `range_unavailable` alone, exactly as for V4. Consequence: every scope case that presupposes a candidate list is undecidable for V4 — `SharedFactory`, `SharedFactoryBothReconciled` and `RowLessCandidate` — and those cells stand as `permanent` in the property matrix rather than as open work. This is a property of the family, not a workaround: no amount of V4 code makes a factory census exist.
5. **A withheld `Initialize` on the V4 path is undetectable.** This is the composition of limits 4 and 1: V4 has no enumeration to reconcile against, and a truncated log range is indistinguishable from an empty one. A V4 run can therefore report `Complete` with a pool silently absent. Observed against the deployed `PoolManager` (`0x000000000004444c5dc75cB358380D2e3De08A90`): `poolsLength()`, `numPools()`, `poolCount()`, `nextPoolId()`, `allPoolsLength()`, `getPoolCount()` and `stateView()` all revert while `owner()` answers, so the reverts mean *no such function on the real contract* rather than a dead address. No in-lane mechanism can close the gap; the standing evidence is the red tripwire `a_v4_half_discovered_pool_is_not_silently_absent` in `coordinator_run_contract`. A possible future mitigation, recorded and deliberately not built: chunk the scan and treat a suspiciously round chunk count as a truncation *signal* — heuristic, not proof.

## Historical

None. This ADR records the predicate as decided during boundary 6 rather than as a revision of an earlier statement.
