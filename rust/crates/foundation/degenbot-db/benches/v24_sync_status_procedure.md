# v24 sync-status benchmark procedure (Q3DRQE)

This procedure is the frozen, reproducible measurement contract for selecting
the v24 `exchange_sync_status` index/view shape. It is embedded in the
`v24-mandatory` content digest together with `benches/v24_mandatory_arm.sql`
and the harness source; do not edit it after recording the baseline artifact.

## Fixture (checked-in generator + seed)

- Seed: `exch-v24-status-bench-seed-1` (deterministic formulas in the harness).
- Base schema: frozen released v23 baseline `V1_BASELINE_DDL` plus the private
  `_degenbot_db_schema_version` stamp at 23. No v24 objects exist in the base.
- Shape (production-shaped, total cursors = 3,530,153):
  - Exchange 17 (chain 8453, `uniswap_v4`, active): 3,200,000 managed-V4
    subjects with cursors across 16 pool managers, all live
    (`ready`=3,166,000, `catching_up`=34,000), coordinates distributed across
    blocks.
  - Exchange 16 (chain 1, `uniswap_v4_write_cohort`, active): 250,000
    managed-V4 subjects with cursors, all live (`ready`=240,000,
    `catching_up`=10,000); the coordinator bulk coverage-advance write cohort.
  - Exchange 18 (chain 8453, `uniswap_v4_pending`, inactive): 50,000 managed-V4
    subjects with cursor state `discovered` (v23 spelling; migrated to
    `pending`) and 5 cursor-less managed-V4 pool+manager rows.
  - Exchange 1 (chain 1, `uniswap_v3`, active): 20,000 V3 pools with cursors in
    every state (`ready`=18,000, `catching_up`=1,000, `discovered`=500,
    `snapshotting`=200, `resnapshot_required`=300) plus 20 cursor-less V2/V3
    pool rows.
  - Exchange 3 (chain 8453, `uniswap_v2`, active): 10,000 V2 pools with cursors
    in every state (8,000/1,000/500/200/300) plus 10 cursor-less V2/V3 rows.
  - Exchanges 2,4,19,20 and empty/configured 6..15 cover discovery shapes
    (scanned+claim, scanned-only, claim-only, frontier-unavailable, never
    scanned), cursor-less V2/V3 and managed-V4 rows, and small ready/catching/
    pending/snapshotting/resnapshot cohorts.
  - `updater_run_registry` carries run records for configured pool-exchange
    projections and an orphan projection key.
- The fixture file is written outside the repository (default
  `/tmp/degenbot-v24-sync-status-bench/base_v23.db`), VACUUMed in DELETE
  journal mode, hashed with SHA-256, and never checked in.

## Host and repetitions

- Reference host class: 4 vCPU, 8 GiB RAM, local SSD. The exact observed host
  (CPU model, logical CPUs, memory, kernel, filesystem, profile) is recorded in
  the artifact.
- Every benchmark phase uses 1 warmup repetition followed by 5 measured
  repetitions. Reported latency is the median of the 5 measured samples and
  p95 by nearest-rank (ceil(0.95*n)-1, i.e. the max of 5 samples).
- Timing is wall-clock milliseconds around the operation; migration/read/write
  phases run in fresh child processes so peak RSS (VmHWM from
  `/proc/self/status`) is isolated per phase.

## Arms and content digest

- `v24-mandatory`: the immutable mandatory v23->v24 migration SQL snapshot
  `benches/v24_mandatory_arm.sql` (discovery-state DDL/backfill, cursor rebuild
  with pending CHECK and the two existing cursor indexes, exchange contraction,
  legacy frontier drop, mandatory subject-union view, stamp update). Its content
  digest covers that SQL file, this procedure, and the harness source, and is
  recorded before any candidate is evaluated.
- `v23-write-control`: baseline commit
  `06d883b0d485570a83b4ac2c85b4de80bb0ba64e` schema (frozen `V1_BASELINE_DDL`,
  no v24 migration) used only for write-control metrics.
