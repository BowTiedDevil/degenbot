# ADR-125 — Pre-admitted fan-out entry and raw-caller migration

- Status: **accepted (implemented)**
- Decides: the fan-out entry takes pre-admitted candidates; the thin-margin floor belongs to early projection
- Related: [ADR-098](ADR-098-executor-agnostic-production-execution.md) (target-relative execution), [ADR-107](ADR-107-compose-capable-path-admission.md) (target-relative admission), [ADR-105](ADR-105-block-anchored-event-sourced-chain-state.md) (block lineage)

## Context

The registry fan-out has two entries over one choreography: the raw entry
(`dispatch_across_deployments`) runs the whole admission pipeline in its leaf,
and the pre-admitted entry (`dispatch_admitted_across_deployments`) receives
candidates already produced by `project_early_admission`. Keeping the thin
margin out of `FanOutInputs` matters: a pre-admitted caller must not be able to
hand a thin floor to a leaf that has no thin stage.

## Decision

The shared fan-out configuration (`FanOutInputs`) is `Copy` and carries no
thin-margin field. The raw entry adds the floor through `RawFanOutInputs`,
built with `FanOutInputs::with_thin_margin`; the pre-admitted entry takes
`FanOutInputs` directly and its lanes run the pre-admitted leaf.

### Migrating a direct Rust caller (raw -> pre-admitted)

The raw call already builds the shared configuration — it passes
`RawFanOutInputs`, i.e. the same `FanOutInputs` plus its thin floor — and
that configuration carries over unchanged (it is `Copy`, so one literal
serves either entry). What moves is the floor and the rows: the floor becomes
the projection's input, the candidates pass through the projection, and the
survivors are transported.

0. **Drop the floor from the call.** `inputs.with_thin_margin(bps)` becomes
   plain `inputs`, and `bps` becomes the projection's
   `min_profit_margin_bps` in step 1. There is no floor to pass here — the
   type does not have one — and `DispatchOutcome::thin_dropped` is `0` from
   then on.
1. **Project early.** Call `project_early_admission` with your resolved rows
   and an `EarlyAdmissionPolicy` — the non-stamping suppression read,
   divergence, fee-on-transfer, your thin margin, your own per-lane cap, and
   the PRE-SELECTION staleness gate (pass your state owner; `None` skips the
   gate). It sits in front of target selection on purpose: an examined stale
   candidate is composed and accepted, which retires its fresh sibling at a
   later target (`selection`). Every drop comes back beside the row it
   dropped, which is yours to record; the leaf never sees it.
2. **Transport the survivors.** `project_early_admission` is the ONE
   construction: `AdmittedCandidate`'s unchecked constructor is crate-private,
   so a caller cannot wrap an arbitrary row in it and re-implement these stages.
   The transport owns the complete candidate, so no ID-keyed side table is
   needed — and one candidate id may appear only ONCE in the transported set:
   this entry refuses a repeated `CandidateId` (`DispatchRefusal::DuplicateCandidateId`)
   before the walk composes anything, because the ledger, the lane's result map,
   and the submit row are all identity-keyed (see `identity`).
3. **Expect finalization to re-read.** The leaf stamps the suppression ledger,
   then re-reads divergence, fee-on-transfer, and the live state nonces at its
   own block. A candidate whose evidence moved since your projection is dropped
   there — `suppressed_count` / `divergent_dropped` / `fot_dropped` /
   `stale_dropped` on the lane's `DispatchOutcome` account for it — and a
   retry-due candidate is stamped even when a later final stage drops it.
   Admission is never a promise of later admission.

`DispatchOutcome::thin_dropped` is `0` on this entry because there is no thin
stage; report your assembly's own thin drops beside it.

## Consequences

- The pre-admitted entry cannot express a thin floor, so a caller cannot
  accidentally run the thin stage twice or skip early projection's records.
- `FanOutInputs` stays the single named configuration both entries share;
  only the leaf and the row type differ.
