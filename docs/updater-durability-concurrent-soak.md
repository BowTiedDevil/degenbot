# Concurrent continuous-sync acceptance soak (M2.6c) — committed run

**Status: run passed — every verdict held.** This is the committed report of the
on-demand concurrent acceptance soak (carded as `6B3BAT`, re-baselined by the
measurement-correctness slice `ENVZQJ`), over the real continuous Aave engine
and the real `run_frame` work-admission path running CONCURRENTLY on one
production capture's market-scale state. The machine-generated report of the
same run lives at `rust/target/concurrent-soak/report.md` (gitignored); this
document is the committed, curated copy with its reproduction.

## Reproduce

```bash
just concurrent-soak                                   # exactly this run's defaults
just concurrent-soak -- --seed 7 --blocks 128 --soak-seconds 30
just concurrent-soak -- --help                         # the bin's own surface
```

The recipe builds `-p degenbot --features soak --bin concurrent_soak` (a
feature-gated, on-demand binary of the composition root — no default lane,
gate, or shipped build enables `soak`) and runs it in the foreground. The
driver lives at `facade/degenbot/src/soak.rs`; the strategy plane contributes
only its dependency-free frame seam (`engine/degenbot-strategy/src/backrun_driver/soak.rs`),
so the engine half and the frame half meet at the composition root — the
architecture gates' rule that the strategy plane never reaches a lending
integration holds unbroken. The run is deterministic where
possible: the seed fully determines the fault offsets, the block window is
explicit, and the chain pump's cadence is fixed; the wall-clock duration is
declared (`--max-seconds`, a ceiling — never a hang) and every wait is bounded.
The run exits nonzero on any failed verdict and leaves no process behind.

## Exact configuration

| knob | value |
|---|---|
| source capture | `/tmp/m26a/lprxio-probe.db` — the v13 production capture (19,418 users, 21,639 positions, 23 assets); READ-ONLY, proved byte-identical before/after |
| working copy | `rust/target/concurrent-soak/soak.db` (+ sidecars), re-copied per run |
| seed | 20261201 |
| scripted block window | 320 blocks above the capture's stored cursor, spliced onto its exact stored hash |
| sustained concurrent window | 60 s |
| wall-clock ceiling | 300 s (actual: 62.940 s) |
| declared WAL bound / growth bound | 67,108,864 B / 268,435,456 B |
| chain | the scripted transport (deterministic faults/reorgs); the head advances like a live chain (one block per 400 ms, never more than two ahead of the market cursor; finality lags three) |

## Measurement correctness — the WP5a re-baseline

The previously committed run measured frame passes through code that counted
EVERY pass, so an observation failure would have been driven and sampled at head
ZERO instead of skipped; its report recorded neither stage heads nor skips, so
whether that schedule failed an observation is not evidenced. Every probe loop
also opened a fresh database connection per sample. WP5a corrects both without
touching the production runner, the argv surface, or the fault schedule:

- a failed observation (and any non-positive observed height) SKIPS the pass and
  records its classification instead of driving head zero, and a skipped pass
  adds NO latency sample — so the report's `n` is the valid driven-pass count;
