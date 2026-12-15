# Chunk atomicity — one connection, one transaction, one durability point

The invariant both updaters (pool and Aave) are built around, why it is structural rather than disciplined, and where each layer enforces it. Cited from `degenbot-pool-updater`, `degenbot-aave`, `degenbot-db`, and the PyO3 updater entry points.

## The invariant

**One `rusqlite::Connection`, one `Transaction` per chunk.** Every write a chunk performs — the relational apply, every exchange marker and origin, every registry mirror, every held fence, the per-pool `last_update_block` stamp, and the cursor — travels through that one transaction, and its commit/drop is the single point of durability.

Three properties follow, and they are the acceptance criteria the updaters are tested against:

1. **Atomicity.** A chunk either commits whole or not at all. Any `?` early-return (a `UNIQUE` violation, a decode failure, a verification red) leaves the caller's `Transaction` uncommitted; it drops; the whole chunk reverts.
2. **Restart-invariance.** The exchange cursor is stamped INSIDE that transaction. A rolled-back chunk never advances it, and a restart re-processes exactly the range it did not commit — no skipped blocks, no partial commit.
3. **Idempotent re-run.** The driver derives each scope's next block from its persisted cursor, so a committed range is never re-processed.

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

In the forward chunk engine (`run_pool_sync`), the per-pool `O(map)` compute and the pre-commit verify RPC run BEFORE the chunk transaction opens. The coordinator (`run_exchange_sync`) completes each snapshot or bounded catch-up scan before its atomic commit and canonical-verifies the selected head/pin before committing. Under both engines, zero RPC round trips — and none of the planned pools' map `SELECT`s — sit between `transaction()` open and commit/drop:

1. The read pass computes each in-scope pool's map from the COMMITTED database state, and the apply persists that plan's delta. One derivation per pool, so the gated artifact IS the persisted artifact. A chunk-new pool's plan carries the sentinel `pool_id` 0 (no row existed at plan time) and the apply keys it to the id its own upsert assigned inside the transaction.
2. The caller's cursor compare-and-swap rides the same transaction (`degenbot_db::sync::PoolChunkTx`), so a cursor that moved under the chunk refuses the whole commit instead of stamping a stale range.

### The forward engine's pre-commit gate is unconditional

In the forward chunk engine (`run_pool_sync`), every chunk's planned maps are compared against on-chain truth BEFORE its transaction opens. There is no switch that skips it. The market-wide interval/completion policies (`verify_all_*`) are ADDITIONAL checks over the whole in-scope market, never a substitute for the per-chunk gate.

A verification RED never opens the transaction. The observable contract is a triple, and the verification-gate probes assert exactly this triple: the typed verification error is raised, **ZERO rows are written**, and **the cursor is unadvanced**. The coordinator (`pool update`) does not run this planned-map gate and refuses `--verify-all`; it verifies the canonical head/pin before each snapshot or catch-up commit and derives completeness from per-pool cursors. `pool verify` remains the post-run spot check for a coordinator run.

## Per-family notes

**Pool updater.** Two validated engines commit through the one-transaction contract: the coordinator (`run_exchange_sync` / `PoolSyncCoordinator`, behind `pool update`) commits each snapshot batch or bounded catch-up scan chunk (`CATCH_UP_SCAN_CHUNK_BLOCKS = 100_000` blocks) atomically at one verified coordinate, with per-pool snapshot/synced-through cursors and receipts; the retained forward chunk loop (`crate::backfill::run_pool_sync`, behind `pool sync` and Python `run_pool_update`) owns the exchange fences, stored-cursor classification, the stopping policy's authoritative observation, and the one transaction per chunk for already-initialized exchanges. The shared chunk machinery owns the decoded chunk inputs, per-pool planned maps, relational apply, read pass, and pre-commit verify used by the forward engine. The provider-injected `run_pool_update` states one `PoolSyncSpec` over the run's own write handle for that forward engine; cold start belongs to the coordinator, and the forward engine refuses an uninitialized exchange with `ColdBootRequired` instead of bootstrapping it.

**Aave.** The chunk's projection writes travel through `updater::apply_canonical_deltas` over the chunk's `degenbot_db::sync::AaveChunkApply` — a typed surface over the one transaction the catch-up or continuous chunk opened. Identity rows the projections need are interned synchronously by the chunk seed inside that same transaction, so a rollback removes them with the rest of the chunk.

## Unified pool-sync contract (deferred; ADR-119 amendment 2026-12-15)

The unified target is one coordinator step with two run policies (`UntilTarget`
one-shot `pool update`; `Forever` continuous `pool update --follow`) and one
durable hash-bearing per-exchange scan frontier, distinct from per-pool coverage.
Each step commits family rows + per-pool cursors/coverage + receipts + the scan
frontier atomically; canonical head/pin/frontier verification is mandatory.
Optional on-chain-truth verification, if retained, is a shared coordinator commit
guard (red writes zero rows, cursor unadvanced) or post-run `pool verify`, never
a second engine. Writer fences and run records are single-writer exclusion and
maintenance only, never liquidity authority. Reorg invalidation is per-pool
`ResnapshotRequired`; `UntilTarget` counts only pools discovered at or before
the target for completion, while post-target creations stay durable pending work
for the next invocation/follow. The two engines described above remain in the
tree until ADR-119 U11's cutover lands; at cutover the pool-only forward
follower, exchange-marker restart semantics, old branch/follow fences/modes and
the `ColdBootRequired` command split retire, while shared Aave continuous
machinery and shared fetch/decode/apply/prune/transaction primitives stay.

## Executable evidence

| Contract | Test |
|---|---|
| A chunk commits whole or not at all; a mid-chunk failure rolls everything back | `degenbot-pool-updater` tests `chunk_atomicity_contract.rs` |
| At most one writer connection exists per chunk (the two-writer hazard cannot return) | `degenbot-pool-updater` tests `no_duplicate_writer_contract.rs` |
| A forward-engine verification red writes zero rows and leaves the cursor unadvanced | the verification-gate probes in the pool-updater and Aave suites |
| The relational apply's `_on_conn`/`&self` pair cannot drift | the generated-form tests beside `conn_writer!` in `degenbot-db` |

## Owner

- **Maintainer:** the `degenbot-pool-updater` owner for the shared chunk machinery and the pool engine; the `degenbot-aave` owner for the Aave chunk's apply surface; the `degenbot-db` owner for the connection/transaction substrate and the `_on_conn` seam.
- **Truth of the decisions:** ADR-111 (the one engine per family and its fences), ADR-070 binding #2 (read connections are `query_only`), ADR-105 (block-anchored, event-sourced chain state).
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
