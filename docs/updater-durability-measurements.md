# Updater durability market-scale measurements (M2.6a, revalidated at M2.6d)

**Status: re-measured 2026-12-01, ergo task `TZWSTD` (ADR-111 D6, plan M2.6/11.2), on the SAME real
production capture card `ZHVTXK` measured.** This document is the committed measurement report for
the continuous recovery evidence: every number below was produced by the on-demand lane over REAL
production-market-scale state — a genuine mainnet Aave Ethereum Market database captured by the
production forward driver from the devcontainer's reth archive node, then measured through the
production continuous engine, recovery transaction, and reaper. No synthetic fixture participated.
The lane is two recipes; it is never a default gate:

```bash
just bench-evidence-capture          # backfill the market to the pinned block (live node, ~25 min)
just bench-continuous-evidence       # measure every dimension (live node, ~10 min)
```

The capture is large and stays out of git: the database lands under `$CARGO_TARGET_DIR/evidence-bench/`
(gitignored) beside an `identity.json` manifest. The measurement binary is
`rust/crates/integrations/degenbot-aave/benches/continuous_evidence_bench.rs` behind the crate's
`measurement` feature, and it refuses to run against a database below production scale (fewer than
10,000 users, 5,000 positions, or 10 reserves), so a tiny fixture can never produce these numbers.

The run below reuses the M2.6a capture (mainnet Aave Ethereum Market, chain 1, captured cursor
block 18351070) through a COPY upgraded to schema v13 by the identity step — the upgrade card
`LPRXIO` added — with the original files preserved. The upgrade is relational-state-neutral: the
ten relation digests in the raw output are byte-identical to the M2.6a report's, so the before and
after runs digest the same market rows and differ only in the retained-evidence format and its
recovery path.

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

**The rehearsal contract (M2.6d).** A recovery rehearsal must COMPLETE, and its recovered state
must equal the canonical forward state at the recovery's ancestor height: the lane fails the run
on a production refusal or a digest mismatch instead of tabulating findings. The canonical
reference is an INDEPENDENT forward pass over the same real blocks — one no-checkpoint forward
application sampling the completed-market digest at every height a rehearsal lands at — so
"recovered == canonical forward" is checked relation by relation (all ten completed-market row
counts and canonical digests, and the market cursor) at any height, mid-window included. The
full-window rehearsal is the measured worst case: it restores the baseline checkpoint and replays
every retained frame of the whole 256-block window, which contains the exact identity spans the
M2.6a finding names — block 18353074's creation of a user and a position after the recovery base,
the later zero-balance deletion, and the recreation (a NEW identity under the never-reused id
sequence).

## WP5a re-run: a new measurement baseline

The soak measurement-correctness slice (card `ENVZQJ`) changed no code in this lane — the
continuous-evidence bench, its capture identity step, and the derived policy are untouched. Its
required evidence run is therefore recorded as a **new baseline**, not as a before/after claim
about the bench: the committed tables below were measured on the v13 working copy
`/tmp/m26d/probe-v13.db`, while the re-run measured the source capture the soak uses
(`/tmp/m26a/lprxio-probe.db`) through the same lane. The two captures carry the SAME relational
identity: all ten relation row counts and digest prefixes above match the committed report, so the
delta below is run-to-run variance on the same market, window, and policy, not a code effect.

| measurement | committed M2.6d run | WP5a re-run (source capture) |
|---|---|---|
| live finality depth | 79 blocks | 64 blocks |
| journal-free backfill wall | 0.559 s | 0.485 s |
| no-checkpoint control commit p50 / p95 | 13.603 / 17.288 ms | 13.975 / 17.325 ms |
| cadence-32 commit p50 / p95 | 14.975 / 19.044 ms | 15.190 / 19.109 ms |
| cadence-32 write-I/O bytes per block | 261.5 KiB | 257.0 KiB |
| cadence-32 write amplification | 5.3x | 5.3x |
| full-window replay (256 frames, 78 deltas, 29 creations) | 2615.620 ms | 2454.396 ms |
| restore + writeback (restore-only rehearsal) | 346.573 ms | 342.852 ms |
| mid-window replacement (129 frames, 25 creations, 149 abandoned rows) | 1494.954 ms | 1455.215 ms |
| replay per frame (full span) | 8.863 ms | 8.248 ms |
| one checkpoint's write-I/O bytes (median) | 6.57 MiB | 6.51 MiB |
| idle prune wall (210 frames / 72 deltas / 1 checkpoint) | 4.202 ms | 4.366 ms |
| process peak RSS | 46.92 MiB | 48.22 MiB |
| canonical digest parity, every rehearsal | exact | exact |

