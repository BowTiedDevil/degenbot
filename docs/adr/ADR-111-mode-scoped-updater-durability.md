# ADR-111: Updater durability is one engine — a journal-free advance below the finalized watermark, evidence above it

**Status: accepted, and amended 2026-12-04 into accepted design whose implementation is pending (milestone one complete and accepted at M1.8n — M1.7a-M1.7k, M1.8a-M1.8l, M1.8m1-M1.8m4, M1.8m's raw production door closure, M1.8o's reset clear, M1.8p's console exits, M1.8q's read-only status, and M1.8n's acceptance rehearsal; milestone two — continuous Aave sync — is complete and accepted (recovery, market-scale benchmark validation, Aave current-state strategy activation, and the concurrent acceptance soak complete at cards `LPRXIO`, `TZWSTD`, `GERUB2`, and `6B3BAT`; epic `S5PQFM` closed); D12, the identity-evidence vocabulary, is implemented at card `LPRXIO`; WP5b consolidated the console, the concurrent soak, and the evidence lane's canonical reference pass onto the one reusable runner at `FTUL7Z`; the 2026-12-04 amendment replaces the mode-scoped engine with one engine per family and `update`/`sync` as stopping policies on it — accepted design, implemented by epic `YOCYZH`'s later cards `IMFA7P`, `HVVLV4`, `OAATZ7`, `JBG5LY`, `QC2CKB`, `GYR56F`, and `RVGIA4`). Amended 2026-12-15: the pool-only follow engine retirement is governed by ADR-119's unified pool-sync amendment; shared Aave continuous machinery is retained.**

**Amendment (2026-12-15) — pool-only follow retires, shared Aave durability stays.** ADR-119's 2026-12-15 unified contract supersedes the pool-only side of the 2026-12-04 "pool sync is first class" clause: the legacy pool forward follower, exchange-marker restart semantics, old follow fences/modes, and the old cold-start refusal command split retire per ADR-087 under ADR-119's U11 cards. This record's shared Aave continuous machinery remains: `ContinuousSyncRunner`, continuous recovery/evidence/checkpoint/caps, Aave reset/backfill, shared fetch/decode/apply/prune/transaction primitives, and the `ProjectionWriterGuard`/run registry as single-writer exclusion only. D12 identity evidence is unaffected.
(2026-11-27; ergo task `JKBOLA`; implementation epic `S5PQFM`, through M1.8q.) Builds on
[ADR-105](ADR-105-block-anchored-event-sourced-chain-state.md) (exact lineage, position-aware
projections, projection persistence), [ADR-070](ADR-070-updaters-are-the-sole-db-writers.md)
(updater-owned writes), [ADR-068](ADR-068-updater-golden-capture-replay.md) (recorded updater
coherence), and [ADR-106](ADR-106-pinned-snapshot-atomic-backup.md) (pinned backup).

**Amendment (2026-12-04) — one engine, not two modes.** A grill-with-docs design interview
(2026-12-04, Q1-Q31, epic `YOCYZH`) replaced the two-arm decision this record made. The clause map:

| Clause | Now |
|---|---|
| D1-D4 | restated: one engine per family with `update` and `sync` as stopping policies on it, one cursor axis, THE RULE, and one stop |
| D5, D6 | retained as the follow phase: exact one-block progress and finality-bounded evidence |
| D7 | collapsed to `ColdBoot -> Continuous`, plus the adoption rule for the markers already in the field |
| D8 | retained with ONE lifecycle; `ModeMismatch` and the manual subset die with the arms |
| D9, D10, D12 | retained; their mode names read through the unified engine (D10) |
| D11 | amended: pool sync is first class, and no run repairs what it cannot prove |
| D13-D15 | new: the trust posture, the failure posture, and reset's narrowed role |

This amendment is **accepted design, not code**. Every clause below states the unified engine the
epic's implementation cards build:

| Card | Title |
|---|---|
| `IMFA7P` | Unified runner: bounded update and the one rule |
| `HVVLV4` | Pool sync on the unified runner |
| `OAATZ7` | Map module: one state machine, two feeders |
| `JBG5LY` | Map verification gates, both families |
| `QC2CKB` | Disaster doors: per-exchange pool reset |
| `GYR56F` | Cutover: swap the verbs, delete the backfill arm |
| `RVGIA4` | Acceptance: zero-backfill online |

Until `GYR56F` cuts over, the tree runs the mode-scoped engine the implementation history below
records; `RVGIA4` is the acceptance demonstration that follows it, and where this record and the code
disagree the code is right (the ADR index's rule).

**Amendment (2026-12-05) — a pre-cutover record is readable, refused by runs, and cleared by the
doors.** The `RVGIA4` measurement found the cutover's boundary had closed every door that remedies
the state it refuses (task `INUYM4`). `Mode::Backfill` stays deleted as a runnable mode —
`Mode::ALL` remains `[Continuous]`, the schema column and its CHECK remain, and a run still refuses
loud with `SyncError::Unknown { field: "mode", .. }`. Three clauses keep the record it leaves
readable and remediable:

- **What a record stores is a lenient read.** The registry renders the stored mode as a historical
  rendering (`RecordedMode::Historical`), like the kept
  `StopReason::{TargetAboveAllowedCeiling, ModeMismatch}` and `CursorOrigin::Forward` arms, so the
  read-only status snapshot reports the row and returns, the D10 guarded clear acts on the record's
  identity, and both resets' previews and purges open.
- **Whether a run advances is the strict boundary.** Acquisition refuses a record whose stored mode
  this binary cannot run, unchanged, as `SyncError::Unknown`.
- **A door clears it and never re-governs it.** Both resets acknowledge a record storing a
  non-runnable mode inside their own purge transaction — its disposition and declared clear are not
  consulted, because a dead record declares nothing a run can honour — and
  `database clear-updater` acknowledges it directly. The acknowledgement pins the version it
  produces, the stored mode is never rewritten, and a satisfied acknowledgement is what admits the
  next run.

**M1.8n acceptance.** Milestone one is accepted: every plan-section-11.1 requirement maps to named executable evidence in
[docs/updater-durability-acceptance.md](../updater-durability-acceptance.md). M1.8n re-audited that map against behavior — every referenced test resolves to a real function in the tree, the reset-clear -> next-acquisition pair, every `database status` and console exit class, and the no-RPC/no-maintenance-hold proofs were re-run green, and the migration/compact/participant/reset rehearsals were re-measured — and ran the whole gate ladder green (`just test`, `just test-rust-ci`, `just pre-push`, `just check-rust-binding-no-default`, `just test-rust-binding-no-default`). At that acceptance milestone two was unimplemented: no `aave sync` command, no `StartingWriter::catch_up`, and no continuous recovery-evidence schema existed yet.

What was implemented, through epic `S5PQFM`, is the backfill half of the mode-scoped decision:
D1-D4 as the forward-only Aave driver and its atomic typed backfill writer (M1.4c-e, cut over at
M1.4g-l), D7-D9's backfill clauses, and the D10 clause-level partial supersession of ADR-105 at the
M1.4 cards it names. The retired projection-persistence tables are dropped and the delta vocabulary
survives as the forward apply contract (M1.4m).

Milestone one has since landed through M1.6: **M1.5** converted the pool, token, and discovery
families to the typed read and write paths, and **M1.6** covers the bot's held reads, the metadata
capability, and pool strategy policy. **M1.7** has landed its observation-provider injection
(M1.7a), its typed maintenance and backup guards (M1.7b), its guarded `clear-updater` path
(M1.7c), its Aave position-read conversion to policy-marked `Observe` sessions with typed
market and account aggregates (M1.7d), its pool-snapshot conversion to the read-only
chain-family session with per-pool and chain aggregates (M1.7e), its conversion of the
remaining PyO3 row reads to one owned observation-backed `DatabaseChainReader` over chain-scoped
session doors, the seven free raw-read functions retired (M1.7f), and its conversion of Python
pool creation and cursor advancement to atomic backfill chunks (M1.7g): one request is one forward
chunk through `PoolBackfillWriter`, the rows a `PoolCreated` batch decoded and the range end it
reached commit or roll back together, an empty batch advances through an empty chunk rather than
returning without moving, and the raw pool-upsert and standalone exchange-stamp doors are retired
with no shims. M1.7h moved exchange and pool-manager configuration to one typed capability:
`ExchangeConfigWriter` owns a write handle and the shared maintenance hold, writes each operation
in one transaction, creates exchanges at a `cold_boot` start with no marker, and activates them
through a cursor state machine that keeps a resumable claim and refuses ambiguous or inconsistent
progress instead of resetting it — with the three raw configuration functions retired and the
fixtures' direct origin SQL gone. M1.7i moved the Aave fixture generators' synthetic market setup
into one typed capability: `AaveSeedWriter` owns a write handle and the shared maintenance hold
and states the ACTIVE market row, the bootstrap stamp, the warm-boot contract rows, the reserve set
with its revisions and GHO link, and the exact `Forward` claim in one transaction, refusing an
anchor from a chain other than the market's own and proving the stored
`(height, hash, forward)` triple by read-back. It compiles only under the fixture `sql-ledger`
lane, so no production build carries a synthetic-market door. M1.7j converted the cassette
recorder to the same shape: its seed gate restores and re-exports a committed seed through
`AaveSeedWriter`'s transactional codec doors and claims a restored market's exact `Forward`
position through a typed claim that validates the RESTORED row's own chain; its pool lane creates
and activates the exchange through a `sql-ledger`-gated `ExchangeConfigWriter` forward seed that
proves its stored triple; and its Aave harness market — activation through production's own
substrate, the warm boot, the reserves, the GHO discount facts, and the exact cursor — is one
typed fixture value seeded in one transaction by `degenbot-aave`'s default-OFF `fixture-seed`
capability. The last raw fixture helper, `forward::set_forward_cursor`, is deleted, so the
recorder performs no fixture SQL, fixture connection, lock, or transaction; the write-capable
handles it opens supply the typed drivers and nothing else. Real backfill still runs on
`run_aave_backfill` and `run_pool_backfill` and the typed chunk writers, and the
committed seed, cassette, and delta bytes are unchanged — an offline restore/re-export and
cassette replay reproduce them, and a live re-record reproduces the committed seed byte-for-byte.
None of this retires a production door: production activation and its raw `_on_conn` substrate,
the seed codec functions, and the general raw production API remain **M1.8** work. M1.8a is the
read-side step of that retirement and touches no durability door: `degenbot-db`'s `SnapshotDb`
handle is deleted, `DegenbotDb` no longer implements `TickMapDb`, and the tick-map seam survives
only as a consumer trait that `HeldTickMaps` and pool-assembly test fakes implement, reading a
held read's typed doors.

M1.7k converted the last two fixture and bench writers. the former EVM oracle generator states its
recorded exchange's exact `Forward` position through `ExchangeConfigWriter`'s fixture seed, whose one
transaction creates the exchange, states the claim, and proves the stored triple. The facade
`updater_replay_bench` states every harness market the same way the recorders do: the Aave corpus
markets through `AaveCassetteSeedWriter`'s production activation substrate plus their reserves, GHO
link, and exact `Forward` claim, and the pool corpus exchange through the forward seed — each claim
anchored to the header the committed cassette records at `from - 1`. Neither file holds fixture SQL,
a raw fixture connection, a lock, or a transaction; the write-capable handles they open supply the
typed drivers and the statement ledger, and the progress collectors' own locks stay. The benchmark's
deterministic counters, applied deltas, events, and replay-surface assertions are unchanged, as are
the committed capture bytes and the generator's SQL goldens. What remains of milestone one:
the rest of **M1.8** deletes the raw production API and closes the milestone-one gates.

M1.8b narrowed that chunk boundary one level further without touching durability: the relational
apply a pool chunk commits through receives a typed `PoolChunkApply` instead of the chunk's
`Connection`, minted inside the commit after the fence, cursor, and registry preflight. The pool
driver's apply (`apply_chunk_relations`) and the Python chunk doors write pool creation, pool state,
and V3/V4 deltas through its typed methods, so the only writes an apply can make are relational
ones and the cursor, the registry mirrors, and the fences stay the capability's. The single
transaction, the fence reconciliation before and after the apply, the registry-last and cursor-last
ordering, the rollback, and the committed golden streams are unchanged.

M1.8c gave the Aave chunk the same shape. `BackfillChunkTx::commit` and `commit_with` hand the
protocol's apply an `AaveChunkApply` — minted only after the fence reconciliation, the
authoritative-cursor validation, and the registry mirror preflight — over the very transaction the
capability then commits. The value has no constructor, no connection or transaction accessor, and no
SQL text: its typed methods are the chunk apply's asset, configuration, GHO, and position writes,
the reads those writes key (position state, an asset row and its existence, the chain's GHO row),
and the verification pass's position, stkAAVE, and GHO-discount reads. `apply_canonical_deltas` and
the chunk's persist/verify/cleanup stages run over it, and the Aave driver's commit closure receives
it in place of the connection, so the only writes an apply can make are relational ones and the
cursor, the registry mirror, and the fence stay the capability's. The single transaction, the fence
reconciliation before and after the apply, the registry-last and cursor-last ordering, the rollback,
the protocol's own verification-divergence typing through `commit_with`, the canonical delta
streams, the SQL goldens, and the replay counters are unchanged.

M1.8d typed the chunk's preparation window. `BackfillWriter::prepare` mints an
`AavePreparationTx` over a SHORT transaction of its own, only after the held fence, the
authoritative market cursor, and the registry mirror are proved still to name that writer, and it
reconciles the fence a second time before committing — so a stale or superseded run refuses before
anything is written, and a fence replaced during the body rolls the whole window back.
`ChunkSeed::load` now takes that value instead of a locked connection: its market, contract, GHO,
user, position, and collateral-config reads and its ERC-20, asset, user, and position interning all
run through the preparation's typed doors, whose SQL bodies are the write substrate's own. The same
value serves `VerificationReads`, so `process.rs::acquire_truths` loads BOTH of its halves —
the touched-position rows and the market-wide truth rows — through the writer rather than
`db.lock()`.

The three phases stay separate on purpose, in the order the chunk already ran them: the
candidate/reserve-fact RPC, then the seed's own window (committed before resolution begins), then
resolution; and, inside the verification acquisition, the touched rows' window, the touched chain
read, the full rows' window, the full chain read. No window is stretched across an `.await` —
each is one synchronous statement of the driver's future, which is what the workspace's
`clippy::await_holding_lock` denial also backstops — so no rusqlite transaction or connection
guard can cross a chain read, and an empty chunk still opens no window at all. The interning rule
keeps its meaning: a seed that refuses rolls its own identities back, and a seed that commits
leaves only inert identities that a chunk later refusing does not remove (ADR-105 D4).

M1.8e retired the market-lifecycle transactions. `activate_aave_market`,
`deactivate_aave_market`, and `reset_aave_market` now go through
`degenbot_db::aave_lifecycle::AaveLifecycleWriter`, which owns a private write connection and the
EXCLUSIVE maintenance hold and exposes deep operations only: a typed market-target read, `activate`
over a typed seed, `deactivate`, and the whole reset — purge, cold-boot rewind, re-seed, and the
read-back facts — as ONE transaction. The market-existence check, the substrate writes, and the
reset's read-back moved into the database crate; Aave keeps the chain-metadata read (the market name
and the GHO token's metadata) and maps it onto the typed seed. Activation and reset fetch their
metadata before the transaction opens, so no chain read is held across the write, and an unknown
reset id refuses before any RPC — the orders M1.7 and M1.8d already required. The activation seed's
one-transaction body is the only raw entry left, gated to the fixture lane (`sql-ledger`,
`fixture-seed`) because a recorded capture's synthetic market must write its substrate inside its
own seed transaction.

What remains of milestone one: the rest of **M1.8** deletes the raw production API — the `_on_conn`
bodies, `lock()`, and the write-capable handles — and closes the milestone-one gates. No production
caller reads or writes through a raw connection any more. The read-only production readers left this
list at M1.8m1-M1.8m3: the fixture-only raw path is gated to the `sql-ledger` lane (M1.8m1), the
Aave run path composes its fetch spec and its per-chunk fetch facts through one-snapshot
`AaveUpdaterDb` doors while the bot session's address-keyed `AavePositionObserver` reads one market
and one account inside one transaction through `AavePositionReader` (M1.8m2), and the strategy,
Python, bot, example, and benchmark reads answer through `PoolChainReadSession` (M1.8m3).
`cli-core`'s supported-registration seam — the last production writer — left it at M1.8m4, through
the registration capability and `ExchangeConfigWriter` (see below).

What remains is therefore the raw helper bodies the typed doors delegate to (the pool handle's read
doors among them), inventoried rather than deleted — the lifecycle writer delegates to the same
`_on_conn` purge and contract/token/substrate writers; M1.8m (`G3X7HA`) closed the raw production
doors, and M1.8n (`KOYESD`) closed the milestone with the acceptance evidence map.

Writer-internal verification is NOT on that list: the pool chunk's pre-commit gate reads through
the run's handle and the Aave chunk's pre-commit comparison reads through its preparation window
and its apply, both already converted. Neither is the standalone work on either family: the Aave
post-commit verifier reads through `AaveVerificationTx`, and its post-run zero-balance cleanup runs
`AaveUpdaterDb::cleanup_zero_balance_positions` on the write handle (M1.8i); the CLI/Python pool
verifier reads through `PoolDiagnosticTx` (M1.8j), the strategy's connector roster reads through
`PoolChainReadSession::connector_roster` (M1.8k), the console's Aave operational reads and its
guarded clear read through `aave_diagnostics` and `RunRegistry::acknowledge_updater` (M1.8l), the
strategy's token joins, the Python graph build, the settlement example, and the crawl's discovery
source through `PoolChainReadSession` (M1.8m3), and the console's registration and exchange
compositions through the registration capability and `ExchangeConfigWriter` (M1.8m4), and the
console's read-only status snapshot reads every registry record and projection cursor row through
`read_updater_status` with no chain observation and no maintenance hold (M1.8q). What remains is
M1.8n (`KOYESD`, the acceptance rehearsal).

M1.8f converted the cold-boot contract bootstrap. `run/fetch.rs::bootstrap_pool_contracts` still
resolves the `ProxyCreated` roles over RPC — the current-row read, the address-provider log fetch,
each log's exact-anchor validation, and the implementation revision calls all land before any
transaction opens — and it now interns the resolved roles in ONE `BackfillWriter::prepare` window
through `AavePreparationTx::intern_contract_role`, the idempotent contract door the chunk
dispatch's `ContractInserted` arm already takes for the two proxy roles. The window belongs to the
capability that already holds the market's fence, so the bootstrap's insert set is protected by the
same held fence, authoritative cursor, and registry mirror a chunk commit reconciles; it advances
no cursor, writes no registry record, and commits all of a bootstrap's rows or none. Its body is
synchronous and every resolution has already been paid for, so no transaction spans a chain read,
and the completeness re-read that turns a too-small window into `BootstrapFailed` runs after the
window closes. A warm boot — both roles already present — returns before any fetch, so it opens no
window at all. The write stays a bootstrap concern of its own, neither a chunk's preparation nor
the lifecycle capability's; what changed is which capability mints the transaction that carries it.

M1.8g gave the Aave updater its own write handle. `degenbot_db::aave_updater::AaveUpdaterDb`
owns the ONE connection a forward-backfill run writes through: `open` takes
`DegenbotDb::open_for_writes`, and — in the `sql-ledger` lane only — `borrow_fixture` borrows the
instrumented handle a capture suite armed, so a replayed cassette records exactly the statements
the run issues. `BackfillWriter` borrows that handle for its whole lifetime and takes the lock only
inside its own synchronous windows — acquisition, every preparation phase, every chunk commit, and
the terminal stop — so `BackfillWriter::acquire`, `BackfillWriter::prepare`,
`BackfillChunkTx::commit`/`commit_with`, and `BackfillWriter::stop` take no `Connection`, and the
run's entry point is `run_aave_backfill` over the handle rather than `run_aave_backfill_on_db` over
a write-capable `DegenbotDb`. The handle's other doors are typed reads (the market row, the tracked
contract rows, the chain's scaled-token set, the GHO row) and the two registry doors the driver
needs outside a run (the predecessor record a preview refusal names, and the run-less preview
diagnostic itself); it has no `lock`, no connection accessor, and no general execute door, and
`compile_fail` doctests pin all three. The Python seam, the console's `aave update` arm, the replay
bench, the fixture recorders, and every suite now construct one. The typed chunk apply, the
preparation window, the bootstrap interning, the transaction windows, and the registry-last and
cursor-last ordering are unchanged, and the committed cassettes, statement-ledger goldens, DB-dump
goldens, and delta streams reproduce byte-for-byte: only the frame the lock is taken in moved, not
the statements that run under it.

M1.8h gave the pool updater the same handle. `degenbot_db::pool_updater::PoolUpdaterDb` owns
the ONE connection a forward-only pool backfill run writes through — `open` takes
`DegenbotDb::open_for_writes`, and the `sql-ledger`-only `borrow_fixture` borrows the
instrumented handle a capture suite armed — and `PoolBackfillWriter` borrows it for the run's
lifetime, taking the lock only inside acquisition, each chunk commit, and the terminal stop. So
`PoolBackfillWriter::acquire`, `PoolBackfillChunkTx::commit`/`commit_with`,
`PoolBackfillWriter::stop`, and `run_pool_chunk` take no `Connection` and no write-capable
`DegenbotDb`, the native entry point is `run_pool_backfill` over the handle rather than
`run_pool_backfill_on_db`, the coordinator takes the handle it writes through, and the PyO3
V2/V3/V4 and empty-cursor chunk doors open one instead of a `DegenbotDb`. The handle's typed read
doors are the run's OWN reads — the active exchange rows, the per-pool rows and V3/V4 liquidity
computes the read pass plans from, the V3/V4 address, update-state, and tick-map reads the
pre-commit gate collects, and the two registry doors a preview refusal needs — each delegating to
the `_on_conn` body it names and taking the lock only for the duration of that one synchronous
read operation (a door's body may issue several statements inside it; there is no SQLite read
transaction either way); no read holds the connection across an RPC. It has no `lock`, no connection accessor, and no general execute door, and
`compile_fail` doctests pin those three plus the writer's and the chunk's connection parameters.
The fence ordering (multi-scope reconcile, per-exchange cursor compare-and-swap, registry-last),
the rollback contract, the empty-chunk cursor advance, the run's terminal recording, and every
result shape are unchanged; the committed SQL statement-ledger goldens, DB-dump goldens, replay
counters, and the EVM-oracle captures reproduce byte-for-byte, because the reads still ride the ONE
connection the chunk commits on.

M1.8i moved the standalone Aave verification and the post-run zero-balance cleanup onto the same
handle, read-only on the verification side. `AaveUpdaterDb::open_read_only` opens the handle over
`DegenbotDb::open`, so the diagnostic connection is `query_only=on`, takes no fence and knows no
run, and `AaveUpdaterDb::verification` runs a caller's load inside ONE deferred read transaction it
rolls back before returning — which is what lets the Python shell's touched-position and market-wide
verifiers load a coherent row set and then issue their anchor and batch reads with no connection,
snapshot, or transaction held. That value carries the same five `_on_conn` bodies the writer's
preparation window and the chunk apply read, so post-commit verification reads committed state
exactly as the pre-commit gate reads uncommitted state, and no `Observation` is acquired.
`AaveUpdaterDb::cleanup_zero_balance_positions` owns the completion sweep: it takes the lock, runs
the collateral and then the debt zero-balance DELETE in one transaction, commits, and answers the
same `Result<(), DbError>` the deleted standalone helper answered, so the console's `aave update`
arm and the Python seam open the typed handle and spell neither a lock nor a transaction. The
committed cassettes, statement-ledger goldens, DB-dump goldens, delta streams, and replay counters
are unchanged: the statements are the same, only the frame around them moved.

M1.8j moved the standalone pool inspection onto the same handle, read-only.
`PoolUpdaterDb::open_read_only` opens the diagnostic connection (`query_only=on`, no fence, no
run), `PoolUpdaterDb::verification` runs a caller's load inside ONE deferred read transaction it
rolls back before returning, and `PoolUpdaterDb::exchange_resume_cursors` reuses that frame, so
the console's `pool verify` arm and its per-exchange resume snapshot — and the Python
`verify_liquidity_map` seam — load committed state, the pool's full tick map, and the committed
cursor rows with no connection, snapshot, or transaction held across the chain reads that follow.
The diagnostic value carries the same `_on_conn` bodies the pre-commit gate reads, so a
post-commit inspection and a chunk's gate name one statement each, and the verification anchor
stays the caller's choice. The committed SQL statement-ledger goldens, DB-dump goldens, and replay
counters are unchanged: the statements are the same, only the frame around them moved.

**v24 exchange-sync consolidation and resume-snapshot vocabulary cutover.** `exchanges` is now
configuration only (`id, chain_id, name, active, factory, deployer`): the legacy
`last_update_block`, `last_update_block_hash`, `cursor_origin`, and `discovered_from_genesis`
columns are dropped, superseding the pool half of D3's `exchanges.last_update_block` cursor and
the cold-boot marker/activation state machine. Discovery completeness has one home per exchange in
`exchange_discovery_state(covered_from_genesis DEFAULT 0, scanned_block, scanned_hash,
scanned_origin)` with column-preserving upserts and chain-qualified doors; activation writes only
exchange configuration/active/manager rows, and `pool reset` clears the exchange's pools, maps,
discovery state, `pool_sync_cursors`, receipts, and continuous evidence while keeping
configuration. The per-pool cursor store names its initial state `pending` (not `discovered`), and
every non-ready registered subject is `incomplete` (never an aggregate `pending`).
`exchange_resume_cursors`, `ExchangeResumeState`, and the console `PoolUpdateFailure::resume_lines`
derive from the same shared subject union as `exchange_sync_status` (`pools` plus managed-V4 pools
via `pool_managers`, LEFT JOIN `pool_sync_cursors`): a registered subject with no cursor row counts
as `pending`, increments `missing_cursor`, and counts as `incomplete`; the coverage floor is
sticky-unknown (NULL whenever any registered subject is not live or lacks required coordinates)
and `ExchangeResumeState` carries `incomplete` and `missing_cursor` with exact agreement with the
view. The derived `exchange_sync_status` read model and probe-backed `pool status` /
`database status --json` surfaces use the same vocabulary and orphan composition, and `RunRecord::health(probe, None, now_ms)`
ignores inherited cursor lag for pool-exchange and Aave database status. Because the v24 contraction
is irreversible to older binaries, rollback is the verified pre-upgrade `database backup` restored
by normal `degenbot database restore` (REQUIRED `--previous-binary`, automatic golden derivation,
Stage-A/Stage-B validation, fail-closed `PUBLISHED` hold + `database restore --recover`,
`RecoveryRequired`, and the `run_bot.sh` manifest launcher guard); the restore runbook lives in
`docs/cli/database.md`.

M1.8k typed the strategy's connector-roster read, the boot's one remaining chain-wide read. The
whole roster — the V2 species rows, every V3 species' rows, the V4 managed pools, and the
unsupported-family keys — is one `PoolChainReadSession::connector_roster` aggregate inside one
read transaction: the chain head is acquired from the production `ObservationProvider` before that
transaction opens, and the session is dropped before the fork-layout probe, the depth ranker, and
the rank-evidence probe. A boot whose node does not answer still reads its database, exactly as
before, through the separately named unobserved door (`DegenbotDb::read_pool_chain`) — the
observed door keeps its observation argument — and the session then reports that it observed
nothing instead of inventing a head. The lane's
behavior is otherwise unchanged: the empty-roster refusal, the chain filter, the V3 fork layouts
and their fail-closed probe, the V4 hook exclusion with its loaded/excluded/skipped counters, and
the unsupported-family keys all answer as they did, and no cassette, golden, or replay counter
byte changes.

M1.8l typed Aave's operational and maintenance reads, the last console path that reached the raw
read substrate or a raw connection. `degenbot_db::aave_diagnostics` answers the market lookup, the
active-market worklist, a purge plan (the market row the natural key named and the counts a purge
of that row removes), a completed-market digest, and one account's positions, each inside ONE read
transaction the door opens and rolls back itself, so the console's
`aave deactivate`, `aave update`, `aave reset`, `aave digest`, and `aave position show` arms open
one read-only `AaveUpdaterDb` and name no lock, connection, `_on_conn` read, or
`digest_for(Connection)`. `RunRegistry::acknowledge_updater` owns the guarded clear: the
exclusive maintenance hold first — so no participant can race it — then the write open, the record
read under that hold, and the expected-version compare-and-swap acknowledgement, which keeps
D10's three fence cases, the `clear_ack` pinning, and every exit disposition (`75`
`RecordChanged`, `69` a missing record) exactly as they were while removing the last console
step that opened a write database and took its connection. Its refusals stay staged: the fence
and the open are the database's, the record's own read and acknowledgement are coordination's, so
no refusal changes family by having been reached through one operation. No `Observation` is acquired, no
provider is built, no chain read moves, and the digest bytes, purge counts, position rows, and
RPC order and count are unchanged: only the frame around those statements moved.

M1.8m3 typed the last strategy, Python, bot, example, and benchmark reads, and none of them touches
durability. The boot reads the chain's `TokenCatalog` inside the connector roster's own transaction
and hands it to `MarketContext`, so a frame's token joins resolve against the cut its connector
index came from and no frame pays a read; `PoolChainReadSession::path_graph` answers the edge list
with the candidate-token set from one transaction, so a candidate filter is never applied to edges
read at another instant. Both consumers whose whole job is that graph name the door — the Python
`build_path_graph` and the `sweep_snapshot` criterion bench, which also resolves its two token ids
from the same session's `token_catalog` — and so do the settlement example's discovery enumeration
and `degenbot-bot`'s `arb_engine::crawl` discovery source: `DbDiscoverySource` holds a read handle
and a chain-only `PoolChainScope` and answers its five `DiscoverySource` operations (the edition
fingerprint, the boundary id join, the sentinel ids, the candidate set, and the edge list) each in
ONE session. The graph builders and the crawl receive a file path and no node, so they read through
the explicitly named unobserved `DegenbotDb::read_pool_chain` rather than fabricating an
observation. No run, cursor, registry row, fence, or committed artifact byte changes: these are
reads, and each still answers from one cut rather than from a per-call scan.

M1.8m closed the raw production doors and left durability untouched. No run record, cursor, fence, registry row, or durability guarantee moves: `lock()` and the `_on_conn` bodies are crate-private, the connection-bound registry operations live in the `sql-ledger` lane beside their `pub(crate)` bodies, and every statement is still run, in the same order, by the same SQL. The guarded clear still takes the exclusive maintenance hold first and acknowledges the version the load under that hold returned, and the console still composes only `RunRegistry::acknowledge_updater`. The only handle that still hands a caller a connection is `FixtureDb`, gated to `sql-ledger`, and `DegenbotDb::main_database_file` is the only identity the production handle states. M1.8n (`KOYESD`) then closed the milestone: the acceptance evidence map and its gate ledger are
`docs/updater-durability-acceptance.md`. Milestone two (continuous Aave sync) is in progress
through recovery and benchmark validation.

M1.8m4 typed the console's registration and exchange compositions, the last production callers
that opened a write database beside raw upserts. `degenbot_db::SupportedRegistrationWriter` is the
registration capability: one participant-guarded write handle, and `register` runs the existence
read that gates each identity, the exchange get-or-create, the V4 `pool_managers` row beside it, and
the bare market write inside ONE transaction. The grouping is a durability claim, not a tidiness
one: a row registration creates is born `active = false` with `cursor_origin = cold_boot` and no
marker, so the seam never invents a resume position, and a refusal anywhere rolls the whole set
back — a half-registered database, which is exactly what a pool projection would resume against, is
not a state this composition can leave behind. `ExchangeConfigWriter` grew the two compositions the
arms need: `activate` composes the get-or-create, the activation cursor state machine (accept a
resumable claim or stamp `cold_boot`, never reset progress it cannot prove) and the V4 manager row
in ONE transaction, reporting an already-active row without writing; `deactivate_named` holds the
read that decides and the flag it clears in one transaction, and it moves the flag alone, so an
ambiguous cursor stays for the administrative reset. `exchange list` reads through
`PoolChainReadSession::exchange_by_name` under one chain-only scope per chain, and the cassette
recorder's seeded-exchange lookup takes the same session. Every statement the retired doors ran is
still run, in the same order, by the same `_on_conn` bodies — only the per-operation
`BEGIN`/`COMMIT` pairs collapse into the one transaction each action owns — so the
functional surface is unchanged: command outputs, the missing/inactive answers, the
`CursorResetRequired` activation refusal, the exit-code mapping, and every cassette,
statement-ledger, DB-dump, delta-stream, registry, and fence byte. The registration and activation
statements never appear in a recorded ledger path, and the standing EVM-oracle/adversarial capture drift
gates regenerate byte-identically.

WP3 then retired the legacy exchange-configuration doors outright. The delegating
`DegenbotDb::upsert_exchange` / `set_exchange_active` / `upsert_pool_manager` doors, the id-keyed
`ExchangeConfigWriter::set_exchange_active` and its PyO3 method, and the orphaned `*_transaction`
wrappers are deleted; the shared `*_on_conn` bodies they ran are unchanged. Each primitive now has
exactly two doors: `ExchangeConfigWriter` for file-backed production — `activate` /
`deactivate_named` for the atomic compositions, `upsert_exchange` / `upsert_pool_manager` for the
independent pre-registration and manager-repair writes — and `FixtureDb`'s `sql-ledger`/test-lane
primitives for in-memory and SQL-ledger fixtures, so no production build carries a raw
configuration door. The already-active no-op (a re-stated activation is not a manager repair) and
the activation cursor state machine are unchanged. The fixture generators moved to `activate` and
were then compared A/B against a regeneration at the WP3a baseline in an isolated worktree: every
table cell of each generated database — with the `updater_run_registry` row identity, process,
fence inode, database path, and timestamps masked as per-run values — and every regenerable
expected JSON is identical between the two trees, so the divergence that remains against the
committed historical fixtures (their absent run records and identity floors, and the liquidity
seeds' chunk-stamped markers) is pre-existing and unchanged by this migration. The committed
fixture files were left byte for byte as they were.

Continuous sync was the only part of this record outside milestone one: D5 (exact one-block
progress with bounded evidence), D6 (recovery evidence bounded by the finalized watermark), the
D9 replay clause, and the continuous arms of D8 were **M2** work. Milestone two is complete —
`degenbot aave sync` drives one foreground run through the reusable `ContinuousSyncRunner`, and
`docs/updater-durability-acceptance.md` carries its evidence.

## Context

ADR-105 made every projection unit durable in one shape: a per-market exact cursor, a canonical
delta journal, and relational checkpoints, all committed atomically. That shape is correct for a
process that follows the chain tip, because only retained evidence can restore a common ancestor
after a branch change. Applied unconditionally, it also charges rollback storage to work whose
targets cannot be reorged in the first place.

The measured operator state shows the cost:

- The operator DB is 3,913,641,984 bytes. Read-only `dbstat` measurement found 3,577,270,272
  bytes in block/transaction anchor tables and indexes, holding 2,756,375 block anchors and
  4,143,719 transaction anchors. No code deletes those rows, and Aave reset omits both tables.
- The checkpoint predicate is `journaled_entries > 0`, so a checkpoint is written at whatever
  block the cursor reached. Pruning deletes checkpoints below the oldest in-window journal
  sequence while recovery requires one at or before the ancestor. One observed database held a
  single checkpoint at the current cursor and two journal rows at that same block, so any
  replacement of that cursor refuses rather than restores.
- Backfill defaults to `latest:-64` in 10,000-block chunks. Both the default lag and the chunk
  geometry put the only recovery point outside the retained window, so useful recovery is
  unreachable by construction.
- Bare `finalized`, `safe`, `latest`, `pending`, and `earliest` all collapse to
  `ToBlockSpec::Tip`. A continuous follower therefore has no finalized watermark to bound its
  recovery, and backfill has no way to state a target that finality actually protects.

Two defects follow. First, storage grows without a bound tied to any correctness claim: the
anchor families are global identity tables that no projection-owned operation retires. Second,
the existing recovery path is not merely expensive but unreachable for routine targets, so its
storage buys a guarantee that cannot be exercised.

The reorg exposure of a backfill target is zero with respect to the claim being made. A target at
or below both the chain-reported finalized watermark and the operator's reorg horizon cannot be
replaced by a branch change that changes what "complete through this height" means for that
target. Paying retained rollback evidence for such a target is waste. A follower of the
unfinalized tail is the opposite case: exact one-block progress and bounded recovery evidence are
the only way a branch change becomes recoverable rather than a reset. Both cases are one commit rule
seen from two heights, which is what D2 now states: the finalized watermark alone decides where
retained evidence begins, and the operator's reorg horizon stops being a durability input (Q23).

## Decision

### D1 — One engine per family; `update` and `sync` are stopping policies on it

Each family — the Aave markets and the pool exchanges — has ONE updater engine. `update` and `sync`
are the same run under different stopping policies, never two pipelines:

| Policy | Stops at | Default |
|---|---|---|
| `update` | a target the operator names | the head observed at run start; `--to-block` names any other stop |
| `sync` | the caller's own interrupt | unbounded; the observed head bounds each pass, never the run |

Both fetch, resolve, verify, reduce, and apply through that one engine, and both commit through the
same durability contract (D2-D4). The forward-only backfill arm retires completely: `BackfillWriter`,
the `Forward` cursor arm, `ModeMismatch`, and the target-ceiling refusal are deleted rather than kept
behind a flag (ADR-087). The extension is first class in both families at once — pool `sync` joins
in the same cutover (Q2) — and it lands as one additive build with one hard cutover and no
user-visible feature flag (Q28).

The engine is a library component, embedded first class; the CLI stays the thin foreground driver
and owns no policy of its own (Q8). One supervisor per family covers every active projection, and
`--name` narrows that set rather than adding a second supervisor (Q25). Test, cassette, and
golden-replay surfaces move to the one runner in the same cutover, with the old forward claims
becoming baseline seeds (Q3), so no fixture-only driver survives the retirement.

### D2 — THE RULE: the journal-free advance never exceeds the finalized watermark

One rule decides every durability question a target can raise:

> A run advances journal-free only up to the finalized watermark. Everything above that watermark is
> follow-phase work, backed by the evidence a branch change there would need.

The rule is a property of the commit, not of the request, so the requested target stops mattering
for safety: a target at or below the watermark is protected by finality, and the blocks between the
watermark and the target are followed like any other tail, with the frames, deltas, and checkpoints
(D5, D6) that make a branch change recoverable. Every target is therefore safe, and the machinery
that existed to refuse unsafe ones retires with the ceiling it served: the target ceiling, the
`min(finalized, latest - 64)` default, the above-ceiling `--to-block` refusal, the 64-block reorg
horizon, and the "choose a finalized target" remedy (Q23, Q24).

The rule bounds what a run may CLAIM, not what an observation may have missed: a stored cursor
above the observed watermark still re-refuses as `ContinuousResetRequired` until finality passes
it (D5, D8), and no exit moves its starting point upward to dodge that (D4).

The origin records WHICH CLAIM the row holds, not which capability advanced it: a catch-up is a
forward-mode phase, so its chunks advance the `forward` claim they were admitted under, and only the
baseline commit converts that claim to `continuous`. A bounded (`update`) catch-up whose stop falls
below the watermark therefore advances a `forward` claim and mints no baseline — which is why the
origin must not be rewritten mid-phase: an admission that read `continuous` there would see a
continuous claim with no baseline and refuse the resume (D4/D8).

The rule bounds the REACH, it does not name the target: a bounded (`update`) run's catch-up stops at
the block its policy names, the lower of that block and the watermark, and a run whose stop falls
below the watermark completes there instead of minting a baseline (`CatchUpDone::Completed`). When a
baseline IS minted it anchors at the startup observation's finalized block, which is the open
question this record leaves to its follow-up: whether that anchor should instead name the block the
catch-up committed, and what `require_target`, the checkpoint metadata, and the deferred-above
classification would then say. The user-visible semantics are settled and pinned — `update_at(T)`
from a stored cursor `C < T` advances the cursor to `T` and reports the chunks it committed — and
that metadata question changes none of them.

### D3 — A commit names the height, the origin, and the anchor its evidence supports

- `aave_v3_markets.last_update_block` remains the sole authoritative Aave range-end cursor, persisted
  beside `last_update_block_hash` and `cursor_origin`; the run registry mirrors all three for status
  and is never their authority.
- Pool `exchanges.last_update_block` remains the authoritative range-end cursor and commits with
  every in-scope chunk. Per-pool `liquidity_update_block`/`log_index` is last-event state, not a
  resume cursor.
- The height/hash pair is the committed chunk **range end**, never the last event position.
- A journal-free chunk commits relational state, the cursor, the origin, and — from a baseline on —
  the hash-bearing anchor, in one transaction, and exposes no recovery-evidence method.
- A follow-phase commit adds the frame, its canonical deltas, and the checkpoint boundary the branch
  evidence needs (D5, D6), in that same transaction.
- Crash recovery resumes after the last committed cursor. Below the watermark nothing else was
  retained because finality protects it (D2); above it the retained branch evidence is what a
  restart or a recovery reads (D5).

### D4 — Every stop is the same stop

`update` and `sync` end through one terminal path. A run that reaches its target, refuses a unit, or
takes an administrative stop finishes clean: the evidence and the branch it holds are retained, and
its exit never re-cuts a starting point. That last clause is load-bearing — re-cutting a baseline
on exit would put recovery's starting point above the finalized watermark, which is the one thing
D2's rule forbids (Q22).

A clean stop is therefore never a reason for the next run to reset, re-plan, or re-baseline: the
next run classifies the state the last one left and continues from it (D5, D7). `AlreadyAdvanced`
stays a no-op outcome for a target the cursor already covers — not a refusal and not a reset (D8).

`update`'s default target is the head observed at run start — "now", not a lagged tip and not a
finality-derived default — and `--to-block` names any other stop (Q24). `sync` takes no target at
all: the observed head bounds each pass, and only the caller's interrupt ends the run.

### D5 — The follow phase commits exact one-block progress with bounded evidence

A block frame is the follow phase's durable progress record:

```text
BlockFrame {
    exact block anchor,
    previous frame identity,
    first/last delta sequence for the frame (possibly empty),
    optional checkpoint identity
}
```

Frames exist because a delta-only journal cannot name an ancestor at an empty block. Frames,
deltas, checkpoints, the branch cursor, and run status share one commit. Frame history is bounded
by the recovery base and the evidence caps; it is not a second global anchor family, and its exact
identities are inline.

Every continuous commit applies relational deltas, appends one frame (including when the frame has
zero deltas), appends the frame's canonical deltas, advances the branch cursor to the frame's
terminal anchor, captures a checkpoint at a checkpoint boundary, mirrors
`last_update_block`/`last_update_block_hash`/`cursor_origin = Continuous` for existing numeric
readers, updates watermark, lifecycle, heartbeat, and evidence usage, runs the safe reaper, and
commits atomically.

Startup acquires `StartingWriter` and its fence, then classifies existing state: a valid
follow-phase state resumes and performs a canonical fence check; a journal-free state — every
pre-cutover `Forward` cursor, D7 — resolves the initial finalized watermark `F0` outside the DB
transaction, checks the resume anchor, catches up to `F0` journal-free when below it, and writes the
baseline there; `Unknown` and malformed or
incomplete continuous evidence stop with `ResetRequired`; `ColdBoot` follows the same catch-up
path and claims no completeness through its numeric marker. The baseline or resume commit records
continuous eligibility `Eligible` with its finalized observation in the same transaction; a resume
whose caller could not prove the stored branch canonical states no eligibility and no observation,
so the recovery commit that restores a branch is what claims it and an unavailable recovery leaves
the stored claim untouched. A
`Forward` cursor above `F0` records `ContinuousResetRequired` with the observed watermark and
stops, which the next section's taxonomy distinguishes from reset.

### D6 — Recovery evidence is bounded by the finalized watermark

- The recovery base is the newest checkpoint at or below the finalized watermark from which all
  later frames and deltas are retained.
- The reaper retains the recovery base and the newest overall checkpoint (at most two), plus every
  frame and delta after the recovery base, and deletes everything older.
- Coverage is proved from the recovery base through the current branch cursor. If it cannot be
  proved, the reaper prunes nothing and the run enters `Failed` naming the invariant defect.
  Evidence-cap pressure is instead `Paused` before commit.
- Recovery is finality-bounded: a branch change whose replacement reaches at or below the finalized
  watermark stops with `ResetRequired` without moving state; a deeper change is explicit
  recovery, never unbounded history.
- Checkpoint cadence, unfinalized-block cap, per-market byte cap, and checkpoint count were
  provisional hypotheses (32 blocks, 256 blocks, 256 MiB, two checkpoints) until the market-scale
  lane derived them: they are measured values now (cards `ZHVTXK` and `TZWSTD`), the 12-second
  restore-plus-replay SLO is validated on the measured full-window worst case, and the derivation
  re-derives every value standing (docs/updater-durability-measurements.md). The cadence tradeoff
  is re-openable by the concurrent soak's contention measurements (card `M2.6c`).

### D7 — Cursor origins are one axis, `ColdBoot -> Continuous`, adopted by one canonical check

| Origin | Meaning |
|---|---|
| `ColdBoot` | A bootstrap start: no completeness claim and no hash. Reset and registration establish it. |
| `Continuous` | A proven lineage: a hash-bearing baseline anchor, and the frames, deltas, and checkpoints above the finalized watermark. |

`Forward` and `Unknown` stop being stored origins; what they name is resolved once, at the first
unified run:

- **An existing `Forward` cursor** — every Aave market and pool exchange the mode-scoped engine
  wrote — adopts through the canonical check this record has always required: a stored header that
  is canonical on the current chain seeds the baseline, the projection's origin reads `Continuous`
  from then on, and a header that is not canonical stops with `ResetRequired` before anything is
  written (Q5).
- **A hash-less pool marker** is trusted on its first run, because those markers were always written
  below the finalized watermark (D2); that run's first baseline mints the first hash-bearing anchor.
  A garbled marker still refuses (Q12).
- **`Unknown`** still demands reset: ambiguous numeric state with no anchor proves nothing about
  lineage, and adopting it would be a guess dressed as a check (Q5).

Origin is read before anchor validation and before any target comparison, so a run's trust decision
is never inferred from a numeric cursor alone, and the canonical check that decides adoption runs in
exactly one place — the run's startup classification.

**The pool family's arm of that rule (2026-12-05, task `WTYNK6`).** The `RVGIA4` measurement found
both halves of the pool clause answering wrongly on one field: a unified run's own catch-up chunk
persisted `forward` on the marker it advanced, and the next run then classified that marker as an
unadoptable state and declared `pool reset` (map drop plus full re-backfill) as its only clear. A
pool exchange's claim is its numeric marker, so:

- **A run's own cursor write states `continuous`.** Every pool chunk — journal-free or follow —
  writes the origin a run that has advanced under the unified engine holds, whatever its stored
  origin was at acquisition. A journal-free chunk proves no branch, so it states no anchor: the
  row's `last_update_block_hash` is cleared rather than carried onto a height it does not name. The
  run's first baseline states the anchor the chain serves at its marker.
- **A stored `Forward` marker adopts at its own height.** The marker is the whole numeric claim, so
  adoption mints the baseline from the canonical header at the marker and restates `continuous`,
  whether or not a previous writer left an anchor hash beside an older height. A marker no header
  answers refuses through the run's chain class before anything is written.
- **Only an origin no check can adopt reaches the reset door.** `Unknown` (and a `cold_boot` row
  claiming a position) still stops with `ResetRequired` and declares the family's reset;
  `forward` is a kept historical rendering that a live write never produces, so a record carrying it
  never declares `pool reset`.

Cutover-found defect, fixed under this decision: the observation adapter stamped
`continuous_observed_at_ms` from the wall clock rather than from the run's injected instant, so two
recordings of the same chain facts differed by the milliseconds between them and no Aave corpus could
be reproduced. The stamp is now injected ([ADR-068](ADR-068-updater-golden-capture-replay.md) D5's idiom):
`AlloyObservationProvider::with_clock` pins it for a recorder, and production keeps the wall clock.

### D8 — Lifecycle and terminal dispositions belong to the one engine

Both stopping policies run the full lifecycle and derived health recorded in
[ADR-112](ADR-112-updater-aware-database-interface.md) D7: `update` and `sync` differ in where they
stop, never in the states they travel through. An `update` that reaches its target enters `Stopped`
from wherever its last unit committed, and health derives from the same registry facts for both
policies — the mode-scoped `NotApplicable` exception retires with the modes. `Failed` and `Stopped`
stay terminal for one `RunId`; a restart creates a new one.

Its failure supervision is two machine-owned bounded budgets beside that lifecycle: the
finalized-null budget (`FINALIZED_UNSUPPORTED_STRIKES = 3`) and the observation-unavailable budget
(`OBSERVATION_UNAVAILABLE_STRIKES = 3`). The reusable runner classifies each acquisition at
`Observation::acquire` and feeds the driver its round: a provider-class failure is an `Unavailable`
strike, a successful head whose finalized read came back null is a `FinalizedUnsupported` strike, and
any other unusable fact is an immediate structural `InternalFailure`. Rounds one and two of either
budget pause the run for the fixed `RETRY_DELAY_MS`; the third stops it with `FinalizedUnsupported` or
`ObservationExhausted` (`Retryable`). Startup is fail-fast and takes no strikes, and a provider
failure while fetching a block or resolving a terminal anchor stays an immediate
`ObservationExhausted`, never a round pause. The reset matrix is exact:

| Round class | finalized-null budget | observation-unavailable budget |
|---|---|---|
| canonical | reset to 0 | reset to 0 |
| noncanonical | reset to 0 | reset to 0 |
| pressure pause | reset to 0 | reset to 0 |
| finalized-null | strike + 1 | unchanged |
| unavailable | reset to 0 | strike + 1 |

Only immediately consecutive strikes accumulate, and one class's retry never buys the other a fresh
budget: every mixed-failure schedule terminates by the third unavailable round, the worst
pure-failure schedule (`finalized, finalized, unavailable` repeated) on round nine. A branch
discontinuity is a typed `RecoveryDue` block outcome, not an error: the runner takes a fresh
observation and recovers under it, with no caller-owned recovery flag or reap watermark.

One supervision implementation serves every consumer AND both hosts: the console's `aave update` /
`aave sync` / `pool update` / `pool sync`, the concurrent acceptance soak, and the evidence lane's
canonical reference pass all construct the SAME runner over their own adapters. The host, not the
engine, decides what a disposition means — the CLI maps each outcome to its exit code and an
embedded host maps the same typed outcome to restart-or-stand-down (ADR-112 D11, Q14) — and no host
restates the policy. The observation and provider adapters stay the fault seam, so a harness refuses
an acquisition or scripts the chain's answers there instead of demanding a production writer's round
door, and a soak phase asserts a COMMITTED lifecycle (the engine reports `Recovering` after the
round's transaction commits and before its retained or canonical header reads) instead of minting
one. The harness's compressed `PollPolicy` substitutes wall-clock waits only: the machine's
`RETRY_DELAY_MS` contract is unchanged and the production console keeps `PollPolicy::production`.

Every terminal outcome maps to one disposition that a supervisor acts on:

| Outcome | Disposition | Supervisor consequence |
|---|---|---|
| Target completed, `AlreadyAdvanced`, mid-target administrative stop | `Clean` | Restart or resume is harmless. |
| Observation/provider exhaustion | `Retryable` | Restart after fixing transport or provider availability. |
| `ContinuousResetRequired` | `Retryable` | Re-refuses harmlessly until finality passes or the operator resets. |
| `ResetRequired`, `CursorMoved` exhaustion, `FenceCompromised` | `InterventionRequired` | No automatic restart; the declared administrative clear is required first. |
| `FinalizedUnsupported`, `ObservationUnavailable` | `InterventionRequired` | Correct configuration, then clear. |
| `StaleWriter` | none — successor-governed | Exit locally to stderr/trace with no DB record. |

`OperatorActionRequired` keeps one producer — a registry record whose pending action the current
request does not resolve (ADR-112 D11). Its target-comparison producers, the ceiling and
`ModeMismatch`, retire with the modes.

`ResetRequired` is a stop reason, not a failed state: the run reaches `Stopped` and releases its
fence, then an explicit reset and a new `RunId` may proceed. `ContinuousResetRequired` is the
retryable eligibility refusal, not a demand to reset stored state. `AlreadyAdvanced` is a no-op
outcome, not a refusal and not a reset. ADR-112 D8 owns the authoritative distinction between these
three.
### D9 — Per-market ownership and atomic cursor commit survive

`ProjectionId` identifies an Aave market or a pool exchange on one canonical DB identity. Each
market owns its cursor, origin, resume anchor, eligibility evidence, and (in the follow phase, origin `Continuous`)
its frames, deltas, and checkpoints. One market's recovery cannot rewrite another market's rows.
Cursor, origin, evidence, and relational state commit in one transaction against the expected
parent; a failed compare-and-swap rolls the whole chunk back. Disjoint projections advance
concurrently. There is no whole-database rollback.

### D10 — Clause-level partial supersession of ADR-105

This record does not retire ADR-105. It replaces named persistence clauses and preserves the rest.
The ADR-105 status line and its README row changed at M1.4m, the implementing card for the M1.4
clauses below; the M2.5 replay clause moves them again when continuous reorg recovery lands.
The table's mode names read through the unified engine: "backfill" is the journal-free advance below
the watermark and "continuous sync" is the follow phase above it (D2, D7).

| ADR-105 clause | Preserved | Replaced, and when |
|---|---|---|
| **D8** — projection persistence is per market and hash-aware | Per-market ownership; cursor terminal-anchor identity; atomic current-state/journal/cursor commit against the expected parent; one market cannot rewrite another | The clause that each market persists "canonical delta journal, and relational checkpoints" unconditionally: backfill persists none. The clause that number-only `last_update_block` "ceases to be the canonical completeness claim" is rescoped: it is the authoritative backfill completeness claim, paired with `cursor_origin` and a terminal resume anchor, while continuous sync keeps the exact branch cursor. Effective at the Aave forward-only cutover (**M1.4**). |
| **D9** — reorgs restore a common ancestor and replay forward | Common-ancestor restore and forward replay for continuous state; rejection of an unexpected-parent commit; no inverse protocol arithmetic; a deeper reorg requires explicit recovery or reset | "Journals are mandatory at every committed projection unit" and the unconditional alignment of retention with the session reorg window. Backfill has no journal and no restore: it detects and resets. Effective at **M1.4** for backfill and at the continuous reorg-recovery card (**M2.5**) for the replay clause. |
| **D7** — the recovery paragraph | Canonical deltas remain the only projection write product; replay acceptance still resolves and reduces facts and requires byte-identical deltas; no inverse SQL semantics | "Recovery applies retained validated deltas forward" as a universal statement. Backfill retains no deltas, so its recovery is detect-and-reset rather than forward apply. Effective at **M1.4**. |
| **D13** — journal acceptance | Red-first case per commit; evolving cassettes; budgets derived from a baseline; the replay-surface authority | Journal and checkpoint storage as unconditional acceptance surfaces measured for every projection unit. Backfill acceptance is instead the forward one: the committed cassettes replay to byte-identical canonical delta streams and natural-key relational digests, and a migrated database carries no retired persistence tables (the fifteen relations this record's clause replaced are dropped, so their emptiness is no longer observable or asserted). Continuous acceptance keeps the bounded-evidence, rehearsed-restore, and measured-cap surface for when continuous sync exists. Effective at **M1.4**. |
| **Appendix B** — the closing paragraph ("Aave has no equivalent of the pool branch journal: its durable recovery is numeric resume or explicit market reset. The per-market hash cursor, journal, and checkpoint fill that gap.") | The observation that numeric resume and reset are the pre-existing alternatives | The claim that the gap is filled by a per-market hash cursor, journal, and checkpoint as one unconditional mechanism. The gap is filled mode-scoped: origin plus terminal resume anchor for backfill, exact branch cursor with bounded frames, deltas, and checkpoints for continuous sync. Effective at **M1.4**. |

ADR-105's non-goals, invariant ownership rows, read-position classification, receipt ownership,
and delta semantics are untouched by this record.

### D11 — Not claimed here

- No generic event-sourcing framework and no shared recovery storage: scopes, status, fences, and
  read policies are generic, while recovery evidence stays each family's own projection rows until
  a card proves one shared shape. Pool follow is unified into the ADR-119 coordinator under that
  ADR's 2026-12-15 amendment; the pool-only forward follower retires while the shared Aave
  continuous machinery stays (D1). D12 identity evidence is unchanged.
- No physical before-image undo log, copy-on-write overlay, dirty-row checkpoint, or
  resolution-seed-only checkpoint.
- No permanent dual-mode API or compatibility toggle; each family hard-cuts over once, and `update`
  stays a stopping policy on the one engine rather than a second mode (D1).
- No RPC inside a DB read or write transaction.
- No unbounded heartbeat history, full chain-event history, global anchor tables, or unbounded
  checkpoints.
- No automatic repair of a branch change at or below the finalized watermark, and no silent repair
  anywhere: a mismatch refuses, records, and stops for a person (D14). No horizon equals the
  watermark — the watermark is the only bound this record names (D2).
- No production signoff from small synthetic fixtures: the cadence, the caps, and the 12-second
  recovery target carry signoff only from the real-market measurement lane
  (docs/updater-durability-measurements.md).


### D12 — Identity evidence: creations travel with their frames, and surrogate ids never recur

A surrogate row id is a LOGICAL identity: one id names exactly one logical row for all time. The
M2.6a measurement lane found the opposite on a production market (block 18353074 created a
position the recovery base predates; a later zero-balance cleanup deleted it and SQLite's default
rowid allocation handed the same id to a different logical row), and the shipped recovery refused
the real retained span with `MissingRow`. Two explicit mechanisms replace the default behavior:

- **the durable identity sequence** (`aave_v3_identity_sequences`) allocates every identity-row
  id, and every explicit-id insert — a checkpoint restore, a recovery replay — reserves its id
  there. A deletion, a purge, or a restore can never hand a dead id to a different logical row.
- **the identity-creation journal** (`aave_v3_identity_creations`) records every identity-row
  creation with the row exactly as the creating `INSERT` wrote it, in the transaction that created
  it — and only when the owning market's origin is `Continuous`, judged by the `cursor_origin`
  and branch cursor the market row already holds. A backfill, forward, or fixture write emits NO
  creation-journal statement or row: the journal is a follow-phase cost, and the sequence
  allocation (ids never recur) applies in every run. Each pending row is bound to the continuous
  branch's parent hash current at its preparation, a continuous chunk commit attaches only the
  rows bound to its frame's parent — so a chunk that refuses and is retried over the same parent,
  and a process that restarts between preparation and commit, still carry every identity their
  deltas name — and a commit whose parent replaced that branch discards the stale pending rows
  instead of attaching them to an unrelated frame. The recovery's abandon-delete and the reaper
  clear pending rows under the same binding.

Replay recreates a frame's creations at their exact ids before the frame's deltas apply, and runs
the chunk's own zero-balance cleanup after them: the forward order exactly, so the recovered state
equals the forward state row for row and by the ten-relation completed-market digest. A creation
whose natural key the replayed state holds under another id is the typed
`IdentityAmbiguity` refusal (`ResetRequired`), never a write of the wrong row.

The evidence vocabulary is cut over deliberately: `aave.canonical-delta/v2` is the first
encoding whose subjects name non-reusable identities, and a retained v1 row is refused at decode
with the typed reset outcome — never replayed under assumptions its ids cannot prove. The v13
schema step (ADR-112's migration chain) creates the two relations, seeds the sequence floor at
every table's stored maximum, and marks every market holding pre-cut-over retained evidence
`continuous_reset_required`. Ordinary backfill stays journal-free: it writes no creation-journal
statement or row at all. Effective at card `LPRXIO`; the real-market revalidation that closed the
M2.6a refusal on the production capture is card `TZWSTD`'s
(docs/updater-durability-measurements.md).

### D13 — Trust is construction where identity is immutable, read-back where it is not

A pool's identity is verified by construction: the row and its immutable facts are written by an
apply that could only write them that way, so no later write can make them wrong and identity earns
no per-commit check (Q15). The liquidity map is the verification target, and the two kinds of
evidence stay apart:

| Evidence | What it proves | Its source |
|---|---|---|
| verified by construction | the row is what its typed writer could write, and nothing else | the apply's typed doors (ADR-112 D5) |
| verified by read-back | the map the run holds equals the chain's map at the commit block | the touched pools' liquidity, read back per commit |

The map's updates become movement-derived canonical deltas — swaps, mints, and burns carry their own
liquidity change — so a chunk's map is a fold of facts the same commit wrote. That is the route to
by-construction trust and, in time, to an active sync that needs no per-block verification (Q21).
Until then the gate is exact and permanent:

- **Every commit** reads back the touched pools' liquidity at the commit block and compares it with
  the map about to be committed. Only touched pools are read, so the cost is per chunk, not per map
  (Q19).
- **The first run over inherited data** takes ONE full pass over the whole inherited map before its
  first commit, because the deltas that built that map were never gated (Q16).
- **Periodic full passes** are optional afterward, on the operator's cadence (Q16).
- The gate is permanent, not a bridge: removing it later is an ordinary retirement card with its own
  evidence (Q20).
- Both families carry both surfaces — the in-run gate and the ad-hoc check — `pool verify` exists and
  `aave verify` joins it (Q31).

### D14 — A mismatch refuses the commit, records the difference, and stops for a person

A mismatch on the run's own writes refuses the commit, records the exact differences — pool,
computed map, chain's map, block — and stops the run for an operator. The run does not retry it,
reconcile it, or repair it (Q17).

The first full pass is the one case that reads rows this run did not write. A failure there says the
inherited map is not what the chain says it is: that is suspect state, and suspect state belongs to
the reset door (D15). The pass reports the differences and stops so a person decides — no run
rewrites old rows to make its own gate pass (Q18).

### D15 — Reset is the disaster door

Reset exists for a state no evidence can restore. The operator decides, the projection returns to
`ColdBoot`, and a new `RunId` starts. It is not a phase of ordinary operation and not a repair tool
for a refused chunk (Q6). Its surface narrows to exactly two doors:

- `aave reset` — one market.
- `pool reset` — ONE exchange, never every exchange; the request carries the scope (Q26).

Two uses die with the arms: reset is no longer how a run switches between update and sync (nothing
switches — both are stopping policies on one engine), and the `--adopt-finalized` soft reset is
deleted with the ceiling it existed to reach. An implicit rebase — a run re-cutting its own starting
point to make a refusal go away — dies with them too (Q6, Q22).

**Retirement note (`QC2CKB`).** Both retired uses are gone from the tree, not merely unused: no door
resets a projection to move it between update and sync, and no `--adopt-finalized` spelling exists to
re-adopt the ceiling's target. What remains at `QC2CKB` is the two disaster doors and nothing else.
The pool door is `pool_lifecycle::PoolLifecycleWriter` in `degenbot-db`: every door takes exactly one
`exchanges.id` — there is no batch form and no all-exchanges selection — and it purges that
exchange's pools, tick maps, V4 managed pools, and continuous evidence and re-seeds the substrate
the cold boot resolves (the exchange row's identity, its V4 `pool_managers` anchor, and the cold-boot
cursor triple) in ONE transaction under the exclusive maintenance fence, with a dry-run plan stating
the per-relation counts. A blocked pool exchange's record now declares `degenbot pool reset` — the
pool family's own clear, not the aave door — and the `pool reset` arm itself lands with the
cutover. The aave door is unchanged and stays disaster-recovery only.

## Consequences

Durability cost stays proportional to reorg exposure, and D2's rule says where the line falls: below
the finalized watermark a run carries one hash and one origin column, and above it the frames,
deltas, and checkpoints that make a branch change recoverable. The storage defect dissolves with the
global anchor families, and the reachability defect dissolves because the journal-free advance has no
recovery path whose evidence it would have to retain.

The cost is relocated, not removed. A branch change at or below the watermark cannot be repaired over
the processed prefix: the run stops and requires an explicit reset, and the operator pays a
re-advance, while the tail pays bounded evidence, a reaper, and cap pressure that pauses rather than
prunes unsafely. Finalized-tag availability becomes a harder dependency than it was — the rule
cannot say where evidence begins without the watermark, so a provider that cannot answer `finalized`
makes every run refuse rather than silently degrade to latest.

The trust posture adds the cost this record did not previously carry: a read-back of the touched
pools at every commit, one full pass over inherited data on the first run, and optional periodic
passes after that (D13). It buys the property that a map mismatch is found by the run that would
have committed it, and it is permanent, so deleting it later is an ordinary retirement card with its
own evidence (Q20).

The unified engine's benefit is subtraction: one pipeline, one lifecycle, one stop, one supervision
contract, one runner for the console, the soak, and the evidence lane, and one place a durability
claim is stated. The two predicates that made two arms necessary — the requested target's height and
the stored mode — stop being durability inputs (Q23). The epic's acceptance demonstration is the
consequence to measure: a bot online at the chain head with zero backfill blocks — a database
restore, the runner started, strategies armed on `Following`, and both feeds advancing one map (Q9).

Concurrent operation becomes a contract rather than an accident: a continuous updater, a running
strategy bot, disjoint protocol updaters, readers, and backups coexist through scoped fences and
policy-marked coherent reads, while file and schema maintenance stays exclusive. The fence, read,
and registry machinery is [ADR-112](ADR-112-updater-aware-database-interface.md) and the
[migration design](../architecture/updater-durability-migration.md).

## Alternatives considered

- **Keep journal and checkpoint for every projection.** Rejected: the measured anchor cost is 3.58
  GB and the retained evidence is unreachable for default targets, so the storage buys no
  exercisable guarantee.
- **Keep a global anchor family and delete rows by age.** Rejected: row lifetime is not the
  defect. A global identity table shared by unrelated projections has no owner that can retire it,
  and exact identities belong inline in the unit that needs them.
- **Reset-only everywhere.** Rejected: a tip follower would rebaseline on every ordinary branch
  change, which converts a bounded recovery into a full market reconstruction.
- **Verify-and-rebase numeric state.** Rejected after the existing verifier was confirmed to assert
  four position facts, not the relational trust boundary. Rebase would adopt unproven state.
- **Two runners, one per stopping policy.** Rejected: the policies differ only in where the run
  stops, so a second pipeline would duplicate fetch, resolve, verify, and apply and leave one family
  holding two durability contracts to keep aligned (Q1).
- **Keep the target ceiling.** Rejected: with the journal-free advance bounded by the watermark and
  everything above it evidenced, no target is unsafe, so a ceiling would refuse work the engine can
  do correctly (Q23).
- **Repair a liquidity-map mismatch in place.** Rejected: a mismatch is either a defect in the run's
  own writes or suspect inherited state, and rewriting rows to make a gate pass destroys the
  evidence that would diagnose both (Q18).