- every probe loop (the lifecycle watcher, the resource sampler, the chain pump,
  the phase waits, and the SIGKILL child's arm check) reads through ONE
  long-lived read-only probe connection instead of reopening per poll;
- the report states the valid driven sample count and every skip
  classification, and two verdicts enforce the invariants on the real trace:
  `no_frame_or_stage_record_carries_a_zero_head` and
  `frame_latency_samples_equal_valid_driven_passes`. Focused unit tests prove
  the same invariants on the types that produce the records
  (`facade/degenbot/src/soak_measurement.rs`).

Timing and resource numbers are a **NEW BASELINE**. The probe-connection change
alters the readers' own cost, so a delta against a pre-WP5a soak report is not a
measurement of the engine, and no cadence was tuned from this run. This run
happened to observe zero failed observations, so its skip classifications are
empty; the skip path is proven by the focused tests, not by a fault this
schedule produced.

| measurement | committed pre-WP5a run (`6B3BAT`) | this run (WP5a) |
|---|---|---|
| driven frame passes (admitted + refused + pool) | 4,859 (2,373 + 48 + 2,438) | 4,843 (2,371 + 42 + 2,430) |
| frame-pass latency samples | 4,859 for every pass the old lane drove (an observation failure would have been driven and counted at head zero; failures and stage heads were not measured) | 4,843 = valid driven passes; 0 skipped (measured) |
| frame pass latency | n=4,859 min=0.115 ms mean=0.259 ms max=1.910 ms | n=4,843 min=0.111 ms mean=0.269 ms max=1.728 ms |
| block commit latency | n=324 min=10.930 ms mean=15.228 ms max=120.648 ms | n=325 min=10.935 ms mean=15.361 ms max=117.889 ms |
| WAL peak | 7,131,752 B | 7,185,312 B |
| database peak (db + wal + shm) | 21,000,808 B | 21,054,368 B |
| checkpoints retained peak | 2 | 2 |
| evidence rows peak | 35 | 33 |
| evidence-cap pauses (schedule-dependent) | 3 | 5 |
| stage records / zero heads | not measured | 4,801 / 0 |
| whole-soak duration | 63.239 s | 62.940 s |

The resource bounds are unchanged and remain far inside their declared caps
(WAL 7.19 MB against 64 MiB; total 21.06 MB against a 256 MiB growth cap over a
7.39 MB copy), so the probe-connection fix neither grows nor shrinks the
measured footprint materially — it removes per-sample connection churn, which
this report's connection-independent metrics cannot isolate.

## What ran concurrently

One database copy, one production market (`aave-market:1`), every lane at once:

- **the real continuous engine** (`ContinuousBlockEngine` + its journal-free
  catch-up + its typed lifecycle contract + its one fenced recovery
  transaction) on an updater thread, through the SAME run-registry rows the gate
  admits against;
- **the real `run_frame` work-admission path** (through the strategy plane's
  soak frame seam) on two strategy lanes (one gated Aave-declared context, one
  pool-only ungated context), one frame per 25 ms through the frame pipeline
  against each frame's own admitted pin;
- a lifecycle watcher and a WAL/database/evidence resource sampler, both reading
  through the soak's one long-lived probe connection;
- a backup lane (`BackupGuard` + `backup_database`) and shared-maintenance
  participation beside the live writer;
- a SIGKILL phase whose updater is a REAL second process (the same binary,
  `--role engine-child`) holding the market's writer fence.

## Results and verdicts — the generated evidence (one source)

The driver records every verdict and writes this run's evidence itself
(`--report rust/target/concurrent-soak/report.md`); the section below is that
output pasted unedited — configuration, counts, raw resource values, and the
verdict table all come from the one recorder, so they cannot drift between two
hand-kept copies.


- configuration: seed 20261201 · blocks 320 · soak-seconds 60 · max-seconds 300 · wal-cap 67108864 bytes · growth-cap 268435456 bytes
- database source: /tmp/m26a/lprxio-probe.db (worked on a copy) · work dir: rust/target/concurrent-soak
- production market scale: schema v13 · 1 markets · 19418 users · 15387 collateral + 6252 debt positions · 23 assets · stored cursor 0x0000000000000000000000000000000000000000000000000000000001180524 @ 18351396
- duration: 62.940s
- operations: 325 blocks / 0 events / 11 checkpoints / 2371 admitted + 42 refused gated frames / 2430 pool frames / 2 backups / 1 recoveries / 4 runs / 1 SIGKILLs / 2 admin stops
- faults: 1 rpc · 6 finality · 1 reorg · 1 reorg-at-watermark · 5 evidence-cap pauses
- latency: frame pass n=4843 min=0.111ms mean=0.269ms max=1.728ms · block commit n=325 min=10.935ms mean=15.361ms max=117.889ms
- frame passes: 4843 valid driven samples · 0 skipped (none)
- resources: wal peak 7185312 bytes · db peak 21054368 bytes · checkpoints retained peak 2 · evidence rows peak 33
- strategy-visible health-loss telemetry: catching_up=16, lagging=2, paused=2, recovering=38, stale=2, starting=3, stopped=11
- lifecycles observed: stopped, starting, catching_up, following, paused, recovering

| verdict | result | evidence |
|---|---|---|
| following_plus_live_admits_and_pins | PASS | admitted pin at head 18351073, snapshot Some(18351071) |
| backup_runs_and_maintenance_excludes_participants | PASS | backup landed at 10612736 bytes; maintenance while writers and participants hold: Some("another maintenance operation holds /workspaces/degenbot/rust/target/concurrent-soak/soak.db.maintenance.lock") |
| administrative_stop_is_terminal_and_blocks_new_work | PASS | stopped: AdministrativeStop; record stopped / Some("administrative_stop"); gate refuses with Stopped |
| maintenance_admits_after_the_participants_stop | PASS | the exclusive hold acquired once the run released participation |
| health_loss_blocks_new_work_and_keeps_the_pin | PASS | refused with Paused (aave-market:1 on /workspaces/degenbot/rust/target/concurrent-soak/soak.db does not admit the requested read: lifecycle is paused, not following); the in-flight pin still anchors 18351073 at snapshot Some(18351073) |
| recovery_back_to_following_without_a_new_run | PASS | run 7173074457593099836 resumed under the same identity; admission Ok(18351082) |
| reorg_recovery_restores_admission_on_the_replacement_branch | PASS | pre-detection admission Ok(18351082); refusals seen across the recovery window: {"CatchingUp", "Recovering"}; recovered on the replacement branch; admission Ok(18351085) |
| the_recovery_lifecycle_blocks_new_work_at_the_seam | PASS | the persisted Recovering lifecycle refused new work at the gate while the run held it |
| finality_fault_strikes_and_resumes_by_contract | PASS | lane notes: writer-lane following under run 3757011433399227615; finalized-null strike 1: observation refused false; finalized-null strike 2: observation refused false; strike pause blocked new work with Paused; resumed following under the same run 3757011433399227615; unavailable pause resumed following; recovering blocked new work with Recovering; strike 3 landed the terminal stop: FinalizedUnsupported; terminal run blocks new work with Stopped; terminal stopped / Some("finalized_unsupported"); gate refuses with Stopped |
| sigkill_free_fence_refuses_immediately_on_the_fence_probe | PASS | refused with Stale while the record's heartbeat was 8ms old (the 30s timeout never fired); a mid-run probe was refused as Some("aave-market:1 is held by another writer at /workspaces/degenbot/rust/target/concurrent-soak/soak.db.aave-market-1.lock") |
| updater_restart_supersedes_and_admits_again | PASS | the successor run 6974799755893501050 carries predecessor evidence Some("3775023008145629765") and admits again: Ok(18351091) |
| sustained_concurrent_traffic_stays_coherent | PASS | 60s of concurrent Following + frames + backup; run 6974799755893501050 in following; backup at 13836288 bytes |
| a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing | PASS | reset-required: market 1 retains no canonical position in the segment starting at 18351396 (ResetRequired); the market's relational and evidence state (minus the run's own observed-head mirror) is byte-identical across the refused recovery |
| the_declared_clears_are_typed_and_gate_the_next_acquisition | PASS | the strike record's ClearUpdater clear landed (Ok(282)) and its next acquisition ran; the reset-required record refused the wrong clear with the typed mismatch and gated the next acquisition behind its own declared AaveReset runbook: Some("aave-market:1 declares aave reset, not clear-updater"); next run: Err("the run did not acquire: aave-market:1 requires aave reset before any new run") |
| refused_frames_end_before_pipeline_state_reads | PASS | 42 refused frames, 0 leaked a pipeline stage |
| admitted_frames_anchor_on_their_own_pin | PASS | 2371 pinned frames, 0 mismatched anchors |
| no_frame_or_stage_record_carries_a_zero_head | PASS | 4801 stage records, 0 carried a zero (substituted) head |
| frame_latency_samples_equal_valid_driven_passes | PASS | 4843 latency samples for 4843 valid driven passes (2371 admitted + 42 refused + 2430 pool); 0 passes skipped by failed observations |
| pool_only_frames_are_unchanged | PASS | 2430 pool frames driven with no gate and no pin |
| health_loss_telemetry_is_bounded_and_strategy_visible | PASS | labels catching_up=16, lagging=2, paused=2, recovering=38, stale=2, starting=3, stopped=11 (closed set: true) |
| checkpoints_and_evidence_stay_bounded | PASS | checkpoints retained peak 2, evidence rows peak 33 |
| wal_and_database_growth_stay_inside_declared_bounds | PASS | wal peak 7185312 (cap 67108864) · total peak 21054368 over a 7389184-byte copy (growth cap 268435456) |
| the_production_capture_is_byte_identical | PASS | source fingerprint (7389184, 12733132312289393466) before and after |
## What this run does NOT claim