Two properties the slice DOES assert about measurements everywhere in this document: the derived
cadence default stays at 32, and no cadence was tuned from this run — the write-amplification and
recovery numbers moved within run-to-run variance, and the recovery SLO remains validated with the
same margin class (2454.396 ms, 4.9x inside 12 s at the measured worst case; the cap-edge stall at
the shipped cadence scales to 2710.091 ms, 4.4x inside). The across-cadence contention question is
still open: a single-cadence soak cannot close it, and the WP5a soak ran one cadence with its own
new baseline recorded in `docs/updater-durability-concurrent-soak.md`.

The harness-consolidation slice (card `FTUL7Z`) moved this lane's canonical reference pass — the
forward pass every recovery rehearsal is judged against — onto the shared
`ContinuousSyncRunner` that `aave sync` and the concurrent soak drive, so the parity oracle cannot
drift from the production supervision it certifies. That pass is a correctness oracle, not a
measured arm: the arms below still drive one block at a time through `ContinuousBlockEngine`
because the lane measures per-block stage spans (fetch / decode / apply / write-lock) the runner
does not report. No measured number in this document is affected, and the tables stand as the
committed baseline.

The headline findings, developed in the tables and verdicts below:

1. **The two retained spans the pre-`LPRXIO` evidence refused now COMPLETE with exact canonical
   digest parity.** The full-window replay (256 frames, 78 deltas, 29 identity creations) restores
   the baseline checkpoint and replays the whole window in 2615.620 ms; the mid-window replacement
   (129 frames, 25 creations, 149 abandoned rows) measures 1494.954 ms. Both recovered databases
   equal the canonical forward state relation by relation; nothing refuses, and no identity is
   ambiguous.
2. **The 12-second restore + replay + writeback SLO is VALIDATED** — 2615.620 ms for the measured
   worst case, 4.6x inside the budget, with the identity creation/deletion/recreation spans inside
   the replayed window. The cap-edge stall arithmetic (287 frames at the shipped cadence) stays
   4.2x inside at the measured full-span rate.
3. **Write amplification is unchanged in shape by the identity format** — 135.5x the relational
   baseline at cadence 1 down to 2.1x at 128, 5.3x at the shipped cadence of 32 — and each capture
   still physically writes its full-market payload and nothing more (6.39-6.70 MiB). The identity
   journal's continuous-mode writes are counted in the relational baseline; on this window (29
   creations) the no-checkpoint arm's total write volume is within 2.3% of the pre-identity run's,
   so the journal is not a material write-amplification term at this market's creation rate.
4. **The identity-safe replay path costs ~3.3x the pre-identity per-frame rate** — the same quiet
   tail frames measure 8.176 ms/frame here against the M2.6a run's 2.495 ms/frame — and the rate is
   per-frame proof work, not span length (the whole-window rate is 8.863 ms/frame). This is the
   measured cost of exact-identity replay, and it is why the derived cadence default stays at 32
   even though write volume favors a longer one.
5. **The derived production values re-derive and stand:** checkpoint cadence 32, 256-block
   unfinalized cap, 256 MiB per-market byte cap, two-checkpoint retention — with the
   write-amplification budget restated below against the measured identity-aware baseline.

The raw run output follows, verbatim.

---
## Captured market identity

- database: '/tmp/m26d/probe-v13.db' (7.05 MiB logical bytes)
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

