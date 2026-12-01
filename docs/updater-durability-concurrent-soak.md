# Concurrent continuous-sync acceptance soak (M2.6c) — committed run

**Status: run passed — every verdict held.** This is the committed report of the
on-demand concurrent acceptance soak carded as `6B3BAT`, over the real continuous
Aave engine and the real `run_frame` work-admission path running CONCURRENTLY on
one production capture's market-scale state. The machine-generated report of the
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
| scripted block window | 320 blocks above the capture's stored cursor (18,351,070), spliced onto its exact stored hash |
| sustained concurrent window | 60 s |
| wall-clock ceiling | 300 s (actual: 63.239 s) |
| declared WAL bound / growth bound | 67,108,864 B / 268,435,456 B |
| chain | the scripted transport (deterministic faults/reorgs); the head advances like a live chain (one block per 400 ms, never more than two ahead of the market cursor; finality lags three) |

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
- a lifecycle watcher and a WAL/database/evidence resource sampler;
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
- production market scale: schema v13 · 1 markets · 19418 users · 15387 collateral + 6252 debt positions · 23 assets · stored cursor 0x0000000000000000000000000000000000000000000000000000000001180523 @ 18351395
- duration: 63.239s
- operations: 324 blocks / 0 events / 11 checkpoints / 2373 admitted + 48 refused gated frames / 2438 pool frames / 2 backups / 1 recoveries / 4 runs / 1 SIGKILLs / 2 admin stops
- faults: 1 rpc · 6 finality · 1 reorg · 1 reorg-at-watermark · 3 evidence-cap pauses
- latency: frame pass n=4859 min=0.115ms mean=0.259ms max=1.910ms · block commit n=324 min=10.930ms mean=15.228ms max=120.648ms
- resources: wal peak 7131752 bytes · db peak 21000808 bytes · checkpoints retained peak 2 · evidence rows peak 35
- strategy-visible health-loss telemetry: catching_up=16, lagging=2, paused=2, recovering=40, stale=2, starting=3, stopped=15
- lifecycles observed: stopped, starting, catching_up, following, paused, recovering

| verdict | result | evidence |
|---|---|---|
| following_plus_live_admits_and_pins | PASS | admitted pin at head 18351073, snapshot Some(18351071) |
| backup_runs_and_maintenance_excludes_participants | PASS | backup landed at 10612736 bytes; maintenance while writers and participants hold: Some("another maintenance operation holds /workspaces/degenbot/rust/target/concurrent-soak/soak.db.maintenance.lock") |
| administrative_stop_is_terminal_and_blocks_new_work | PASS | stopped: AdministrativeStop; record stopped / Some("administrative_stop"); gate refuses with Stopped |
| maintenance_admits_after_the_participants_stop | PASS | the exclusive hold acquired once the run released participation |
| health_loss_blocks_new_work_and_keeps_the_pin | PASS | refused with Paused (aave-market:1 on /workspaces/degenbot/rust/target/concurrent-soak/soak.db does not admit the requested read: lifecycle is paused, not following); the in-flight pin still anchors 18351073 at snapshot Some(18351073) |
| recovery_back_to_following_without_a_new_run | PASS | run 7056539029089928607 resumed under the same identity; admission Ok(18351082) |
| reorg_recovery_restores_admission_on_the_replacement_branch | PASS | pre-detection admission Ok(18351082); refusals seen across the recovery window: {"CatchingUp", "Recovering"}; recovered on the replacement branch; admission Ok(18351083) |
| the_recovery_lifecycle_blocks_new_work_at_the_seam | PASS | the persisted Recovering lifecycle refused new work at the gate while the run held it |
| finality_fault_strikes_and_resumes_by_contract | PASS | lane notes: writer-lane following under run 4138374740885760132; finalized-null strike 1: observation refused false; finalized-null strike 2: observation refused false; strike pause blocked new work with Paused; resumed following under the same run 4138374740885760132; unavailable pause resumed following; recovering blocked new work with Recovering; strike 3 landed the terminal stop: FinalizedUnsupported; terminal run blocks new work with Stopped; terminal stopped / Some("finalized_unsupported"); gate refuses with Stopped |
| sigkill_free_fence_refuses_immediately_on_the_fence_probe | PASS | refused with Stale while the record's heartbeat was 6ms old (the 30s timeout never fired); a mid-run probe was refused as Some("aave-market:1 is held by another writer at /workspaces/degenbot/rust/target/concurrent-soak/soak.db.aave-market-1.lock") |
| updater_restart_supersedes_and_admits_again | PASS | the successor run 7872598479373475806 carries predecessor evidence Some("4250072415299751643") and admits again: Ok(18351089) |
| sustained_concurrent_traffic_stays_coherent | PASS | 60s of concurrent Following + frames + backup; run 7872598479373475806 in following; backup at 13836288 bytes |
| a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing | PASS | reset-required: market 1 retains no canonical position in the segment starting at 18351395 (ResetRequired); the market's relational and evidence state (minus the run's own observed-head mirror) is byte-identical across the refused recovery |
| the_declared_clears_are_typed_and_gate_the_next_acquisition | PASS | the strike record's ClearUpdater clear landed (Ok(275)) and its next acquisition ran; the reset-required record refused the wrong clear with the typed mismatch and gated the next acquisition behind its own declared AaveReset runbook: Some("aave-market:1 declares aave reset, not clear-updater"); next run: Err("the run did not acquire: aave-market:1 requires aave reset before any new run") |
| refused_frames_end_before_pipeline_state_reads | PASS | 48 refused frames, 0 leaked a pipeline stage |
| admitted_frames_anchor_on_their_own_pin | PASS | 2373 pinned frames, 0 mismatched anchors |
| pool_only_frames_are_unchanged | PASS | 2438 pool frames driven with no gate and no pin |
| health_loss_telemetry_is_bounded_and_strategy_visible | PASS | labels catching_up=16, lagging=2, paused=2, recovering=40, stale=2, starting=3, stopped=15 (closed set: true) |
| checkpoints_and_evidence_stay_bounded | PASS | checkpoints retained peak 2, evidence rows peak 35 |
| wal_and_database_growth_stay_inside_declared_bounds | PASS | wal peak 7131752 (cap 67108864) · total peak 21000808 over a 7389184-byte copy (growth cap 268435456) |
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
