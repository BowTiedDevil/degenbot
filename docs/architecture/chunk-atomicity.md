# Chunk atomicity — one connection, one transaction, one durability point

The invariant both updaters (pool and Aave) are built around, why it is structural rather than disciplined, and where each layer enforces it. Cited from `degenbot-pool-updater`, `degenbot-aave`, `degenbot-db`, and the PyO3 updater entry points.

## The invariant

**One `rusqlite::Connection`, one `Transaction` per chunk.** Every write a chunk performs — the relational apply, per-pool cursors and coverage in `pool_sync_cursors`, event receipts in `pool_sync_event_receipts`, the durable discovery state in `exchange_discovery_state` (independent genesis claim plus canonical-hash scan frontier), registry mirrors, and held fences — travels through that one transaction, and its commit/drop is the single point of durability.

Three properties follow, and they are the acceptance criteria the updaters are tested against:

1. **Atomicity.** A chunk either commits whole or not at all. Any `?` early-return (a `UNIQUE` violation, a decode failure, a verification red) leaves the caller's `Transaction` uncommitted; it drops; the whole chunk reverts.
2. **Restart-invariance.** Per-pool cursor/coverage rows and the exchange scan frontier are stamped INSIDE that transaction. A rolled-back chunk never advances them, and a restart resumes from the persisted per-pool cursors — no skipped blocks, no partial commit.
3. **Idempotent re-run.** The coordinator derives each pool's next block from its persisted cursor and the durable scan frontier, so a committed range is never re-processed.

## The hazard this replaces

An earlier per-`#[pyfunction]` seam opened a SECOND writeable handle per call and committed on its OWN connection while a chunk's write transaction was open on the same file. It was empirically proven to silently corrupt: a re-fetch through another handle's view, silently lost writes, and no `SQLITE_BUSY` serialization to blame. The "one state owner" invariant was violated, and the damage was invisible until a downstream comparison went non-deterministic.

A second, quieter hazard: a committed database holds ONLY fully-verified values committed at chunk boundaries. Debugging or diagnostic work must never edit, patch, coalesce, or hand-fix a value in a committed database in place — any such edit breaks the chunk-boundary invariant and silently poisons the baseline, because every downstream compare then measures an artifact nobody re-derived. Experiments run against a throwaway temp database; the verified baseline is rebuilt by re-driving from genesis, never by mutating it.

## The structural form

### One connection per write arm

Every write arm carries its SQL in exactly one body: the `_on_conn` form, which takes a borrowed `rusqlite::Connection`. A chunk loop owns one connection inside one `Transaction` (a `Transaction` derefs to `Connection`) and calls `_on_conn` forms on it. The `&self` forms serve one-shot callers: each locks the shared connection for the call and delegates to the `_on_conn` body. **No write arm opens a connection or manages transaction scope on its own.**

Both forms of an operation are generated together by the `conn_writer!` macro from one parameter list — the `_on_conn` body is written once and the `&self` wrapper is derived from it — so the two surfaces cannot drift apart, and only `_on_conn` carries the operation's semantics and errors.

The chunk loop calls `_on_conn` on its OWNED connection rather than re-locking: the connection `Mutex` is non-reentrant, so a re-lock from the chunk task would deadlock rather than nest.

### Read connections stay read-only

ADR-070 binding #2: every READ connection opened by `degenbot-db` sets `query_only=on`. Writers use `open_for_writes` / `open_in_memory_for_writes` — the same pragmas and schema sequence, without `query_only`. A write attempted on a read-only handle fails at the SQLite layer (`attempt to write a readonly database`), surfaced as a typed error, rather than being half-supported.

### The transaction boundary: read and compute OUTSIDE it

The coordinator (`run_exchange_sync` / `PoolSyncCoordinator`) completes each
snapshot batch or bounded catch-up scan before its atomic commit and verifies
the selected canonical head/pin before committing. Zero RPC round trips — and
none of the planned pools' map `SELECT`s — sit between `transaction()` open and
commit/drop:

1. The read pass computes each in-scope pool's map from the COMMITTED database
   state, and the apply persists that plan's delta. One derivation per pool, so
   the gated artifact IS the persisted artifact. A chunk-new pool's plan carries
   the sentinel `pool_id` 0 (no row existed at plan time) and the apply keys it
   to the id its own upsert assigned inside the transaction.
2. The caller's per-pool cursor compare-and-swap rides the same transaction
   (`degenbot_db::sync::PoolChunkTx`), so a cursor that moved under the chunk
   refuses the whole commit instead of stamping a stale range.