- live finality lag samples: [79, 79, 79] blocks
- pinned measurement watermark: 18353070 (anchor 0xbc1223eacddcc41b9a8304fdb9560219da4b3a9fd0e4ded6fa7b5e964c7aeb15)
- pinned measurement window: 18353071..=18353326 (256 blocks above the watermark, capped by the run's evidence policy)

## Journal-free backfill arm (startup catch-up)

| chunks | blocks | events | wall s | durable bytes | write-I/O bytes | write-I/O bytes/block | write-I/O bytes/event | peak transient |
|---|---|---|---|---|---|---|---|---|
| 2 | 2000 | 424 | 0.559 | 7.32 MiB | 8.27 MiB | 4.2 KiB | 20.0 KiB | 7.87 MiB |

| range | events | fetch ms | apply ms | write-lock ms | durable bytes |
|---|---|---|---|---|---|
| 18351071..=18352070 | 247 | 117.123 | 4.085 | 63.056 | 7.68 MiB |
| 18352071..=18353070 | 177 | 138.350 | 1.144 | 11.618 | 539.1 KiB |


## Continuous arms (one commit per block over blocks 18353071..=18353326)

| cadence | blocks | events | checkpoints | wall s | commit p50 ms | commit p95 ms | fetch p50 ms | decode p50 ms | apply p50 ms | write-lock p50 ms | write-I/O bytes | write-I/O bytes/block | durable bytes/block | retained rows | retained bytes | block transient max | arm peak |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| control | 256 | 78 | 0 | 3.587 | 13.603 | 17.288 | 1.667 | 0.000 | 0.000 | 11.275 | 12.22 MiB | 48.9 KiB | 16.2 KiB | 335 | 3.24 MiB | 120.9 KiB | 0 B |
| 1 | 256 | 78 | 256 | 21.340 | 86.200 | 96.661 | 1.899 | 0.000 | 0.001 | 84.171 | 1.62 GiB | 6.47 MiB | 51.1 KiB | 336 | 6.32 MiB | 7.14 MiB | 7.13 MiB |
| 8 | 256 | 78 | 32 | 6.259 | 15.820 | 88.459 | 1.812 | 0.000 | 0.001 | 13.423 | 216.61 MiB | 866.4 KiB | 53.4 KiB | 336 | 6.32 MiB | 7.10 MiB | 77.2 KiB |
| 16 | 256 | 78 | 16 | 4.890 | 14.768 | 69.742 | 1.698 | 0.000 | 0.000 | 12.595 | 116.57 MiB | 466.3 KiB | 53.4 KiB | 336 | 6.32 MiB | 7.10 MiB | 77.2 KiB |
| 32 | 256 | 78 | 8 | 4.446 | 14.975 | 19.044 | 1.734 | 0.000 | 0.000 | 12.557 | 65.36 MiB | 261.5 KiB | 43.9 KiB | 336 | 6.32 MiB | 7.08 MiB | 77.2 KiB |
| 64 | 256 | 78 | 4 | 4.119 | 14.649 | 17.079 | 1.706 | 0.000 | 0.000 | 12.451 | 38.50 MiB | 154.0 KiB | 49.5 KiB | 336 | 6.32 MiB | 7.08 MiB | 77.2 KiB |
| 128 | 256 | 78 | 2 | 3.843 | 14.391 | 16.958 | 1.686 | 0.000 | 0.000 | 12.210 | 25.62 MiB | 102.5 KiB | 51.9 KiB | 336 | 6.32 MiB | 7.08 MiB | 77.2 KiB |

## Checkpoint cost attribution (arm minus the no-checkpoint control)

| cadence | checkpoints | blocks/checkpoint | incremental write-I/O bytes | incremental write-I/O bytes/checkpoint | incremental ms/checkpoint | retained bytes over control |
|---|---|---|---|---|---|---|
| 1 | 256 | 1.0 | 1.61 GiB | 6.42 MiB | 86.200 | 3.08 MiB |
| 8 | 32 | 8.0 | 204.38 MiB | 6.39 MiB | 71.026 | 3.08 MiB |
| 16 | 16 | 16.0 | 104.35 MiB | 6.52 MiB | 56.450 | 3.08 MiB |
| 32 | 8 | 32.0 | 53.14 MiB | 6.64 MiB | 70.685 | 3.08 MiB |
| 64 | 4 | 64.0 | 26.27 MiB | 6.57 MiB | 70.910 | 3.08 MiB |
| 128 | 2 | 128.0 | 13.40 MiB | 6.70 MiB | 94.663 | 3.08 MiB |

## Recovery rehearsals (production ContinuousWriter::recover)

| scenario | first replaced | base | ancestor | replayed frames | replayed deltas | replayed creations | abandoned rows | retained bytes | replay-view bytes | Recovering ms | total ms | durable bytes | write-I/O bytes | transient peak | canonical digest parity |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| full replay | 18353326 | 18353070 | 18353326 | 256 | 78 | 29 | 0 | 3.24 MiB | 22.9 KiB | 0.161 | 2615.620 | 6.15 MiB | 16.16 MiB | 20.17 MiB | exact (`6059744e127b5c7b`) |
| restore-only | 18353326 | 18353326 | 18353326 | 0 | 0 | 0 | 0 | 6.32 MiB | 0 B | 0.172 | 346.573 | 6.35 MiB | 16.55 MiB | 20.07 MiB | exact (`6059744e127b5c7b`) |
| mid-window replacement | 18353199 | 18353070 | 18353199 | 129 | 61 | 25 | 149 | 3.20 MiB | 17.7 KiB | 0.137 | 1494.954 | 6.49 MiB | 16.61 MiB | 20.15 MiB | exact (`2bd6098aa364072d`) |
| replay ladder (1 frames) | 18353314 | 18353312 | 18353314 | 2 | 0 | 0 | 14 | 6.31 MiB | 0 B | 0.129 | 366.213 | 6.41 MiB | 16.46 MiB | 20.07 MiB | exact (`6059744e127b5c7b`) |
| replay ladder (4 frames) | 18353317 | 18353312 | 18353317 | 5 | 0 | 0 | 11 | 6.31 MiB | 0 B | 0.142 | 385.647 | 6.41 MiB | 16.50 MiB | 20.07 MiB | exact (`6059744e127b5c7b`) |
| replay ladder (13 frames) | 18353326 | 18353312 | 18353326 | 14 | 2 | 0 | 0 | 6.32 MiB | 633 B | 0.157 | 459.561 | 6.36 MiB | 16.40 MiB | 20.07 MiB | exact (`6059744e127b5c7b`) |

Canonical digest parity: every rehearsal's recovered database equals an independent canonical forward pass over the same real blocks at the recovery's ancestor height, relation by relation - all ten completed-market row counts and canonical digests, and the market cursor. The prefix shown is the `aave_v3_users` relation's canonical digest. A rehearsal that will not complete, or whose recovered state differs from the canonical forward state, fails this run.

## Derived production policy

- live finality depth: 79 blocks (median of 3 samples)
- restore + writeback (measured, restore-only rehearsal): 346.573
- replay per frame (measured, full-window replay over 256 frames, deltas and identity creations included): 8.863 ms
- replay per frame (short-span ladder cross-check): 8.176 ms
- one checkpoint's write-I/O bytes (measured): 6.57 MiB

The full-window rehearsal above is the MEASURED worst case: it restored the baseline checkpoint at block 18353070 and replayed every retained frame of the measured 256-block window (the whole 256-block unfinalized cap in the default run) through the production recovery transaction. The scaled-recovery column composes the measured restore plus the measured full-span replay rate over each cadence's worst-case retained window (the live finality depth plus one cadence interval); every such window is a subspan of the measured window, so its recovery is bounded by the measured full-window number the verdict below quotes.

| cadence | worst-case retained frames | scaled recovery ms (measured full-span rate) | fits the 256-block cap | within 12 s | validated SLO |
|---|---|---|---|---|---|
| 1 | 79 | 1046.787 | yes | yes | validated - bounded by the measured full-window recovery |
| 8 | 86 | 1108.831 | yes | yes | validated - bounded by the measured full-window recovery |
| 16 | 94 | 1179.739 | yes | yes | validated - bounded by the measured full-window recovery |
| 32 | 110 | 1321.554 | yes | yes | validated - bounded by the measured full-window recovery |
| 64 | 142 | 1605.185 | yes | yes | validated - bounded by the measured full-window recovery |
| 128 | 206 | 2172.447 | yes | yes | validated - bounded by the measured full-window recovery |

Cadence tradeoff, from the MEASURED write-I/O columns above (the file-growth columns are storage growth, not write volume): each capture physically writes its full-market payload, so the write-I/O bytes/block column amortizes that payload over the cadence and the amplification over the no-checkpoint control is steeply cadence-dependent - the ladder this run measured is 135.5x at cadence 1, 17.7x at 8, 9.5x at 16, 5.3x at 32, 3.1x at 64, and 2.1x at 128. Write amplification therefore favors a LONG cadence. Both competing axes are now MEASURED, not assumed: the capture runs inside the commit's write lock (a 88.459 p95 commit at cadence 8 against the control's 17.288), and the span a reorg replays costs 8.863 ms per frame over the full window, so the worst-case replay at cadence 64 (142 frames) scales to 1605.185 ms and at 128 (206 frames) to 2172.447 ms, and a cap-edge finality stall at cadence 32 (287 frames) to 2890.388 ms, at 64 (319 frames) to 3174.019 ms, and at 128 (383 frames) to 3741.280 ms - every one of them inside the 12-second budget. Recovery exposure is therefore measured at every admissible cadence and no longer forces a short one; write volume still favors a long one. The derived default nevertheless stays at 32: its measured amplification is 5.3x the relational baseline (6.32 MiB retained against the 256 MiB byte cap) and its cap-edge stall span stays 2890.388 ms (287 frames) - both axes inside their budgets at the shipped value - while every lengthening trades a measured replay margin (3174.019 ms and 3741.280 ms at the cap edge) for write volume whose cost to a co-resident strategy bot no measurement here states. That contention is card M2.6c's concurrent soak; until it reports, the conservative default stands and the write-amplification budget records the headroom instead of spending it.


