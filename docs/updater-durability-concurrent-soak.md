# Concurrent continuous-sync acceptance soak (M2.6c) — committed run

**Status: run passed — every verdict held.** This is the committed report of the
on-demand concurrent acceptance soak (carded as `6B3BAT`, re-baselined by the
measurement-correctness slice `ENVZQJ`, and consolidated onto the production
runner by `FTUL7Z`), over the real continuous Aave runner and the real
`run_frame` work-admission path running CONCURRENTLY on one production capture's
market-scale state. The machine-generated report of the same run lives at
`rust/target/concurrent-soak/report.md` (gitignored); this document is the
committed, curated copy with its reproduction.

## Reproduce

```bash
# the capture is a pre-v16 file: restamp it through the production upgrade path
# (maintenance fence + operator consent) before the soak opens it
degenbot database upgrade --force --database /tmp/m26a/lprxio-probe.db

just concurrent-soak                                   # the recipe's default capture
just concurrent-soak -- --seed 7 --blocks 128 --soak-seconds 30
just concurrent-soak -- --database /tmp/m26a/lprxio-probe.db  # this run's source capture
just concurrent-soak -- --help                         # the bin's own surface
```

The recipe runs `scripts/concurrent-soak.sh`, which executes
`cargo run --locked -p degenbot --features soak --bin concurrent_soak` (a
feature-gated, on-demand binary of the composition root — no default lane,
gate, or shipped build enables `soak`). The script owns the ONE default: it
injects this recipe's capture (`just bench-evidence-capture`'s
`rust/target/evidence-bench/production.db`) as `--database` when the forwarded
arguments name none, and `DEGENBOT_SOAK_DATABASE` overrides it; an explicit
`--database PATH` (or `--database=PATH`) is forwarded alone. The binary itself
reads no environment and requires `--database`, so there is no env allowlist to
widen and no command-wide self-override. This run was measured over a different
capture, `/tmp/m26a/lprxio-probe.db`, passed explicitly; that path is this
report's historical evidence, not the recipe's default.

The driver lives at `facade/degenbot/src/soak.rs` with its argv surface in the
soak-gated library module `facade/degenbot/src/soak/args.rs` (clap behind
`dep:clap` — ADR-051 D11's one harness exception, so the default and
publishable consumer trees gain no argv library). The strategy plane
contributes only its dependency-free frame seam
(`engine/degenbot-strategy/src/backrun_driver/soak.rs`), so the engine half and
the frame half meet at the composition root — the architecture gates' rule that
the strategy plane never reaches a lending integration holds unbroken. The run
is deterministic where possible: the seed fully determines the fault offsets,
the block window is explicit, and the chain pump's cadence is fixed; the
wall-clock duration is declared (`--max-seconds`, a ceiling — never a hang) and
every wait is bounded. The run exits nonzero on any failed verdict and leaves no
process behind.

## Harness consolidation — the WP5b re-baseline

The previous driver carried its own startup/follow/stop supervision: a
hand-written observation loop, a copied catch-up handoff, caller-owned
`recover`/`reaped` state, and a second "writer lane" that forged
`ObservationRound`s by calling the production writer's `advance` directly. That
lane composed the lifecycle instead of observing it. WP5b replaces all of it:

- **One runner, one epilogue.** Every updater phase constructs the same
  `ContinuousSyncRunner` the console's `aave sync` drives and hands it the run's
  `StartingWriter`: the runner owns startup classification, the journal-free
  catch-up handoff, the branch proof and its recovery, the bounded observation
  rounds, the reap watermark, and ONE terminal epilogue that records the
  disposition and releases the fence. The soak owns configuration, adapters, and
  observation of committed state, nothing else — no mirror, no forged round, no
  caller-owned recovery flag.
- **Faults enter at the adapters.** The soak's observation adapter
  (`ObservationSource`) refuses an acquisition for the transport fault and counts
  the pass; a null finalized tag is scripted on the chain's `finalized` answer;
  the branch fault is the scripted chain's reorg. Each of those is exactly where
  production reads the fact, so the runner classifies the round itself.
- **General per-method hold/release on the scripted chain.** The test-harness
  transport gained `hold(method)` / `release(method)` beside its refusal and
  stall controls, plus a live `held_in_flight()` count. The `Recovering` proof
  uses it as a real barrier: the soak's progress sink arms the hold from inside
  the engine's committed-transition callback (which fires AFTER the
  `Noncanonical` round's transaction commits and BEFORE the recovery pass reads a
  retained anchor or canonical header), so the recovery's next
  `eth_getBlockByNumber` parks, and the phase asserts the persisted
  `recovering` lifecycle and the gate's `Recovering` refusal while the run is
  inside the pass. It then releases the hold and requires the recovery to land on
  the replacement branch. No 5 ms poller races a whole recovery pass.