- Candidate arms (all migrate the pinned fixture from v23):
  1. `subject_indexes`: mandatory view + `ix_pools_exchange_id` and
     `ix_pool_managers_exchange_id`.
  2. `summary_current_view`: mandatory view +
     `ix_pool_sync_cursors_exchange_summary` covering summary index.
  3. `narrow_current_view`: mandatory view + narrower
     `ix_pool_sync_cursors_exchange_state_only (exchange_id, state)`.
  4. `optimized_summary_subject`: restructured `exchange_sync_status` view +
     subject indexes + summary index (existing exchange_state and
     exchange_coverage retained).
  5. `consolidated_partial_summary_replaces_coverage`: restructured view +
     subject indexes + a partial covering summary index
     `ix_pool_sync_cursors_exchange_summary (exchange_id, state, snapshot_block,
     synced_through_block) WHERE state IN ('catching_up','ready')` replacing the
     redundant `ix_pool_sync_cursors_exchange_coverage` (exchange_state retained
     for non-live counts and live-ID scans).

## Metric definitions and budgets

- Migration: fresh copy of the 3.5M-row v23 fixture; timed connection open/
  PRAGMAs + mandatory SQL + candidate patch + stamp update + commit; WAL
  checkpoint truncate after timed commit; DB size = main + wal bytes after
  checkpoint. Optional build = timed candidate index/view patch inside the tx.
- Read: raw `exchange_status_on` SELECT over `exchange_sync_status ORDER BY
  exchange_id` (1 warmup + 5 measured, warm page cache) plus filtered
  `WHERE exchange_id=17`; `EXPLAIN QUERY PLAN` recorded and checked for no full
  table scans (`SCAN` without index) of `pools`, `managed_pools`, or
  `pool_sync_cursors`. After landing, the production
  `read_exchange_status(path, 8453, Some("uniswap_v4"), now)` path is probed
  the same way. Budget: warm p95 <= 500 ms, bounded RSS.
- Write control/arms: coordinator-equivalent bulk coverage-advance transaction
  on exchange 16's 250,000 live cohort (live-ID reads, ownership counts,
  probes, receipt retention delete, set-based UPDATE) and production-width
  8,192-subject snapshot batches (begin tx + commit tx, 1 warmup + 5 measured
  on exchange 18's pending cohort), WAL bytes per commit measured with
  `wal_autocheckpoint=0` and `wal_checkpoint(TRUNCATE)` before each commit,
  timestamp state spelling `discovered` for v23 control and `pending` for v24.
  Both v23 control and every candidate are VACUUMed in DELETE journal mode on
  their own write copy in a separate preparatory step before the timed write
  child (outside all timed windows) so physical page layout cannot mask
  index-shape effects and preparatory memory is not attributed to write RSS.
  Budgets vs v23 control: median/p95 latency and WAL bytes per commit within
  10%, peak RSS within 10%.
- Migration/storage budgets vs mandatory arm: optional index/view build p95
  <= 2x mandatory arm median migration time; total migration median <= 60 s;
  added storage (selected DB size - mandatory DB size) <= 10% of the mandatory
  pre-optional-index DB file size.
- Selection: hard budgets must all pass; ties broken by lowest warm read p95.

## Reproduction

```
just bench-v24-sync-status --stage baseline \
  --work-dir /tmp/degenbot-v24-sync-status-bench \
  --artifact rust/crates/foundation/degenbot-db/benches/v24_sync_status_benchmark.json
just bench-v24-sync-status --stage candidates \
  --work-dir /tmp/degenbot-v24-sync-status-bench \
  --artifact rust/crates/foundation/degenbot-db/benches/v24_sync_status_benchmark.json
just bench-v24-sync-status --stage probe \
  --work-dir /tmp/degenbot-v24-sync-status-bench \
  --artifact rust/crates/foundation/degenbot-db/benches/v24_sync_status_benchmark.json
```