## 12-second restore + replay + writeback SLO verdict

**VALIDATED.** The measured worst-case recovery completes inside the budget on the real production market. The full-window rehearsal restored the baseline checkpoint at block 18353070 and replayed all 256 retained frames (78 deltas, 29 identity creations) through the production `ContinuousWriter::recover` transaction in 2615.620 end to end - 4.6x inside 12 seconds - with 16.16 MiB of physical writes, 6.15 MiB durable bytes, and a 20.17 MiB transient peak, at exact canonical digest parity. The mid-window replacement - one of the two retained spans the pre-`LPRXIO` evidence refused with `MissingRow` - measures 1494.954 over 129 replayed frames (25 identity creations) and 149 abandoned rows, at the same parity.

At the observed finality depth (79 blocks) every cadence's worst-case retained window fits the 256-block cap; the windows at or below the measured 256 frames are subspans of this measured window and are bounded by it, and the larger ones scale at the measured full-span rate. A cap-edge finality stall can push the retained span past the measured window: 287 frames at the shipped cadence of 32, which scales at the measured full-span rate to 2890.388 ms - 4.2x inside the budget.


## Idle prune (finalized watermark 18353326)

| removed frames | removed deltas | removed checkpoints | retained rows | retained bytes | wall ms | transient peak |
|---|---|---|---|---|---|---|
| 210 | 72 | 1 | 53 | 3.12 MiB | 4.202 | 8.0 KiB |