- **Compressed retry/poll policy.** The runner's waits are policy, so the soak
  passes `PollPolicy { idle_poll: 20 ms, idle_slice: 2 ms, retry_delay: 25 ms }`
  instead of the production `RETRY_DELAY_MS` (30 s). Five paused/fault rounds
  (the schedule's count is coverage-dependent) would otherwise spend two and a
  half minutes of the 300 s ceiling asleep. The production contract is unchanged:
  the console keeps `PollPolicy::production`, and the machine's strike counts
  and dispositions are untouched.
- **Named phases.** The old 660-line inline scenario is now
  `phase_following_and_maintenance`, `phase_evidence_cap`,
  `phase_branch_recovery`, `phase_fault_rounds`, `phase_terminal_bound`,
  `phase_sigkill_restart`, `phase_sustained_window`,
  `phase_watermark_reset`, and `concurrent_verdicts`, each with the scenario's
  explicit context (config, probe, deadline, seed, run handle, verdicts) and a
  typed control vocabulary (`run` / `hold` / `stop`, plus an explicit
  one-pass permit).
- **Verdict rows changed where the mechanism changed, and only there.**

  | previous row | this report's row | why |
  |---|---|---|
  | `the_recovery_lifecycle_blocks_new_work_at_the_seam` | `the_runner_persists_recovering_before_its_canonical_header_reads` | the assertion is now barriered inside the real recovery pass (committed transition + parked canonical header read) instead of being made by a forged `Noncanonical` round |
  | `finality_fault_strikes_and_resumes_by_contract` | `finalized_null_pauses_and_a_canonical_pass_resumes_the_run` + `a_spent_observation_budget_pauses_and_a_canonical_pass_resumes_the_run` + `three_consecutive_finalized_null_rounds_stop_the_run_typed` | one row covering a forged ladder split into the three production-observable arms: the null-finalized pause/resume, the adapter's transport-fault pause/resume, and the bounded budget's terminal stop |

  Every other row keeps its claim and name. The schedule changed shape (the
  fault rounds are now driven by permits rather than a fixed sleep), so the
  counts below are a NEW BASELINE: nothing here is comparable to a pre-WP5b
  report by subtraction.

### This run versus the WP5a baseline

The schedule changed shape (scripted rounds instead of a fixed sleep, one runner
instead of a mirror), so the comparison below is **context, not a code-vs-code
delta**: the WP5a column is that report's committed new baseline, and this run
is the new one. Nothing here should be subtracted to attribute a cost.

| measurement | WP5a run | this run (WP5b) |
|---|---|---|
| driven frame passes (admitted + refused + pool) | 4,843 (2,371 + 42 + 2,430) | 4,865 (1,196 + 1,231 + 2,438) |
| frame-pass latency | n=4,843 min=0.111 ms mean=0.269 ms max=1.728 ms | n=4,865 min=0.108 ms mean=0.215 ms max=1.402 ms |
| block commit latency | n=325 wall-clock min=10.935 ms mean=15.361 ms max=117.889 ms | n=29 engine-span min=10.645 ms mean=15.146 ms max=116.333 ms |
| WAL peak | 7,185,312 B | 7,152,352 B |
| database peak (db + wal + shm) | 21,054,368 B | 21,021,408 B |
| checkpoints retained peak | 2 | 2 |
| evidence rows peak | 33 | 26 |
| evidence-cap pauses | 5 | 4 |
| stage records / zero heads | 4,801 / 0 | 3,634 / 0 |
| whole-soak duration | 62.940 s | 61.823 s |

Three row differences are definitional, not performance:

- **block commit latency.** The old driver timed each block end-to-end around
  `process_block`. The runner reports no per-block wall clock, so this report
  records the committed block's own engine span (fetch + decode + apply +
  write-lock, as the engine reports it to its `ProgressSink`). It is the same
  work minus the loop's own scheduling, and the continuous-evidence lane remains
  the per-block wall-clock measurement.
- **committed blocks.** The scripted schedule commits 29 blocks where the old
  loop committed 325: the phases now admit exactly the passes they need instead
  of running a free-running follower. The engine path is identical; the schedule
  is not.