### Verification placement

The composed coordinator step owns canonical head/pin/frontier verification; a
red verification writes zero rows and leaves cursors unadvanced. Optional
market-wide or per-pool on-chain-truth checking is a coordinator commit guard or
the post-run `pool verify` spot check, never a second pool engine or separate
follow loop.

## Per-family notes

**Pool updater.** One coordinator commits every pool step through the
one-transaction contract: `run_exchange_sync` / `run_exchange_forever` behind
`pool update` commit each snapshot batch or bounded catch-up scan chunk atomically
at one verified coordinate, with per-pool snapshot/synced-through cursors and
receipts. Legacy exchange markers are metadata only; no second pool engine or
exchange-wide liquidity stamp remains. The coordinator's progress truth is
per-pool `pool_sync_cursors`, coverage, event receipts, and the exchange scan
frontier; fixture doors may keep exchange marker fields as metadata.

**Aave.** The chunk's projection writes travel through `updater::apply_canonical_deltas` over the chunk's `degenbot_db::sync::AaveChunkApply` — a typed surface over the one transaction the catch-up or continuous chunk opened. Identity rows the projections need are interned synchronously by the chunk seed inside that same transaction, so a rollback removes them with the rest of the chunk.

## Unified pool-sync contract (implemented)

One coordinator step serves both run policies (`UntilTarget` one-shot
`pool update`; `Forever` continuous follow) with one durable hash-bearing
per-exchange scan frontier distinct from per-pool coverage. Each step commits
family rows + per-pool cursors/coverage + receipts + the scan frontier
atomically; canonical head/pin/frontier verification is mandatory. Writer fences
and run records are single-writer exclusion and maintenance only. Reorg
invalidation is per-pool `ResnapshotRequired`; post-target creations stay durable
pending work. Shared Aave continuous machinery and shared
fetch/decode/apply/prune/transaction primitives stay.

## Executable evidence

| Contract | Test |
|---|---|
| A chunk commits whole or not at all; a mid-chunk failure rolls everything back | `degenbot-pool-updater` tests `a_v4_batch_commits_its_map_and_its_cursor_together`, `a_refused_v4_family_write_lands_neither_map_nor_cursor`, `v4_event_delta_receipt_and_coverage_commit_together`, and `a_refused_v4_delta_rolls_back_its_receipt_and_coverage` in `tests/coordinator_v4_atomic.rs`; `a_refused_family_write_rolls_the_batch_back_with_no_cursor_move` and `a_refused_family_apply_rolls_back_the_frontier_with_the_chunk` in `tests/coordinator_sync.rs` |
| At most one writer connection exists per chunk (the two-writer hazard cannot return) | `degenbot-pool-updater` tests `second_writer_is_refused_before_any_rpc_or_projection_write` and `multi_exchange_run_acquires_sorted_guards_one_run_identity_and_refuses_a_peer` in `tests/coordinator_run_contract.rs`; `a_held_scope_fence_refuses_a_second_writer_and_admits_it_when_released` in `degenbot-db/tests/sync_fences.rs` |
| A coordinator canonical verification red writes zero rows and leaves the cursor unadvanced | `a_head_hash_read_error_leaves_receipt_cursor_and_family_rows_untouched`, `a_head_only_hash_mismatch_leaves_receipt_cursor_and_family_rows_untouched`, `canonical_hash_error_writes_no_delta_receipt_or_coverage`, and `coverage_refusal_rolls_back_family_rows_and_receipts` in `degenbot-pool-updater/tests/coordinator_v4_atomic.rs`; `a_noncanonical_bounded_through_refuses_commit_without_invalidation` and `a_head_verification_failure_marks_no_pool_for_resnapshot` in `tests/coordinator_sync.rs`; the Aave verification probes |
| The relational apply's `_on_conn`/`&self` pair cannot drift | the generated-form tests beside `conn_writer!` in `degenbot-db` |

## Owner

- **Maintainer:** the `degenbot-pool-updater` owner for the shared chunk machinery and the pool engine; the `degenbot-aave` owner for the Aave chunk's apply surface; the `degenbot-db` owner for the connection/transaction substrate and the `_on_conn` seam.
- **Truth of the decisions:** ADR-111 (the one engine per family and its fences), ADR-070 binding #2 (read connections are `query_only`), ADR-105 (block-anchored, event-sourced chain state).
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