## Process

- peak resident set: 46.92 MiB
- work directory: '/tmp/m26d/full-work'

---

## Write-window budget (card `X7GVPD`)

The two updater families share one database file and hold disjoint projection scopes, so nothing but
SQLite's file-level write lock serializes their commits, and the only thing that absorbs the wait is
the connection's `busy_timeout`. Measured on the shipped 5 s budget, two connections on one WAL file,
the window shapes the runners open (`BEGIN IMMEDIATE`):

| contention shape | contender outcome |
|---|---|
| peer holds one write window 8 s | refused after **5.004 s** (`database is locked`) |
| peer re-takes the lock in 300 ms windows, back to back (20 windows) | refused after **5.004 s** (1 of 200 windows) |
| contender opens `DEFERRED`, reads, then writes while the peer commits | refused after **~0.02 s** (41 of 50 windows, `SQLITE_BUSY_SNAPSHOT`) |

The first two are the shapes production met: the failure lands at the budget to the millisecond, so a
sibling's chunk commit that outlasts it kills the other family's run mid-chunk — the mutual repro in
`RVGIA4` (the pool's chunk commit killed the Aave run at 06:45:56; the Aave's per-block writes killed
the pool run at 06:59:43). The third is the trap the `BEGIN IMMEDIATE` discipline already closes: no
write window in the coordination substrate is deferred.