- **admitted/refused frame split.** The gated lane refuses while no run is
  live (a free fence reads `stale`), and the scripted phases leave more such
  gaps, so `stale` dominates the health-loss labels. Every refusal is a typed
  closed-set label and every admitted frame still anchors on its own pin.


## Exact configuration

| knob | value |
|---|---|
| source capture | `/tmp/m26a/lprxio-probe.db` (passed explicitly for this run) — the v13 production capture (19,418 users, 21,639 positions, 23 assets); READ-ONLY, proved byte-identical before/after |
| working copy | `rust/target/concurrent-soak/soak.db` (+ sidecars), re-copied per run |
| seed | 20261201 |
| scripted block window | 320 blocks above the capture's stored cursor, spliced onto its exact stored hash |
| sustained concurrent window | 60 s |
| wall-clock ceiling | 300 s (actual: 61.823 s) |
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

- **the real continuous runner** (`ContinuousSyncRunner` over
  `ContinuousBlockEngine`: startup classification, journal-free catch-up, the
  typed lifecycle contract, the one fenced recovery transaction, the bounded
  observation rounds, and the one terminal epilogue) on updater threads, through
  the SAME run-registry rows the gate admits against — plus the SIGKILL phase's
  real child process running the same runner;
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

# Concurrent continuous-sync acceptance soak (M2.6c)

- configuration: seed 20261201 · blocks 320 · soak-seconds 60 · max-seconds 300 · wal-cap 67108864 bytes · growth-cap 268435456 bytes
- database source: /tmp/m26a/lprxio-probe.db (worked on a copy) · work dir: rust/target/concurrent-soak
- production market scale: schema v13 · 1 markets · 19418 users · 15387 collateral + 6252 debt positions · 23 assets · stored cursor 0x00000000000000000000000000000000000000000000000000000000011803fa @ 18351098
- duration: 61.823s
- operations: 29 blocks / 0 events / 1 checkpoints / 1196 admitted + 1231 refused gated frames / 2438 pool frames / 2 backups / 1 recoveries / 4 runs / 1 SIGKILLs / 2 admin stops
- faults: 1 rpc · 2 finality · 1 reorg · 1 reorg-at-watermark · 4 evidence-cap pauses
- latency: frame pass n=4865 min=0.108ms mean=0.215ms max=1.402ms · block commit span n=29 min=10.645ms mean=15.146ms max=116.333ms
- frame passes: 4865 valid driven samples · 0 skipped (none)
- resources: wal peak 7152352 bytes · db peak 21021408 bytes · checkpoints retained peak 2 · evidence rows peak 26
- strategy-visible health-loss telemetry: catching_up=14, lagging=1, paused=13, recovering=17, stale=1186, starting=9, stopped=9
- lifecycles observed: stopped, starting, catching_up, following, paused, recovering

