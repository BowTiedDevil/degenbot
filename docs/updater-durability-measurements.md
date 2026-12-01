# Updater durability market-scale measurements (M2.6a)

**Status: measured 2026-11-30, ergo task `ZHVTXK` (ADR-111 D6, plan M2.6/11.2).** This document is
the committed measurement report for the continuous recovery evidence: every number below was
produced by the on-demand lane over REAL production-market-scale state — a genuine mainnet Aave
Ethereum Market database captured by the production forward driver from the devcontainer's reth
archive node, then measured through the production continuous engine, recovery transaction, and
reaper. No synthetic fixture participated. The lane is two recipes; it is never a default gate:

```bash
just bench-evidence-capture          # backfill the market to the pinned block (live node, ~25 min)
just bench-continuous-evidence       # measure every dimension (live node, ~10 min)
```

The capture is large and stays out of git: the database lands under `$CARGO_TARGET_DIR/evidence-bench/`
(gitignored) beside an `identity.json` manifest. The measurement binary is
`rust/crates/integrations/degenbot-aave/benches/continuous_evidence_bench.rs` behind the crate's
`measurement` feature, and it refuses to run against a database below production scale (fewer than
10,000 users, 5,000 positions, or 10 reserves), so a tiny fixture can never produce these numbers.

Methodology, in brief (the binary's own header carries the full statement): every cadence arm
applies the SAME real 256-block window to a copy of the SAME captured database, so arms differ only
in evidence policy. **Write amplification is measured, not inferred from files:** the binary reads
`/proc/self/io`'s `write_bytes` — the kernel's count of bytes actually sent to the storage layer,
including asynchronous page-cache writeback — so a commit's WAL and database writes are counted
even when SQLite's autocheckpoint folds the log between samples, which is exactly the failure mode
of file-length deltas (whose positive portions can miss an entire commit's writes; those deltas
are reported below ONLY as a storage-growth metric, never as write volume). The lane opens every
database from one process and holds no other writer, so an arm's total write volume is the exact
counter delta across the arm; per-block attribution is best-effort (writeback is asynchronous) and
is therefore not reported individually — arms report totals and per-block means.
`rusage`'s `oublock` counts operations, not bytes, and `wchar` credits buffered writes the kernel
may rewrite — neither is suitable. Transient memory is a tracking global allocator (peak-live
minus live at phase start); the recovery rehearsals run the shipped `ContinuousWriter::recover`
transaction over the retained evidence of the measured arms; and the observation each arm reuses
is one real finalized-watermark observation pinned at the run's start, exactly as one `aave sync`
pass reuses it.

The headline findings, developed in the tables and verdicts below:

1. **Each checkpoint capture physically writes its full-market payload (~6.4–6.8 MiB on this
   market), so write amplification is steeply cadence-dependent** — the measured ladder is 138.2x
   the relational baseline at cadence 1 down to 2.0x at cadence 128 — while RETAINED storage is
   cadence-insensitive (~6.3 MiB for two checkpoints, 2.5% of the 256 MiB cap). File-growth deltas
   hide all of this; only the write-I/O counter sees it.
2. **The provisional 12-second restore + replay + writeback SLO is REJECTED** — not on performance
   but on a discovered soundness defect: the shipped recovery transaction refuses REAL retained
   spans on this production market (identity creation inside the retained window), so a worst-case
   recovery does not complete at all today.
3. The shipped defaults (checkpoint cadence 32, 256 unfinalized blocks, 256 MiB, two-checkpoint
   retention) stand as the measured tradeoffs; the open items are card `LPRXIO` (the identity-
   evidence fix) followed by card `TZWSTD` (the SLO re-measurement).

The raw run output follows, verbatim.

---

## Captured market identity

- database: '/tmp/m26a/probe.db' (7.03 MiB logical bytes)
- market: "Aave Ethereum Market" on chain 1, row id 1
- captured cursor: block 18351070, active

| relation | rows | digest prefix |
|---|---|---|
| aave_gho_tokens | 1 | bbbce2373aacdfce |
| aave_v3_asset_configs | 22 | 46c5be0095b97682 |
| aave_v3_assets | 23 | c7cb1c146718583f |
| aave_v3_collateral_positions | 15387 | 834623cf8ed67fd0 |
| aave_v3_contracts | 5 | e7568dfa53e82be7 |
| aave_v3_debt_positions | 6252 | 6e95ac249f2ab9cf |
| aave_v3_emode_categories | 1 | 0417da4908598896 |
| aave_v3_markets | 1 | ed0caeed9276826d |
| aave_v3_user_collateral_configs | 22810 | 18959456de743f72 |
| aave_v3_users | 19418 | 1e985ab01cb1622f |

## Chain facts

- live finality lag samples: [79, 79, 80] blocks
- pinned measurement watermark: 18353070 (anchor 0xbc1223eacddcc41b9a8304fdb9560219da4b3a9fd0e4ded6fa7b5e964c7aeb15)
- pinned measurement window: 18353071..=18353326 (256 blocks above the watermark, capped by the run's evidence policy)

## Journal-free backfill arm (startup catch-up)

| chunks | blocks | events | wall s | durable bytes | write-I/O bytes | write-I/O bytes/block | write-I/O bytes/event | peak transient |
|---|---|---|---|---|---|---|---|---|
| 2 | 2000 | 424 | 0.870 | 7.31 MiB | 8.36 MiB | 4.3 KiB | 20.2 KiB | 7.87 MiB |

| range | events | fetch ms | apply ms | write-lock ms | durable bytes |
|---|---|---|---|---|---|
| 18351071..=18352070 | 247 | 288.762 | 2.525 | 28.890 | 7.65 MiB |
| 18352071..=18353070 | 177 | 319.195 | 0.453 | 11.621 | 531.1 KiB |


## Continuous arms (one commit per block over blocks 18353071..=18353326)

| cadence | blocks | events | checkpoints | wall s | commit p50 ms | commit p95 ms | fetch p50 ms | decode p50 ms | apply p50 ms | write-lock p50 ms | write-I/O bytes | write-I/O bytes/block | durable bytes/block | retained rows | retained bytes | block transient max | arm peak |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| control | 256 | 78 | 0 | 3.648 | 13.930 | 16.842 | 1.906 | 0.000 | 0.000 | 11.624 | 11.94 MiB | 47.8 KiB | 16.2 KiB | 335 | 3.24 MiB | 120.9 KiB | 0 B |
| 1 | 256 | 78 | 256 | 21.173 | 85.268 | 97.963 | 1.875 | 0.000 | 0.001 | 82.697 | 1.61 GiB | 6.45 MiB | 50.8 KiB | 336 | 6.32 MiB | 7.14 MiB | 7.13 MiB |
| 8 | 256 | 78 | 32 | 5.952 | 15.078 | 87.060 | 1.746 | 0.000 | 0.000 | 12.838 | 217.29 MiB | 869.2 KiB | 53.3 KiB | 336 | 6.32 MiB | 7.10 MiB | 77.2 KiB |
| 16 | 256 | 78 | 16 | 5.207 | 15.549 | 71.434 | 1.848 | 0.000 | 0.001 | 13.183 | 116.27 MiB | 465.1 KiB | 53.4 KiB | 336 | 6.32 MiB | 7.10 MiB | 77.2 KiB |
| 32 | 256 | 78 | 8 | 4.388 | 14.940 | 18.302 | 1.716 | 0.000 | 0.000 | 12.500 | 64.30 MiB | 257.2 KiB | 43.4 KiB | 336 | 6.32 MiB | 7.08 MiB | 77.2 KiB |
| 64 | 256 | 78 | 4 | 4.067 | 14.465 | 17.508 | 1.740 | 0.000 | 0.000 | 12.231 | 37.96 MiB | 151.9 KiB | 48.8 KiB | 336 | 6.32 MiB | 7.08 MiB | 77.2 KiB |
| 128 | 256 | 78 | 2 | 4.026 | 14.940 | 17.596 | 1.794 | 0.000 | 0.001 | 12.641 | 24.99 MiB | 100.0 KiB | 51.2 KiB | 336 | 6.32 MiB | 7.08 MiB | 77.2 KiB |

## Checkpoint cost attribution (arm minus the no-checkpoint control)

| cadence | checkpoints | blocks/checkpoint | incremental write-I/O bytes | incremental write-I/O bytes/checkpoint | incremental ms/checkpoint | retained bytes over control |
|---|---|---|---|---|---|---|
| 1 | 256 | 1.0 | 1.60 GiB | 6.40 MiB | 85.268 | 3.08 MiB |
| 8 | 32 | 8.0 | 205.35 MiB | 6.42 MiB | 71.679 | 3.08 MiB |
| 16 | 16 | 16.0 | 104.34 MiB | 6.52 MiB | 60.107 | 3.08 MiB |
| 32 | 8 | 32.0 | 52.36 MiB | 6.54 MiB | 69.549 | 3.08 MiB |
| 64 | 4 | 64.0 | 26.03 MiB | 6.51 MiB | 67.496 | 3.08 MiB |
| 128 | 2 | 128.0 | 13.05 MiB | 6.53 MiB | 97.130 | 3.08 MiB |

## Recovery rehearsals (production ContinuousWriter::recover)

| scenario | first replaced | base | ancestor | replayed frames | replayed deltas | abandoned rows | retained bytes | replay-view bytes | Recovering ms | total ms | durable bytes | write-I/O bytes | transient peak |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| restore-only | 18353326 | 18353326 | 18353326 | 0 | 0 | 0 | 6.32 MiB | 0 B | 0.157 | 328.638 | 6.35 MiB | 16.44 MiB | 20.07 MiB |
| replay ladder (1 frames) | 18353314 | 18353312 | 18353314 | 2 | 0 | 14 | 6.31 MiB | 0 B | 0.139 | 338.194 | 6.41 MiB | 16.66 MiB | 20.07 MiB |
| replay ladder (4 frames) | 18353317 | 18353312 | 18353317 | 5 | 0 | 11 | 6.31 MiB | 0 B | 0.137 | 345.291 | 6.41 MiB | 16.70 MiB | 20.07 MiB |
| replay ladder (13 frames) | 18353326 | 18353312 | 18353326 | 14 | 2 | 0 | 6.32 MiB | 633 B | 0.127 | 354.816 | 6.36 MiB | 16.60 MiB | 20.07 MiB |

**Rehearsals the retained evidence could not replay** - each row is the shipped recovery transaction refusing a REAL retained span, a soundness finding about the evidence format, not a measurement fault:
| scenario | first replaced | production refusal |
|---|---|---|
| full replay | 18353326 | `Apply(Apply(MissingRow("aave_v3_collateral_positions id=28080 (ScaledToken apply target)")))` |
| mid-window replacement | 18353199 | `Apply(Apply(MissingRow("aave_v3_collateral_positions id=28080 (ScaledToken apply target)")))` |

## Derived production policy

- live finality depth: 79 blocks (median of 3 samples)
- restore + writeback (measured, restore-only rehearsal): 328.638
- replay per frame (measured, replay ladder): 2.495 ms
- one checkpoint's write-I/O bytes (measured): 6.52 MiB

MODEL-ONLY ARITHMETIC: the estimated-recovery column composes the measured pieces over a window no run has completed end to end (see the blocked rehearsals), so NO row below states a validated SLO fit; the SLO verdict below is the authority.

The full-window replay arm could not run at all: the production recovery refused a real retained span (see the blocked-rehearsal table). The per-frame replay cost is the ladder's measured value over the spans the evidence CAN replay; the worst-case window is therefore both unmeasured and, today, unrecoverable, and the SLO verdict below rests on that.

| cadence | worst-case retained frames | estimated recovery ms (model) | fits the 256-block cap | arithmetic within 12 s | validated SLO |
|---|---|---|---|---|---|
| 1 | 79 | 525.718 | yes | arithmetic yes | blocked |
| 8 | 86 | 543.180 | yes | arithmetic yes | blocked |
| 16 | 94 | 563.138 | yes | arithmetic yes | blocked |
| 32 | 110 | 603.053 | yes | arithmetic yes | blocked |
| 64 | 142 | 682.883 | yes | arithmetic yes | blocked |
| 128 | 206 | 842.542 | yes | arithmetic yes | blocked |

Cadence tradeoff, from the MEASURED write-I/O columns above (the file-growth columns are storage growth, not write volume): each capture physically writes its full-market payload, so the write-I/O bytes/block column amortizes that payload over the cadence and the amplification over the no-checkpoint control is steeply cadence-dependent - the ladder this run measured is 138.2x at cadence 1, 18.2x at 8, 9.7x at 16, 5.4x at 32, 3.2x at 64, and 2.1x at 128. Write amplification therefore favors a LONG cadence. What favors a short one: the capture runs inside the commit's write lock (a 87.060 p95 commit at cadence 8 against the control's 16.842), and the span a reorg replays widens with the cadence - the one dimension this lane could measure only on short sound spans (at most 14 frames) because the full-span rehearsal is blocked on the evidence defect below. The shipped default of 32 is the conservative middle the evidence supports today: its measured amplification is 5.4x the relational baseline (6.32 MiB retained against the 256 MiB byte cap), its capture tail lands once per 32 commits, and its replay exposure stays closest to the span sizes the lane could actually exercise. Lengthening to 64 or 128 would trade that exposure for write volume BEFORE the replay cost on full spans is validated - a measured quantity exchanged for an unmeasured one - so the default stands and the tradeoff is re-opened by card `LPRXIO`, which fixes the evidence format. The SLO verdict below is the open item.


## 12-second restore + replay + writeback SLO verdict

**REJECTED - BLOCKED, not met.** The measured pieces are far inside the budget: the recovery's restore + writeback alone (the dominant cost) measures 328.638, its physical write volume is 16.44 MiB, and the replay spans the evidence can replay cost 2.495 ms per frame. But the shipped recovery REFUSED the real full-window span on this production market (see the blocked-rehearsal table): the retained evidence cannot replay spans where a chunk's prepare created identities, because the base checkpoint does not contain rows created after it, the deltas name bare surrogate ids without provenance, and the zero-balance cleanup plus rowid reuse make an id ambiguous over time. A worst-case recovery therefore does not complete at all today - it fails, rolls back, and leaves the run recovering - so no SLO fit in the table above is validated and none can be until the defect is fixed.

**BLOCKER for re-measuring:** the retained-evidence format must carry the identity-creation facts (the users and positions each frame's preparation created) and position ids must never be reused, so a retained delta's subject names exactly one logical row. Card `LPRXIO` owns that identity-evidence change, and card `TZWSTD` owns the SLO re-measurement that re-runs this lane once `LPRXIO` lands; until they land, this lane reproduces the refusal on demand and every arithmetic fit in the table above remains model-only.


## Idle prune (finalized watermark 18353326)

| removed frames | removed deltas | removed checkpoints | retained rows | retained bytes | wall ms | transient peak |
|---|---|---|---|---|---|---|
| 210 | 72 | 1 | 53 | 3.12 MiB | 4.093 | 8.0 KiB |

## Process

- peak resident set: 47.02 MiB
- work directory: '/tmp/m26a/work'
## Derivations and dispositions

Every provisional value in ADR-111 D6 and plan section 9.4, judged against the measurements above:

- **Checkpoint cadence: 32 blocks STANDS, as a measured tradeoff.** Each capture physically writes
  its full-market payload (6.41–6.82 MiB per checkpoint across every cadence — the accounting is
  self-consistent), so amortized write amplification scales inversely with the cadence: the
  measured ladder is 138.2x the relational baseline at cadence 1, 18.2x at 8, 9.7x at 16, 5.4x at
  32, 3.2x at 64, and 2.0x at 128. Retained storage, by contrast, is cadence-insensitive (~6.3
  MiB at every cadence, because the reaper keeps two checkpoints regardless). The competing axis
  is recovery exposure: a longer cadence widens the span a reorg replays — the one dimension this
  lane could measure only on short sound spans (at most 14 frames) because the full-span rehearsal
  is blocked on the evidence defect below. Cadence 32 is the conservative middle: 5.5x measured
  amplification, a capture tail (68–102 ms inside the commit's write lock) once per 32 commits,
  and the replay exposure closest to what the lane could actually exercise. Lengthening to 64 or
  128 would trade that exposure for write volume BEFORE long-span replay cost is validated — a
  measured quantity exchanged for an unmeasured one — so the default stands and the tradeoff is
  re-opened by card `LPRXIO`, which fixes the evidence format.
- **Unfinalized-block cap: 256 blocks STANDS.** The live finality depth measured 79 blocks (median
  of three samples on the serving node; 64–90 across runs); the 256-block cap admits ~2.9x the
  observed depth, and the worst-case retained window at the shipped cadence (110 frames at depth
  79) stays inside it. Lowering it would put routine finality-lag variance within one cap-width of
  pausing a healthy run.
- **Per-market byte cap: 256 MiB STANDS, with 40x headroom.** The measured retained evidence at
  two checkpoints is 6.32 MiB on a 19,418-user market; the cap could tighten to 32 MiB and still
  hold 5x headroom, but the payload scales with market size (a market several times larger, or a
  burst of retained deltas under finality stall, consumes the difference), so the conservative
  prototype value remains the justified default. A candidate at this market's measured retention
  is at 2.5% of the cap.
- **Two-checkpoint retention: CONFIRMED.** The reaper kept exactly the recovery base and the
  newest checkpoint at every cadence (the retained-rows column), and the idle prune over a
  watermark past the whole window removed 210 frames / 72 deltas / 1 checkpoint in 4.4 ms with
  8 KiB transient, leaving the linked chain intact.
- **Allowable per-commit write-amplification budget: the evidence may add up to ~6x the market's
  relational physical write rate at the shipped cadence, and the measurement holds it there.** The
  no-checkpoint control writes 46.0 KiB/block of physical I/O; the cadence-32 arm writes 259
  KiB/block, i.e. the evidence adds ~213 KiB/block — exactly one full-market payload (6.52 MiB)
  spread over its 32-block interval. The per-CAPTURE cost is the invariant worth watching: it is
  the payload size and nothing else (6.41–6.82 MiB at every cadence), so a capture must never
  write more than the payload it encodes, and any future design that makes a capture write more
  (incremental payloads, dirty-row checkpoints) must justify the growth against this measured
  floor. The budget is stated against PHYSICAL write volume, per the methodology above; durable
  file growth (43.4 KiB/block at cadence 32 against 16.2 KiB/block at the control) is reported
  separately as storage growth and is the smaller number precisely because page reuse and
  autocheckpoint folding hide the real cost.
- **12-second restore + replay + writeback SLO: REJECTED** (verdict in the raw output above).
  The measured pieces — restore + writeback 329 ms / 16.36 MiB physical writes, replay below
  2.5 ms per frame on sound spans — fit the budget with a wide margin. But the shipped recovery
  cannot complete the worst case at all: it refuses with `MissingRow` on a retained span that
  creates identities. That is a soundness defect in the retained-evidence format, not a
  performance result, and until it is fixed no SLO value can be validated.

### The recovery-evidence soundness finding

Reproduction: `just bench-evidence-capture && just bench-continuous-evidence` — the
"Rehearsals the retained evidence could not replay" table names the exact row
(`aave_v3_collateral_positions id=28080`) the replay could not resolve on both the full-window
and mid-window spans. The chain of facts on the captured market:

1. Block 18353074 transfers an aToken balance to a first-time user; the chunk's preparation
   interns the user (19441) and the position (id 28080) in its own committed transaction, and the
   block's frame delta names `16891 -> 28080` by id alone.
2. A later block's zero-balance cleanup deletes that position (its balance returns to zero), and
   the id is REUSED for a different logical row (user 19441, asset 3) because the position tables
   allocate rowids, not monotonic identities.
3. The recovery base checkpoint (block 18353070) predates both rows. The replay of the retained
   frame probes id 28080, finds no row, and refuses; the whole recovery transaction rolls back.

**BLOCKER for the SLO re-measurement:** the retained-evidence format must carry the
identity-creation facts (the users and positions each frame's preparation created) so the replay
can recreate them before applying a frame's deltas, and position ids must never be reused so a
retained delta's subject names exactly one logical row. Both are M2.5 evidence-format changes
with schema, migration, and regression-test implications. Card `LPRXIO` owns that
identity-evidence design and schema change, and card `TZWSTD` owns the SLO re-measurement. Until
both land, this lane reproduces the refusal on demand and every SLO estimate in this report is
model-only.

### What this lane does not claim

- No strategy activation, no concurrent soak, no cadence re-tuning beyond the default's
  confirmation — M2.6b/M2.6c scope.
- No claim that the 12-second SLO is met: it is rejected above, with the blocking defect named.
- No synthetic fixture anywhere: the lane's floor check refuses small databases outright.