The steady state is 11-13 ms of write-lock hold per commit (88 ms p95 with a cadence-8 capture; table
above), so the 5 s budget sat ~400x above it — but a catch-up chunk commit is seconds long, and that
is the window the budget must cover. The declared budget is therefore **30 s**
(`degenbot_db::pragma::BUSY_TIMEOUT_MS`): two orders of magnitude above the steady state and wider
than a whole catch-up chunk. Its cost is a single write window's worst
case — a run stopping while a sibling commits waits at most the budget for its terminal record — and a
window that still exhausts it stays the typed `database is locked` (recorded `anchor_unavailable`,
disposition `retryable`), so supervision restarts it without a lost lifecycle. The seam is pinned by
`sync::tx::tests::a_held_chunk_commit_does_not_kill_a_sibling_writer`: two real processes, one file, a
held chunk commit 6 s long (longer than the pre-fix budget), and the sibling committing its rounds.

## Before and after: the resolved recovery-evidence blocker

**Before (M2.6a, card `ZHVTXK`, 2026-11-30).** The lane found a soundness defect in the
retained-evidence format on this production market: the shipped recovery REFUSED two real retained
spans and rolled back, so no worst-case recovery completed at all.

| rehearsal | M2.6a outcome (pre-identity evidence) |
|---|---|
| full replay (whole window) | refused: `Apply(Apply(MissingRow("aave_v3_collateral_positions id=28080 (ScaledToken apply target)")))` |
| mid-window replacement (block 18353199) | refused: the same `MissingRow` |
| 12-second SLO | **REJECTED — blocked, not met**: the worst case did not complete |

The chain of facts: block 18353074 created user 19441 / collateral position 28080 after the
recovery base; a later zero-balance cleanup deleted the position; SQLite's default rowid
allocation then handed id 28080 to a different logical row, so a bare id in a retained delta named
no unique row and the replay refused rather than guess.