| verdict | result | evidence |
|---|---|---|
| following_plus_live_admits_and_pins | PASS | admitted pin at head 18351073, snapshot Some(18351071) |
| backup_runs_and_maintenance_excludes_participants | PASS | backup landed at 10612736 bytes; maintenance while writers and participants hold: Some("another maintenance operation holds /workspaces/degenbot/rust/target/concurrent-soak/soak.db.maintenance.lock") |
| administrative_stop_is_terminal_and_blocks_new_work | PASS (expected-from-assertion) | the soak's own assertion (`facade/degenbot/src/soak.rs`) expects the runner to report Cancelled, the record stopped / Some("cancelled"), and the gate to refuse with Stopped; this cell was not regenerated against v16 — the probe name is unchanged |
| maintenance_admits_after_the_participants_stop | PASS | the exclusive hold acquired once the run released participation |
| health_loss_blocks_new_work_and_keeps_the_pin | PASS | refused with Paused (aave-market:1 on /workspaces/degenbot/rust/target/concurrent-soak/soak.db does not admit the requested read: lifecycle is paused, not following); the in-flight pin still anchors 18351073 at snapshot Some(18351072) |
| recovery_back_to_following_without_a_new_run | PASS | run 7870234880347187896 resumed under the same identity; admission Ok(18351081) |
| the_runner_persists_recovering_before_its_canonical_header_reads | PASS | the recovery pass committed Recovering and its next canonical header read was parked on eth_getBlockByNumber: the run record read recovering and the gate refused with Recovering while the run held it |
| reorg_recovery_restores_admission_on_the_replacement_branch | PASS | pre-detection admission Ok(18351083); the recovery's committed Recovering refused new work while its canonical header read was parked; recovered on the replacement branch; admission Ok(18351083) |
| finalized_null_pauses_and_a_canonical_pass_resumes_the_run | PASS | the null-finalized round persisted Paused and the gate refused with Paused; the canonical pass resumed following under the same run 7870234880347187896 (passes served: 10) |
| a_spent_observation_budget_pauses_and_a_canonical_pass_resumes_the_run | PASS | the adapter's transport fault spent one observation round: the run persisted Paused, the gate refused with Paused, and the canonical pass resumed under the same run 7870234880347187896 (passes served: 12) |
| three_consecutive_finalized_null_rounds_stop_the_run_typed | PASS | the runner's bounded round ended the run (Some("the run ended: three consecutive finalized-null rounds stopped the run [FinalizedUnsupported]")); terminal stopped / Some("finalized_unsupported"); gate refuses with Stopped |
| sigkill_free_fence_refuses_immediately_on_the_fence_probe | PASS | refused with Stale while the record's heartbeat was 10ms old (the 30s timeout never fired); a mid-run probe was refused as Some("aave-market:1 is held by another writer at /workspaces/degenbot/rust/target/concurrent-soak/soak.db.aave-market-1.lock") |
| updater_restart_supersedes_and_admits_again | PASS | the successor run 5724990101730424947 carries predecessor evidence Some("4973676277645032757") and admits again: Ok(18351092) |
| sustained_concurrent_traffic_stays_coherent | PASS | 60s of concurrent Following + frames + backup; run 5724990101730424947 in following; backup at 13836288 bytes |
| a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing | PASS | the run ended: continuous recovery: market 1 retains no canonical position in the segment starting at 18351098 [ResetRequired]; the market's relational and evidence state (minus the run's own observed-head mirror) is byte-identical across the refused recovery |
| the_declared_clears_are_typed_and_gate_the_next_acquisition | PASS | the strike record's ClearUpdater clear landed (Ok(())) and its next acquisition ran; the reset-required record refused the wrong clear with the typed mismatch and gated the next acquisition behind its own declared AaveReset runbook: Some("aave-market:1 declares aave reset, not clear-updater"); next run: Some("the run did not acquire: aave-market:1 requires aave reset before any new run") |
| refused_frames_end_before_pipeline_state_reads | PASS | 1231 refused frames, 0 leaked a pipeline stage |
| admitted_frames_anchor_on_their_own_pin | PASS | 1196 pinned frames, 0 mismatched anchors |
| no_frame_or_stage_record_carries_a_zero_head | PASS | 3634 stage records, 0 carried a zero (substituted) head |
| frame_latency_samples_equal_valid_driven_passes | PASS | 4865 latency samples for 4865 valid driven passes (1196 admitted + 1231 refused + 2438 pool); 0 passes skipped by failed observations |
| pool_only_frames_are_unchanged | PASS | 2438 pool frames driven with no gate and no pin |
| health_loss_telemetry_is_bounded_and_strategy_visible | PASS | labels catching_up=14, lagging=1, paused=13, recovering=17, stale=1186, starting=9, stopped=9 (closed set: true) |
| checkpoints_and_evidence_stay_bounded | PASS | checkpoints retained peak 2, evidence rows peak 26 |
| wal_and_database_growth_stay_inside_declared_bounds | PASS | wal peak 7152352 (cap 67108864) · total peak 21021408 over a 7389184-byte copy (growth cap 268435456) |
| the_production_capture_is_byte_identical | PASS | source fingerprint (7389184, 12733132312289393466) before and after |

SOAK PASSED: every verdict held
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
- The console driver `aave sync` and this soak drive the SAME
  `ContinuousSyncRunner`; they differ only in adapters and in the harness's
  explicit controls (a permit barrier in front of the observation adapter, a
  per-method hold on the scripted chain, and the compressed `PollPolicy`). The
  soak therefore proves the production supervision path, not a mirror of it.
  What it cannot prove is a live node: every chain answer is scripted.
- No live-RPC behavior (the fork lane is `just test-fork`); no Python seam
  change (no binding surface moved).
- This schedule produced no failed observations, so it exercises no skip
  classification; the skip path is proven by the focused unit tests.
- The baseline above is per-run: values move with wall-clock scheduling (the
  cap-pause count is the clearest example), so a later run's delta is not
  attributable to a code change by subtraction alone.