- The blocks above the capture's cursor are EMPTY by design: the soak exercises
  the continuous engine, the admission seam, and the concurrency/resource
  contracts over production-market-scale STATE, not production event volume.
  Event-bearing recovery parity is card `TZWSTD`'s real-window rehearsal.
- The reorg-in-flight window (between the chain's replacement and the driver's
  next branch proof) can still admit a PINNED work unit while the record reads
  `Following`: the acceptance requirement is that recorded health loss blocks
  new work, which the `Recovering`/`Paused`/`Stopped`/`Stale` arms each prove,
  and every admitted frame completes on its own pin.
- The typed `AaveReset` runbook (purge + re-seed + cold boot) is exercised only
  through its fail-loud refusal boundary here; the reset's own behavior is
  `aave_market_reset_module.rs` + `just aave-soak`.
- The console driver `aave sync` composes the same engine/lifecycle surfaces the
  soak's updater thread drives; the soak drives those surfaces directly so the
  fault schedule can hold and release the loop deterministically.
- No live-RPC behavior (the fork lane is `just test-fork`); no Python seam
  change (no binding surface moved).
- This schedule produced no failed observations, so it exercises no skip
  classification; the skip path is proven by the focused unit tests.
- The baseline above is per-run: values move with wall-clock scheduling (the
  cap-pause count is the clearest example), so a later run's delta is not
  attributable to a code change by subtraction alone.