**The fix (card `LPRXIO`, ADR-111 D12, ADR-112 D13's v13 schema step).** Identities are durable,
monotonic, and never reused (`aave_v3_identity_sequences`), every continuous-mode identity creation
travels with its frame (`aave_v3_identity_creations`), and replay recreates a frame's rows at their
exact ids before applying its deltas, in the forward order. The regression evidence is the named
suite in the acceptance map: `identities_created_after_the_base_replay_to_exact_parity_across_deletion_and_recreation`,
`every_identity_bearing_delta_type_replays_over_rows_the_window_created`,
`a_crash_after_preparation_leaves_no_stale_creation_on_the_replacement_frame`, and
`an_ambiguous_creation_refuses_and_rolls_the_whole_recovery_back`.

**After (this run).** The same two spans complete through the production recovery transaction
(see the rehearsal table): 256 and 129 replayed frames, 29 and 25 identity creations, exact
canonical digest parity at both ancestor heights. The `MissingRow` refusal and the id-ambiguity it
named are gone from the real-market lane because the ids it involved can no longer recur.

## Derivations and dispositions

Every provisional value in ADR-111 D6 and plan section 9.4, judged against the measurements above:

- **Checkpoint cadence: 32 blocks STANDS, re-derived on measured full-span costs.** Each capture
  physically writes its full-market payload (6.39-6.70 MiB per checkpoint across every cadence),
  so amortized write amplification scales inversely with the cadence: 135.5x the relational
  baseline at cadence 1, 17.7x at 8, 9.5x at 16, 5.3x at 32, 3.1x at 64, 2.1x at 128. Retained
  storage is cadence-insensitive (6.32 MiB at every cadence; the reaper keeps two checkpoints).
  The competing axis — recovery exposure — is now MEASURED at full span and no longer forces a
  short cadence: the worst-case replay at every admissible cadence, and even a cap-edge finality
  stall, stays inside the 12-second budget (2890.388 ms at 287 frames for cadence 32; 3741.280 ms
  at 383 frames for 128). Write volume therefore still favors a LONG cadence. The default
  nevertheless stays at 32: both axes sit inside their budgets at the shipped value (5.3x
  amplification under the ~6x allowance; 2890.388 ms cap-edge span at 4.2x inside the SLO), while
  every lengthening trades a measured replay margin for write volume whose cost to a co-resident
  strategy bot no measurement here states — and the identity-safe per-frame replay rate (8.863 ms,
  ~3.3x the pre-identity rate) makes that exposure more expensive per block than M2.6a measured.
  The contention question belongs to card `M2.6c`'s concurrent soak; its committed report records
  one cadence, so a cross-cadence contention claim is still unmeasured and the conservative default
  stands with the write-amplification budget recording the headroom instead of spending it.
- **Unfinalized-block cap: 256 blocks STANDS.** The live finality depth measured 79 blocks (median
  of three samples; 64-90 across runs), so the cap admits ~3.2x the observed depth. The cap is now
  also a measured recovery bound: the full-window rehearsal over the whole 256-block window is the
  worst case this run completed (2615.620 ms, 4.6x inside the SLO), and a stall at the cap edge
  scales to 2890.388 ms at the shipped cadence — still 4.2x inside. Lowering the cap would put
  routine finality-lag variance within one cap-width of pausing a healthy run and would save
  nothing measurable in recovery time.
- **Per-market byte cap: 256 MiB STANDS, with 40x headroom.** The measured retained evidence at two
  checkpoints is 6.32 MiB on a 19,418-user market — 2.5% of the cap — and the identity journal adds
  no retained checkpoint payload (the +3.08 MiB over the no-checkpoint arm is the second checkpoint
  alone). The cap could tighten to 32 MiB and hold 5x headroom, but the payload scales with market
  size and with a finality stall's retained deltas, so the conservative prototype value remains the
  justified default.
- **Two-checkpoint retention: CONFIRMED.** Every cadence arm retained 336 rows (two checkpoints plus
  the window's frames and deltas), and the idle prune over a watermark past the whole window removed
  210 frames / 72 deltas / 1 checkpoint in 4.202 ms with 8 KiB transient, leaving the linked chain
  intact (53 rows, 3.12 MiB).
- **Allowable per-commit write-amplification budget: restated against the identity-aware baseline,
  and held.** The no-checkpoint control writes 48.9 KiB/block of physical I/O — the relational
  writes PLUS the identity journal's continuous-mode rows (29 creations over the window) and the
  sequence allocations — and the cadence-32 arm writes 261.5 KiB/block, i.e. the evidence adds
  ~213 KiB/block: exactly one full-market payload (6.57 MiB median) spread over its 32-block
  interval. The per-CAPTURE invariant is unchanged and confirmed: a capture writes its payload and
  nothing else (6.39-6.70 MiB at every cadence), so any future design that makes a capture write
  more (incremental payloads, dirty-row checkpoints) must justify the growth against this measured
  floor. The allowance stays "up to ~6x the market's relational physical write rate at the shipped
  cadence", now charged against a baseline that includes the identity journal; the measurement
  holds it at 5.3x. Durable file growth (43.9 KiB/block at cadence 32 against 16.2 KiB/block at the
  control) remains a storage-growth metric, not write volume.
- **12-second restore + replay + writeback SLO: VALIDATED** on the measured worst case (verdict in
  the raw output above). The full-window rehearsal — restore of the baseline checkpoint, replay of
  all 256 retained frames (78 deltas, 29 identity creations), and writeback through the production
  transaction — completes in 2615.620 ms with exact canonical digest parity, 4.6x inside the
  budget; restore + writeback alone is 346.573 ms and 16.55 MiB of physical writes. Every cadence's
  worst-case retained window at the observed depth is a subspan of that measured window and is
  bounded by it; the cap-edge stall arithmetic at the measured full-span rate (8.863 ms/frame)
  stays 4.2x inside at the shipped cadence.

## What this lane does not claim

- No strategy activation and no concurrent soak — M2.6b/M2.6c scope. The cadence tradeoff is
  explicitly re-openable by M2.6c's contention measurements.
- No synthetic fixture anywhere: the lane's floor check refuses small databases outright, and the
  run's capture is the real production market (identical digests before and after the v13 upgrade).
- No claim beyond this market and window: the numbers are one 256-block window of one 19,418-user
  market, and the per-frame replay rate is content-dependent (8.863 ms/frame here; the quiet tail
  rates are lower).
