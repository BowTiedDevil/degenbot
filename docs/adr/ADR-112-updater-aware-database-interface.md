# ADR-112: The database interface is updater-aware — typed read policies, domain doors, and runtime fences

**Status: accepted (milestone one complete and accepted at M1.8n — M1.7a-M1.7k, M1.8a-M1.8l, M1.8m1-M1.8m4, M1.8m's raw production door closure, M1.8o's reset clear, M1.8p's console exits, M1.8q's read-only status, and M1.8n's acceptance rehearsal; milestone two — continuous Aave sync — is complete and accepted: recovery, market-scale benchmark validation, Aave current-state strategy activation, and the concurrent acceptance soak complete at cards `LPRXIO`, `TZWSTD`, `GERUB2`, and `6B3BAT`; epic `S5PQFM` closed; amended 2026-12-04, epic `YOCYZH`: the freshness contract spans both families and one typed supervision contract serves both hosts — accepted design, implemented by the epic's later cards).**
(2026-11-27; ergo task `JKBOLA`; implementation epic `S5PQFM`, through M1.8q.) Extends
[ADR-070](ADR-070-updaters-are-the-sole-db-writers.md) (updater-owned writes, read-only opens) and
[ADR-106](ADR-106-pinned-snapshot-atomic-backup.md) (pinned backup), records the read and runtime
coordination half of [ADR-111](ADR-111-mode-scoped-updater-durability.md) (updater durability), and names
its clause-level partial supersessions of ADR-052 and ADR-070 in D12.

**Amendment (2026-12-04) — both families, both hosts.** [ADR-111](ADR-111-mode-scoped-updater-durability.md)
was amended by epic `YOCYZH` (recording card `SZUM3F`) to one updater engine per family, with `update`
and `sync` as stopping policies on it; that record now carries the design as its D1-D15. Two interface
clauses follow, and they are stated here: D3 gains the freshness contract's span across BOTH families
(Q13), and D11 gains the one typed supervision contract the CLI and an embedded host share (Q14). Both
are **accepted design, not code** — the epic's later cards (`IMFA7P`, `HVVLV4`, `OAATZ7`, `JBG5LY`,
`QC2CKB`, `GYR56F`, `RVGIA4`) implement them, and until `GYR56F` cuts over the tree behaves as the
implementation history below records (`RVGIA4` is the acceptance demonstration that follows).

**M1.8n acceptance.** Milestone one is accepted: every plan-section-11.1 interface requirement maps
to named executable evidence in
[docs/updater-durability-acceptance.md](../updater-durability-acceptance.md), re-audited against
behavior at M1.8n — including the read-only `database status` surface (M1.8q), the one
`TerminalDisposition` -> exit-code table every console failure and completed report routes through
(M1.8p), and the reset-written `AaveReset` acknowledgement (M1.8o) — with the whole gate ladder green
(`just test`, `just test-rust-ci`, `just pre-push`, `just check-rust-binding-no-default`,
`just test-rust-binding-no-default`). Continuous sync is **M2**, in progress through recovery and
benchmark validation.

What is implemented is D1-D3 (the coherence owner, role-specific handle authority, and the three
read policies with their domain doors), D6-D7 (the run registry and the lifecycle/health split),
D9-D10 (the one fence hierarchy and lock identity), D11's console surface, and D13's explicit
one-way migration — including the D12 supersessions effective at M1.1, and the schema step that
drops the retired projection-persistence tables at M1.4m. M1.5 added the typed pool, token, and
discovery backfill and read aggregates; M1.6 added the policy-marked held reads and the
metadata-only write capability (the D12 supersessions effective at M1.6); M1.7a injected the
production observation provider, M1.7b made compact, cutover, heal, and upgrade take a
`MaintenanceGuard` by type with backup taking a `BackupGuard` (the D12 ADR-070 D8 supersession
effective at M1.7), M1.7c landed D10's three-case guarded clear as
`degenbot database clear-updater` through the registry's guarded acknowledgement, with D11's
`TempFail` 75 value reaching the console, and M1.7d converted the Aave position reads to policy-marked
`Observe` sessions: the Python position query holds one injected observation acquired outside
`SQLite` and answers a market aggregate and one account aggregate per user, its independent
per-field read surface retired. M1.7e converted the pool snapshots to the read-only chain-family
session described in D4: the Python snapshot handle holds one injected observation and answers a
pool aggregate (that pool's map with its OWN update stamp), a cheap chain metadata aggregate (the
family's newest stamp and pool membership, reading no liquidity row) and a bulk chain liquidity
aggregate (every pool's map), its per-field read surface retired. M1.7f converted the remaining
PyO3 row reads: `PoolChainReadSession` answers the chain-scoped one-fact lookups (discovery rows,
the token catalog, the graph edition, an exchange row by id or name, a pool row by address) from
its one transaction, and one owned observation-backed `DatabaseChainReader` is their only Python
consumer — the seven free raw-read functions retired with no shims. An exchange id that names a
row on another chain answers none, and pathfinding resolves both the boundary ids and the native
sentinels from one token catalog. M1.7g briefly moved Python pool creation and cursor advancement to D5's atomic
chunk. The boundary-20 hard cutover (MEAAEV) retired that Python marker-writing
surface: the pool coordinator (``run_exchange_sync`` / ``run_exchange_forever``)
is the sole pool writer, per-pool ``pool_sync_cursors`` plus
``pool_sync_event_receipts`` and ``exchange_discovery_state`` (formerly
``exchange_scan_frontiers``) are the progress truth, ``exchanges`` is
configuration only at v24, and no Python pool-chunk,
exchange-marker, or row-input entry remains; the coordinator-backed
``run_pool_update`` entry routes the same shared one-shot/follow run. M1.7h made
exchange and pool-manager configuration D9's shared-participation
capability: `ExchangeConfigWriter` owns one write handle and the shared maintenance hold for its
lifetime (exclusive maintenance is refused while it lives and it is refused while one runs),
writes each operation in one transaction, creates a new exchange `cold_boot`/no-marker/inactive,
accepts activation only for a resumable stored claim (repairing a row that claimed nothing,
refusing ambiguous or inconsistent progress with a typed reset-required error), and requires a
manager's exchange to live on the manager's chain. The three raw configuration functions are
retired with no shims, and the fixtures state their cold-boot precondition through the capability
rather than direct SQL.

M1.7i and M1.7j extended the same interface shape to the fixture lane: a fixture-only typed Aave
seed capability (`AaveSeedWriter`, `sql-ledger` only) and a default-OFF `degenbot-aave`
`fixture-seed` capability own their write handle and the shared maintenance hold, state a whole
synthetic market in one transaction, and expose typed restore, dump, and exact `Forward` claim
operations instead of a connection or SQL text. Each of those doors validates what it
wrote by reading the stored triple back, and a restored market's claim validates against the chain
the restored row carries rather than one the caller asserts. The short-lived
`sql-ledger`-gated pool forward seed retired with the recorded-pool recorder, EVM-oracle
generator, and replay-bench lane (ADR-087, ADR-119); generic exchange activation and the
Aave seed capabilities remain. The cassette recorder's last raw
fixture helper (`forward::set_forward_cursor`) is deleted and the recorder performs no raw fixture
connection or transaction: its fixture setup goes through the typed capabilities and its chain
reads are read-only opens. The write-capable handles it does open supply
`run_pool_backfill` and `run_aave_backfill` and nothing else — the typed drivers'
own entry points, unchanged and not retired before **M1.8**. Production authority is otherwise
unchanged: the fixture capabilities compile only under the fixture lanes and add no
production-default surface, and retiring the raw production API is **M1.8**.

M1.7k converted the last two fixture and bench writers. The former EVM oracle generator seeded its
recorded pool exchange through a now-retired `sql-ledger`-gated forward seed method — the
get-or-create, the exact `(height, forward, active)` claim, and the read-back that proved it, in one
transaction — instead of a second `Connection::open` and an `UPDATE`. The facade `updater_replay_bench`
stated every harness market through the same two capabilities: the pool lane through that forward
seed, and the Aave lanes through `AaveCassetteSeedWriter`, whose activation substrate writes the
market row, the GHO identity, and the warm-boot contracts, with the reserves, the GHO link, and the
exact `Forward` claim beside them. Each Aave claim anchors the header the committed cassette records
at `from - 1` — the position the recording proved — rather than a hand-typed height. Both programs
stated no fixture SQL, held no raw fixture connection, and called no `_on_conn` seed function; the
write-capable handles they open supply the typed runners and the statement ledger, and the progress
collectors' own locks stay. The generator's golden bytes and the benchmark's counters, applied
deltas, events, and replay-surface assertions were unchanged. The EVM oracle generator, the
replay bench, and the recorded pool replay lane were subsequently retired (ADR-087, ADR-119);
their pool forward seed surface is deleted with them.

M1.8a retired the read-side snapshot handle and the raw tick-map adapters. `SnapshotDb`
— the module, its export, its held deferred-read handle, and its `TickMapDb`
implementation — is deleted, and `DegenbotDb` no longer implements `TickMapDb`. The
tick-map seam survives as a consumer trait: `degenbot-substrate`'s `HeldTickMaps` implements it
over one tracked holder of a held read, answering every call through that cut's typed
`pool_snapshot` and `exchange_clocks` doors, and pool assembly's tests implement it over
canned maps. Every consumer converted rather than renamed: the standalone Rust consumer and
the settlement-bot boot open a `HeldRead`, wrap a tracked holder as `HeldTickMaps`, and
read the seed block through a typed door; the discovery parity, WAL-isolation, schema-state,
and bot snapshot tests assert their original values through `HeldRead` and read-only
`DegenbotDb` inspection, with no assertion weakened. No raw connection or transaction
replacement was introduced: `lock()`, the `_on_conn` read bodies, and the write-capable
handles are untouched, and their retirement is the rest of **M1.8**.

M1.8b typed the pool chunk apply boundary. `PoolBackfillChunkTx::commit` and `commit_with` — and
the one-scope `run_pool_chunk` door built on them — hand the driver's relational apply a
`PoolChunkApply`, minted only after the chunk's fence reconciliation, its per-scope exchange-row
and cursor validation, and its registry mirror preflight, over the very transaction the capability
then commits. The value has no constructor, no connection or transaction accessor, and no SQL
text: its typed methods are the V2/V3/V4 creation upserts, the two reads the apply keys its writes
with (a pool row by address and a V4 pool's update state), and the V3/V4 delta pair (compute
against committed state, persist the event-touched delta). The pool driver's relational half is now
`apply_chunk_relations` over that value; the Python chunk doors that briefly
consumed it were retired at hard cutover, so no production apply path calls `upsert_v2_pools_on_conn`, `upsert_v3_pools_on_conn`,
`upsert_v4_pools_on_conn`, `compute_v3/v4_liquidity_delta_on_conn`, or
`persist_v3/v4_liquidity_delta_on_conn` directly. The SQL bodies, their statement order, the fence
and registry ordering, the single-transaction rollback, the cursor-last write, the committed
cassettes, the SQL goldens, and the replay counters are unchanged. `compile_fail` doctests pin the
three doors that do not exist: minting the apply, borrowing the connection out of it, and rolling
its transaction back.

M1.8c typed the Aave chunk apply boundary. `BackfillChunkTx::commit` and `commit_with` hand the
protocol's apply an `AaveChunkApply`, minted only after the chunk's fence reconciliation, its
authoritative-cursor validation, and its registry mirror preflight, over the very transaction the
capability then commits. The value has no constructor, no connection or transaction accessor, and no
SQL text: its typed methods are the Aave chunk apply's asset, configuration, GHO, and position
writes, the reads those writes key, and the verification pass's reads. Both the write bodies and the
reads are the write substrate's own `_on_conn` bodies, relocated where a read had lived beside the
verifier; no statement text or order changed. `apply_canonical_deltas`, the chunk's
persist/verify/cleanup stages, and the substrate's commit-time reads now run over that value, so no
production Aave chunk apply path calls the raw `_on_conn` writers or the verifier's raw loaders
directly. The single transaction, the fence and registry ordering, the cursor-last write, the
rollback, the protocol's own verification-divergence typing, the committed cassettes, the SQL
goldens, the delta streams, and the replay counters are unchanged. `compile_fail` doctests pin the
three doors that do not exist: minting the apply, borrowing the connection out of it, and rolling
its transaction back.

M1.8d typed the chunk's preparation window, which is the writer-transaction-scoped seed and
verification read surface D2 requires. `BackfillWriter::prepare` mints an `AavePreparationTx`
over a short transaction of its own, only after the held fence, the authoritative market cursor,
and the registry mirror are proved still to name that writer, and it reconciles the fence again
before committing; a superseded run, a moved cursor or mirror, or a replaced fence refuses — the
first two before the body runs, the last by rolling the whole window back. The value has no
constructor, no connection or transaction accessor, no SQL text, and no cursor or registry write:
its doors are the seed's family reads (the market's assets, its contract roles, the chain's GHO
row, the demanded users, positions, and collateral configs) and its interning writes (ERC-20,
asset, user, and position rows), each the write substrate's own `_on_conn` body, plus the
verification read set `VerificationReads` names. `ChunkSeed::load` and both of
`process.rs::acquire_truths`'s load halves therefore take the preparation value, so no production
Aave seed or chunk-preparation read calls `lock()` or a raw `_on_conn` loader directly. The
phases stay separate — the candidate/reserve-fact RPC, the seed's window, resolution; then the
touched rows' window, the touched chain read, the full rows' window, the full chain read — so no
transaction or connection guard crosses an `.await` and an empty chunk opens no window. The
committed statement order is phase-equivalent: the corpus ledgers gain exactly one window's
`BEGIN IMMEDIATE`, cursor preflight, registry preflight, and `COMMIT` per chunk, while the delta
streams and canonical dumps are byte-identical. `compile_fail` doctests pin the four doors that do
not exist: minting the preparation, borrowing the connection out of it, rolling its transaction
back, and moving the cursor. Fixture support stays gated and inventoried: the preparation doors'
`Connection` implementation compiles only under `sql-ledger`, and the one whole-market identity
loader a unit fixture needs (`ChunkSubstrate::load_all_identity_families`) stays a
`#[cfg(test)]` raw read beside it.

Every write window here reads before it writes, so it is opened with the lock it will need: a
`BEGIN IMMEDIATE` transaction takes the database write lock at `BEGIN`, while a deferred one
takes its read snapshot first and only then asks to upgrade. When another writer has committed in
between, SQLite refuses that upgrade with `SQLITE_BUSY_SNAPSHOT`; when a competing writer holds the
lock it refuses with `SQLITE_BUSY` outright, because waiting would hold the read lock that writer
needs, and neither refusal consults `busy_timeout`. The two writers need not share a scope: markets
are unrelated rows in one database file, so two independent markets are exactly the pair that races.
Read windows are the other side of the same intent and stay `DEFERRED`: the bot's held read takes
one snapshot at startup and every read inside it sees that same cut, with no write lock taken.

M1.8e typed the Aave market lifecycle. `degenbot_db::aave_lifecycle::AaveLifecycleWriter` is
the capability: one private write connection plus the database's EXCLUSIVE maintenance hold for its
lifetime, and four deep operations — the typed market-target read a reset resolves before any chain
read, `activate` over a typed seed, `deactivate`, and `reset` (purge, cold-boot rewind, re-seed,
and the read-back facts in ONE transaction). The market existence and name-collision checks, the
activation and deactivation SQL, and the reset's composition and read-back moved into this crate;
`degenbot-aave` keeps the chain-metadata read and the typed seed mapping. The connection has no
accessor and the type has no `lock()`, transaction, or generic execute door — `compile_fail`
doctests pin all three — and it is refused while any participant or another maintenance operation
holds the fence, because the purge deletes rows a live run is applying to and the activation
completes the row a run reads its cursor from. The metadata read stays outside every transaction
and an unknown reset id refuses before it. The activation seed's one body is also the fixture
lane's door (`sql-ledger`, reached through `degenbot-aave`'s `fixture-seed`), because a recorded
capture's synthetic market writes its substrate inside its own seed transaction.

What remains of milestone one: the rest of **M1.8** deletes the raw production API
(`lock()`, the `_on_conn` doors, and the writer/raw connection handles) and closes the
milestone-one gates. The raw surface that is still live is named: the `_on_conn` read and write
bodies themselves (the pool `upsert_*` / `compute_*` / `persist_*` helpers, the `fetch_*_on_conn`
row reads, the Aave writers and loaders every typed door above delegates to — the lifecycle
capability's substrate included — and the `sql-ledger` seed codecs). No production caller reads or
writes through them any more: `cli-core`'s supported-registration seam, the last one, is the
registration capability's one-transaction composition (M1.8m4). Everything else that was named here
has left the list: the bot session's `AavePositionObserver` reads inside one read transaction
through `AavePositionReader` (M1.8m2), `degenbot-bot`'s `arb_engine::crawl` discovery source
reads through `PoolChainReadSession` (M1.8m3), and `degenbot_rs`'s per-pool update-state reads and
writes are the pool handle's typed doors already — the `lock()` spellings left in that shell are
`cfg(test)` fixtures, which no production build carries. Writer-internal
verification is not on that list: a pool chunk's pre-commit gate reads through the run's handle, an
Aave chunk's pre-commit comparison reads through its preparation window and its apply, and the
standalone Aave verifier reads through the diagnostic value below, as the standalone pool verifier
and the console's cursor snapshot read through the pool handle's, as the strategy's connector roster
reads through `PoolChainReadSession::connector_roster` (M1.8k), as the console's Aave operational
and maintenance reads and its guarded clear read through `aave_diagnostics` and
`RunRegistry::acknowledge_updater` (M1.8l), as the strategy's token joins and ranking evidence read
through the boot's one `TokenCatalog`, and the Python graph build, the settlement example's
discovery enumeration, and the crawl's five-operation discovery source through
`PoolChainReadSession` (M1.8m3). M1.8m (`G3X7HA`) closed the raw production doors, and M1.8n
(`KOYESD`) closed the milestone with the acceptance evidence map.
Connection ownership is no longer on that list either: both runners write through their handle
(see below). Continuous sync is **M2** work.

The verification reads are typed on all three of their halves now. `process.rs::acquire_truths`
loads the touched-position rows and the market-wide truth rows through the writer's preparation
window (see above), the compare-time half runs through the chunk's `AaveChunkApply` by way of the
same `VerificationReads` seam, and the standalone post-commit verifier the Python shell runs
outside a chunk loads through the diagnostic handle's `AaveVerificationTx` (see M1.8i), so a
pre-commit comparison and a post-commit verification read one statement each by construction.

The cold-boot contract bootstrap reads through the handle's typed doors and stops writing on its
own.
`run/fetch.rs::bootstrap_pool_contracts` resolves `ProxyCreated` rows over RPC, then interns them
through `BackfillWriter::prepare` — the capability that holds the fence — with
`AavePreparationTx::intern_contract_role` as its idempotent door, so the bootstrap holds no
connection, no transaction, and no `_on_conn` write of its own. What it keeps is its own shape: the
substrate it seeds is the `POOL`/`POOL_CONFIGURATOR` pair `build_fetch_spec` needs before the first
chunk's seed can even be built, and its read-back completeness check runs after the window closes
(see ADR-111 D1).

M1.8g gave the Aave updater the handle interface this record's D2 requires.
`degenbot_db::aave_updater::AaveUpdaterDb` is the run's ONE write authority: production's `open`
owns a `DegenbotDb::open_for_writes` connection, and the `sql-ledger`-only `borrow_fixture`
borrows the instrumented handle a capture suite armed, so the cassette's statement ledger is the
run's own SQL. The connection is private — no `lock`, no accessor, no transaction or general
execute door, pinned by three `compile_fail` doctests — and the type's other doors are the typed
reads a driver needs (the market row, the tracked contract rows, the chain's scaled-token set, the
GHO row) plus the two registry doors it needs outside a run (the predecessor record and the
run-less preview diagnostic). The capability that writes borrows the handle for its lifetime:
`BackfillWriter<'db>` holds it, and `acquire`, every `prepare` window, every
`BackfillChunkTx::commit`/`commit_with`, and `stop` take the lock inside their own synchronous
frames, so no caller can hold the write connection across an `.await` and no raw `Connection`
parameter survives on the Aave writer surface. A read-only build still carries the handle type and
the commit signatures beside it (the fixture borrow and `open` are the gated doors), so the writer
feature's shape is unchanged: `open` is the writer build's constructor and `borrow_fixture` is the
`sql-ledger` lane's. The Python seam, the console arm, the replay bench, the fixture recorders, and
both Rust test seams construct the handle; `run_aave_backfill` is the run's one entry point and
`run_aave_backfill_on_db` no longer exists.

M1.8h gave the pool updater the handle interface this record's D2 requires.
`degenbot_db::pool_updater::PoolUpdaterDb` is a pool run's ONE write authority: production's
`open` owns a `DegenbotDb::open_for_writes` connection and the `sql-ledger`-only
`borrow_fixture` borrows the instrumented handle a capture suite armed. The connection is
private — no `lock`, no accessor, no transaction or general execute door, pinned by three
`compile_fail` doctests — and the type's other doors split by kind. The write capability borrows
it: `PoolBackfillWriter<'db>` holds the handle and `acquire`, `PoolBackfillChunkTx::commit`/
`commit_with`, and `stop` take the lock inside their own synchronous frames, so no public door
takes a `Connection` or a write-capable `DegenbotDb` and no lock crosses an `.await`. The read
doors are the run's own reads on that same connection — the active exchange rows the spec loader
joins, the per-pool row and V3/V4 liquidity computes the read pass plans from, and the V3/V4
address, update-state, and tick-map reads the pre-commit gate collects — plus the two registry
doors a preview refusal needs (the predecessor record and the run-less diagnostic). Each delegates
to the read-only `_on_conn` body the substrate already owns and takes the lock only for that one
synchronous read operation — the body may issue several statements inside it; no SQLite read
transaction is opened — so the pre-commit gate's RPC still runs with no lock held *and* the
statement ledger still records one run's SQL: the fixture lane's parity depends on those reads riding the same instrumented
connection, which is why they are handle doors rather than a second read-only open. A read-only
build carries the type and the writer signatures beside it (the fixture borrow and `open` are the
gated doors); the Python V2/V3/V4 and empty-cursor chunk doors, the console's `pool update` arm,
the recorder, the capture generator, the replay bench, and every suite construct the handle.

M1.8i typed the standalone Aave verification and the post-run zero-balance cleanup.
`degenbot_db::aave_updater::AaveVerificationTx` is that diagnostic read value:
`AaveUpdaterDb::open_read_only` opens the handle over the read-only open (`query_only=on`, no
run, no fence), and `AaveUpdaterDb::verification` runs a caller's load inside ONE deferred
`SQLite` read transaction it rolls back before returning, so a touched-position load and a
market-wide truth load cannot straddle two instants and no transaction or connection crosses the
anchor and batch reads that follow. The value has no constructor, no connection or transaction
accessor, and no commit door, pinned by three `compile_fail` doctests, and its five doors are the
same `DegenbotDb::*_on_conn` bodies a chunk's `AaveChunkApply` and a preparation window's
`AavePreparationTx` read, so the standalone verifier and both writer-internal halves name one
statement each. The Python shell's `verify_touched_positions_on_chain` and
`verify_all_positions_on_chain` open the read-only handle and load through that value instead of
`DegenbotDb::open` plus a caller lock; `VerificationReads`' raw `Connection` implementation and
both standalone `_on_conn` helpers (`verify_touched_positions_on_conn`,
`cleanup_zero_balance_positions_on_conn`) are deleted, and the trait keeps its three typed
implementations. `AaveUpdaterDb::cleanup_zero_balance_positions` owns the post-run sweep: it takes
the handle's lock, runs the collateral and then the debt DELETE in exactly one transaction,
commits, and answers the same `Result<(), DbError>` the deleted helper answered, so the Python seam
and the console's completion path open the typed handle and spell no lock, connection, or
transaction. Rows, divergence types, touched-user filtering, decode refusals, the caller-selected
anchor, the provider construction order, and every RPC request are unchanged: no `Observation` is
acquired, no provider call moves, and no cassette or golden byte changes.

M1.8j typed the standalone pool inspection and its cursor snapshot.
`degenbot_db::pool_updater::PoolDiagnosticTx` is that diagnostic read value:
`PoolUpdaterDb::open_read_only` opens the handle over the read-only open (`query_only=on`, no
run, no fence), and `PoolUpdaterDb::verification` runs a caller's load inside ONE deferred
`SQLite` read transaction it rolls back before returning, so a pool's committed state and its
full tick map are one snapshot and no transaction or connection crosses the chain reads that
follow. The value has no constructor, no connection or transaction accessor, and no commit door,
pinned by three `compile_fail` doctests, and its V3/V4 doors pair the same
`fetch_*_pool_update_state_on_conn` and `fetch_*_liquidity_map_on_conn` bodies a chunk's
`PoolChunkApply` and the pre-commit gate read — the map at the state's own snapshot block —
answering the domain-owned `PoolVerificationState`, whose `into_update` is the
`ComputedLiquidityUpdate` an on-chain verifier compares. The Python shell's
`verify_liquidity_map` and the console's `pool verify` arm therefore open the read-only handle
and load through that value instead of `DegenbotDb::open` plus a caller lock. The console's
per-exchange resume snapshot rides the same frame: `PoolUpdaterDb::exchange_resume_cursors` reads
the `read::fetch_exchange_resume_states_on_conn` body, so a failed `pool update` reports the
cursors it left behind without opening a `rusqlite` connection of its own and
`degenbot-cli-core` no longer names `rusqlite` outside its tests. Return shapes, the missing-pool refusals and their texts, the FFI error mapping, the Python
stubs, the provider construction order and its one-build lifecycle, the chain binding, the
caller-selected anchor, and every RPC request are unchanged: no `Observation` is acquired, no
provider call moves, and no cassette, golden, or replay counter byte changes. At v24 `exchanges`
is configuration only (`id, chain_id, name, active, factory, deployer`), legacy marker columns are
dropped, and discovery completeness lives in `exchange_discovery_state` with chain-qualified doors
and independent `covered_from_genesis` claim / scanned triple (claim-only is a valid positive
state). `exchange_sync_status` is the derived subject-union read model (configured exchanges LEFT
JOIN discovery, cursor aggregate, and run registry; configured never-run exchanges appear once,
orphan registry rows are composed outside the view by the reader spine), feeding probe-backed
`pool status` and `database status --json` with the `pending`/`incomplete`/`missing_cursor`
vocabulary, sticky-unknown floors, and `RunRecord::health(probe, None, now_ms)` health that never
judges cursor lag. The resume snapshot's vocabulary is the shared per-pool one: cursor-less
registered subjects in the `pools` ∪ managed-V4 union are manufactured as `pending` and counted in
`missing_cursor` and `incomplete`, `ExchangeResumeState` carries `incomplete`/`missing_cursor`
with the sticky-unknown coverage floor, and the read agrees row-for-row with
`exchange_sync_status`. Because v24's contraction is irreversible to older binaries, production
upgrade requires a verified pre-upgrade `database backup`; rollback is normal
`degenbot database restore` with REQUIRED `--previous-binary` (automatic normalized Stage-B golden from a
manifest-free copy of the digest-verified source, Stage A/Stage B validation while the live
destination stays fenced/quarantined/manifest-tracked, fail-closed `PUBLISHED` hold requiring
`degenbot database restore --recover`, `RecoveryRequired` normal-open refusal, and the `run_bot.sh`
manifest launcher guard). The restore runbook/checklist is `docs/cli/database.md`.

M1.8k typed the strategy's connector-roster read.
`PoolChainReadSession::connector_roster` answers the V2 species rows (with their discovered
directional fees), every V3 species' rows, the V4 managed pools, and the unsupported-family rows as
ONE aggregate read inside the session's one transaction, through the chain-only scope the
chain-wide lookups already use — so a boot can no longer assemble a roster from four cuts, and the
consumer no longer names a subclass table. The V3 fork enumeration is the species manifest's, and
the index keeps its own ordered fork table (pinned to the manifest by a test) because the fork
order IS the pre-ranking fallback an unranked fan walks; a column that does not fit its target type
is still skipped and counted, never a boot failure. The driver boot acquires the chain head from
the production `ObservationProvider` before the read transaction opens and drops the session
before the layout probe and the ranker attach, so no RPC runs inside `SQLite` and none runs while
a read session is alive. `observe_pool_chain` keeps its observed contract — a caller that has
observed the chain passes its `Observation` — and the one production caller that must read a
database it cannot observe, the offline boot, states that by opening the separately named
`DegenbotDb::read_pool_chain`; the session then reports that it holds no evidence. The raw per-family roster doors
(`fetch_v2_discovery_rows`, `fetch_v4_discovery_rows`, `fetch_unsupported_pool_addresses`, and
the unused `fetch_connector_pool_rows`) are deleted; the `_on_conn` bodies remain the roster's
own substrate. Empty-roster refusal, chain filtering, V2 discovered fees, V3 fork/layout selection,
V4 hook exclusion and its counters, and the unsupported-family keys are unchanged, and no cassette,
golden, or replay counter byte changes.

M1.8l typed Aave's operational and maintenance reads. `degenbot_db::aave_diagnostics` is the read
boundary a committed market is inspected through: `AaveUpdaterDb::market` (the natural-key
lookup), `active_markets` (the update walk's worklist, in catalog order), `purge_plan` (the
`--dry-run` plan: the market row the natural key named and the `COUNT` per relation a purge of
that row removes), `market_digest` (the completed-market record's market facts and ten table
digests), and `account_positions` (one named market's account row and its collateral and debt
positions), each answering a typed value. Every door owns ONE deferred `SQLite`
read transaction for its whole body — the crate-private `AaveUpdaterDb::read_snapshot` frame the
diagnostic verification value already rides — and rolls it back before returning, so a
multi-statement body runs against one snapshot and no caller holds a transaction, a connection, or
a snapshot afterwards; two `compile_fail` doctests pin the two spellings that would escape that
frame (a caller-supplied connection, a caller-opened transaction). The bodies are the substrate's
own reads, so `active_markets` and the market-existence read gained the `_on_conn` twin every
typed door delegates to, and a typed answer cannot drift from a raw one. No door acquires an
`Observation`, builds a provider, or reads the chain, so the console's lazy behavior is unchanged:
`aave deactivate`, `aave digest`, `aave reset`, and `aave position show` open one read-only handle
and spell no lock, connection, or `_on_conn` read, and `aave update` opens one for its worklist.

The clear-updater acknowledgement moved into the registry as `RunRegistry::acknowledge_updater`:
it takes the exclusive maintenance hold first, opens the write database itself, reads the record
under that hold, and acknowledges the version that read returned — the same fence-first ordering,
the same expected-version compare-and-swap, the same ack/fence report, and the same
`RecordMissing`/`NothingToClear`/`ClearMismatch`/`RecordChanged` refusals — so `cli-core`'s arm
names neither a lock nor a `Connection`, and the guard-taking `acknowledge` primitive stays inside
the registry's own composition: it is still public for the substrate and its suites, but no
production caller spells it any more, and the console composes only the one operation.
Its refusal type is staged, not merged: `UpdaterClearError::Database` carries the fence and open
refusals and `UpdaterClearError::Coordination` carries the record's own, so a `SyncError::Db` a
record read reaches keeps the coordination family a staged clear reported instead of being
relabelled as the database's. Digest bytes, the natural-key and table
ordering, position rows and their `Unknown` symbol fallback, missing-versus-inactive market
answers, every purge-plan count, the acknowledgement and exit dispositions (`75` for
`RecordChanged`, `69` for a missing record, the maintenance refusal reported as a database
failure), and every RPC order and count are unchanged, and no cassette, golden, or replay counter
byte changes.

M1.8m2 typed the last Aave production reads on the run path and the bot's position observer.
`AaveUpdaterDb`'s read doors are the substrate's `_on_conn` bodies on the handle's own connection,
and the composition a run builds from them — `fetch_aave_fetch_spec_rows`, a market's contract
roles beside the chain's scaled-token set and its GHO row — owns ONE deferred read transaction.
`build_fetch_spec` reads its spec through that door, so the spec a run's first chunk is fetched
against cannot be composed from two instants; the bootstrap's current-row read and its post-window
completeness re-read stay separate one-statement doors around the RPC between them, so no
transaction spans a chain read. `degenbot_db::read_session::AavePositionReader` is the bot's typed read-session
factory: one deferred transaction over the market a position's pool CONTRACT resolves to, minting
`AavePositionRead` as the only value a caller reads through, with `account` as its one
address-keyed door. The observer runs its freshness decision inside that transaction and answers
before any account row on the short-circuit arm, so an unserved market, an unadvanced one, and a
stale one cost the market read alone and the reading is one cut of the updater's state; three
`compile_fail` doctests pin the absent connection accessor, commit, and mint. No provider is
reachable from either door, and every refusal, freshness order, output, and RPC order is unchanged.
The corpus ledgers gain exactly one window's `BEGIN DEFERRED` and `ROLLBACK` around the
run-start spec composition — the replay-surface authority's statement counts move by two per Aave
run and the committed ledger goldens regenerate byte-identically, while every delta stream, DB
dump, RPC counter, and cassette byte is unchanged. The per-chunk refresh keeps its two one-statement
doors: each is a single snapshot already, and the per-chunk statement budget the replay-surface
authority tracks stays what it was.

The Aave chunk seed is no longer a named boundary: `ChunkSeed::load` reads its families and
interns the identities resolution may name inside the writer's own preparation transaction, which
commits before resolution begins — so the identities are durable when a chunk later refuses, and a
seed that refuses rolls every one of them back. Its reserve facts are still acquired over RPC
BEFORE that window opens, which is what keeps the plan's no-RPC-inside-a-transaction rule intact.

M1.8m3 typed the last strategy, Python-shell, example, and discovery-source reads. The strategy's token joins are
one value now: the boot reads the chain's `TokenCatalog` inside the connector roster's own
transaction and hands it to `MarketContext`, so the frame pipeline resolves both directions against
the snapshot the index edges came from and no frame pays a read; `deep_pair_ranking_evidence` takes
that catalog instead of a database handle, and its ranking (RPC) runs after the read and never inside
a session. The offline probe lane names one coherent read door of its own
(`FixtureDb::token_catalog`, the same body every typed door runs), because an in-memory fixture has
no file a read session or a held read can be scoped to.
`PoolChainReadSession::path_graph` is the chain-scoped graph door — the edge list and the
candidate-token set from one transaction, so a candidate filter can never be applied to edges read
at another instant — and both consumers whose whole job is that graph read it through the door: the
Python `build_path_graph` (through the explicitly named unobserved `read_pool_chain`, since it
receives a file path and no node) and the `sweep_snapshot` criterion bench, which also resolves its
two token ids from the session's `token_catalog`, so the benchmark spends the production reads and
names no fixture handle and no per-call data door. The settlement example's discovery enumeration
takes the same unobserved chain session, and so does `degenbot-bot`'s `arb_engine::crawl`
discovery source: `DbDiscoverySource` holds the read handle and a chain-only `PoolChainScope` and
answers its five `DiscoverySource` operations — the edition fingerprint, the boundary id join and
the sentinel ids from the chain's `TokenCatalog`, the candidate set and the edge list from
`PoolChainReadSession::path_graph` — each in ONE session, so the crawl's read timing per operation
is what it was and no connection, transaction, or session outlives one call. Its suite proves both
halves: every operation's answer is the per-call door's own, and an exclusive maintenance hold
refuses all five, which only a shared-participation session can be refused by. The Python seams that
were already typed — the chain reader, the pool and Aave snapshot readers, the Aave updater's doors,
and the construction IO — name no raw data door and are unchanged. Every ledger row, discovery count, graph node and
candidate-token count, the Python `ValueError` mapping, and the generated stub surface are
unchanged — the graph builder's docstring, which the stub carries, is the only stub byte that
moved, and it states the door it now calls.

M1.8m4 typed the console's registration and exchange compositions, which were the last production
callers of the raw API. `degenbot_db::SupportedRegistrationWriter` is the registration capability:
one participant-guarded write handle, and `register` takes the caller's whole supported set as a
plan and runs the existence read that gates each identity, the get-or-create exchange write, the V4
`pool_managers` row beside it, and the bare market write inside ONE transaction — so the
registration is idempotent by construction and a half-registered database is not a state it can
produce (its suite proves the rollback: a refused market INSERT leaves the exchange half unwritten).
The plan states identities; the registry resolution and the chain-id range check stay in
`cli-core`, which now names no database handle in that seam. `ExchangeConfigWriter` grew the two
compositions the arms needed: `activate` — get-or-create, the cursor state machine, and the V4
manager row in one transaction, reporting an already-active row without writing — and
`deactivate_named` — the by-name read that decides and the flag it clears in one transaction,
reporting an absent pair and an already-inactive row as themselves. `exchange list` reads through
`DegenbotDb::read_pool_chain`: one chain-only `PoolChainScope` per chain and
`PoolChainReadSession::exchange_by_name` inside it, so a chain's states come from one cut and the
arm holds a read handle rather than a door. `record_updater_cassette`'s seeded-exchange lookup takes
the same session. Every statement the retired doors ran is still run, in the same order, by the same
`_on_conn` bodies — the composition only collapses the per-operation `BEGIN`/`COMMIT` pairs into
the one transaction each action owns, and the two `_on_conn` helpers it composes are
`pub(crate)` rather than private. Command outputs, the missing/inactive answers, the
`CursorResetRequired` activation refusal, the exit-code mapping, and the registration and exchange
test suites are unchanged; no cassette, statement-ledger, DB-dump, or delta-stream byte moves
(registration and activation never appear in a recorded ledger path, and the standing EVM-oracle/adversarial
capture drift gates regenerate byte-identically).

M1.8m closed the raw production doors. `DegenbotDb` hands no caller a connection any more: `lock` and `try_lock` are crate-private, `main_database_file` is the whole public identity surface, and every `_on_conn` SQL body in the always-compiled modules and in the write substrate is `pub(crate)`, reachable only through the typed doors that delegate to it. `RunRegistry`'s connection-bound operations (`load`, `start`, `record_status`, `heartbeat`, `stop`, `acknowledge`, `record_diagnostic`, `record_diagnostics`) move behind the `sql-ledger` lane, with `pub(crate)` bodies beside them, so the guarded clear's own composition, each updater handle's `run_record` and diagnostic door, and the read session's registry mirror still run the one body they always ran. The raw bodies with no caller at all are deleted (the asset-row and debt-refresh-context lookups, the whole-DB digest alias); `AssetRow` stays as typed in-memory vocabulary. The one raw surface left is the fixture lane: `FixtureDb` (`sql-ledger`, or this crate's own tests) owns the lock, the `try_lock` probe, and the `_on_conn` wrappers a fixture drives, and it shares its handle as an `Arc<DegenbotDb>` — safe exactly because that handle has no public connection door. The handle's typed boundary and the fixture exception are stated in the module documentation. Nothing else moves: no command output, refusal, exit code, RPC order, statement-ledger row, DB-dump byte, delta stream, or golden.

WP3 grew that fixture exception by exactly the exchange-configuration primitives and deleted the
legacy doors beside them: `DegenbotDb::upsert_exchange` / `set_exchange_active` /
`upsert_pool_manager`, the id-keyed `ExchangeConfigWriter::set_exchange_active` and its PyO3
method, and the orphaned `*_transaction` wrappers are gone, while the `*_on_conn` bodies are
unchanged. `FixtureDb` carries `upsert_exchange`, `set_exchange_active`, and `upsert_pool_manager`
for in-memory and `sql-ledger` fixtures; production composes through `ExchangeConfigWriter`
(`activate` / `deactivate_named`, plus the independent `upsert_exchange` / `upsert_pool_manager`
pre-registration and manager-repair doors). The already-active no-op and the activation cursor
state machine keep their exact semantics. The three fixture generators migrated to `activate` and
were compared A/B against a regeneration at the WP3a baseline in an isolated worktree: every table
cell of each generated database (masking the `updater_run_registry` per-run identity, process,
fence inode, database path, and timestamps) and every regenerable expected JSON match between the
trees, which places the remaining divergence from the committed historical fixtures — absent run
records and identity floors, and the liquidity seeds' chunk-stamped markers — at the baseline, not
at this migration. The committed fixture files were left byte for byte as they were.

M1.8o closed the reset half of D10: `degenbot aave reset` acknowledges the record that declares
`aave reset` inside the transaction that purges and re-seeds the market, pinned to the version that
clear produces, and writes no acknowledgement for a record declaring another clear, for a record
that owes none, or for a market with no record. M1.8p made the D11 disposition table the console's
only route to an exit code, so every run stop and every acquisition refusal reaches `0`/`75`/`64`/
`69` through one site and a stopped market is never rendered as an advance.

M1.8q added D11's remaining read surface: `degenbot database status` renders one read-only snapshot
of every registered projection and every current run record through
`degenbot_db::read_updater_status`. The capability takes no chain observation — so it issues no RPC
and cannot judge the lag axis — and no exclusive maintenance hold: shared participation and the
ordinary schema gate are taken before the file opens, then ONE query-only transaction reads
`aave_v3_markets`, `exchanges`, and `updater_run_registry` (`RunRegistry::records_on`) with each
scope's fence probe beside it. The projection row is authoritative for the cursor and for continuous
eligibility, so `ContinuousEvidence` separates a stored claim from the observation that proves it: a
`not_evaluated` projection, and a stored claim whose finalized height or time is missing, are never
rendered eligible. Health is derived from the fence probe and the record's heartbeat alone, a
projection whose row is gone is still reported so an intervention cannot hide, and the console folds
the most severe outstanding disposition into D11's exit table — where a record whose declared clear
is acknowledged at its current version no longer blocks.

The maintenance fence and the eligibility/status machinery are live decisions, not pending work:
fencing exists today, `ContinuousResetRequired` is a reachable status today, and the console reads
that status today. Continuous sync landed with milestone two: `degenbot aave sync` drives one
foreground run through the reusable `ContinuousSyncRunner`, over the same fence, eligibility, and
status surfaces this record decides.

## Context

The current database interface cannot express what a reader needs, and it leaks authority the
caller should never hold.

- `DegenbotDb::lock()` publicly exposes the connection. Every caller that names it becomes its own
  coherence implementation.
- A pool's liquidity stamp and liquidity map can be read independently, so their consistency
  depends on which handle the caller happened to wire.
- Aave startup reads the market row and the projection anchor in separate snapshots.
- The bot receives write-capable DB authority for token metadata at construction.
- Aave has a per-market file lock, pool update has only an optimistic cursor marker, and reset,
  heal, compact, cutover, and schema-at-open share no global participant exclusion. Two unrelated
  processes can therefore race a file-level operation against an active writer.
- Existing status and heartbeat surfaces are process-local. No cross-process record says which run
  owns a projection, what it last committed, or why it stopped.

The consequence is that availability, coherence, and exclusion are caller conventions. A reader
cannot state "I require healthy current state" or "I require finalized state" and receive a typed
answer; a writer cannot be prevented by type from minting a recovery transaction; and maintenance
cannot be prevented from running against live participants.

## Decision

### D1 — `degenbot-db` owns coherence

The seam is implemented inside `degenbot-db` with internal modules for read sessions, policies,
the run registry, fences, and transaction capabilities. No new crate is created: the tokens must
wrap private connection and transaction state, and a new crate boundary could only expose it again.
Protocol crates retain protocol mapping and semantics but name no SQL and hold no raw connection.

SQLite is local-substitutable. Tests use real in-memory or temporary databases through the same
public interface. No ports-and-adapters layer and no query DSL is introduced; internal
query-only SQL stays inside `degenbot-db`.

### D2 — Handle authority is role-specific

- A **reader** handle exposes read sessions only and is physically `query_only=on` as a second
  line of defense.
- A **writer** handle exposes capability acquisition and observation while no write transaction is
  active. It does not mint independent `Current` or `Finalized` proofs about its own uncommitted
  run.
- Updater reads needed for seeds and commits use the writer transaction's scoped read interface,
  never `RequireCurrent` against the writer's own lifecycle.

The role types are distinct nominal types (optionally aliases over a role-parameterized handle).
A reader cannot reach a writer transaction, and the engine cannot request a write-capable handle
for construction.

### D3 — Reads declare one of three policies, and policy markers have private constructors

The only public read constructors are equivalent to:

```rust
reader.observe(...)
reader.require_current(scope, observation, ...)
reader.require_finalized(scope, observation, ...)
```

There is no public generic `read_at::<P>()` through which a caller can mint a marker without
validation. `ReadSession<P>`, the policy markers, and the finality witnesses have private
constructors, so a forged policy is a compile error rather than a review finding.

Policy meanings:

| Policy | Requirement | Refusal |
|---|---|---|
| **Observe** | coherent data plus status, no availability requirement | none for state freshness; the displayed status is the caller's to judge |
| **RequireCurrent** | lifecycle `Following` and derived health `Live`; the caller explicitly accepts unfinalized head state | `NoStatus` when no status row exists — never a silent downgrade to Observe |
| **RequireFinalized** | state at or below the actual finalized watermark | typed refusal carrying the observed status |

`Observation` carries the caller-acquired `observed_at`, chain head, and — when the policy needs
it — the actual finalized watermark. Its age is checked with the status read: evidence older than
30 seconds returns `ObservationStale` for `RequireCurrent` and `RequireFinalized`; `Observe`
displays that age rather than hiding it. `degenbot-db` defines an injected `ObservationProvider`
trait and private evidence constructors; `degenbot-rpc` implements the production adapter over
`AlloyProvider` while tests use local fakes. Observing a chain is not a protocol, so that adapter
is chain-generic: `degenbot-aave` re-exports the same type, and every read family — Aave markets
and pool chains alike — injects it. The edge runs `degenbot-rpc -> degenbot-db` only, so the read
layer gains no wire dependency and `degenbot-db` never depends on `degenbot-rpc`: no read door can
reach RPC. The host/facade constructs and injects that adapter into read sessions and bot
construction, and the Python shell's `ChainObservationAdapter` is gated by `rpc` with
`Unavailable` in no-rpc builds. Truth is relative to the injected provider.
RPC and clock acquisition happen before the read transaction opens; no RPC runs inside a database
transaction.

Each decision read:

1. Holds shared global maintenance participation for its lifetime.
2. Opens one SQLite read transaction.
3. Reads scope status first for `RequireCurrent`/`RequireFinalized`.
4. Validates the policy. `RequireCurrent` additionally probes the projection writer fence without
   mutating it using `LOCK_SH|LOCK_NB` take-and-release: an active run whose fence is free is
   `Stale` immediately, even inside the heartbeat grace period. A missing lock file with an active
   run is `Compromised`, not `Stale`. `RequireFinalized` does not require a live writer.
5. Executes all relational reads through that transaction.
6. Returns a policy-tagged result, or a typed refusal containing the observed status.

A `FinalizedAt` witness is a two-phase proof relative to a typed RPC observation:

1. A coherent cursor peek returns the scope's height and origin.
2. The RPC door returns `FinalityEvidence { finalized_watermark, cursor_height,
   canonical_cursor_hash }` with a private constructor and hash-pinned lineage.
3. `require_finalized` opens the proof transaction and requires an unchanged cursor height, a
   matching stored hash, origin `Forward` or `Continuous`, and a height at or below the watermark.

A changed height returns `CursorAdvanced`. Missing or noncanonical evidence fails closed.
`Unknown` and `ColdBoot` receive typed refusals. Pool standalone verification uses coherent
`Observe` plus its exact target and does not mint this Aave finalized witness: the session marker
alone never certifies arbitrary rows.

**One freshness contract, both families (Q13, 2026-12-04).** The read policies are family-blind: a pool
chain and an Aave market answer `RequireCurrent` from the same session and the same status rows, so one
judgment covers both and no second freshness notion may appear for the pool family. A strategy's
DECLARED INPUTS are the unit of that judgment — the `AaveStateDependency` gate D7 describes generalizes
to every declared input, pool chain state included, and a strategy arms only when every one of them
reports current. A partial answer is a refusal, never a per-input fallback to `Observe`. The
`FinalizedAt` witness keeps its shape and narrows with ADR-111 D7: the stored origin it accepts is
`Continuous`, and `Forward` names only the pre-cutover state that adopts through the canonical check on
its first unified run.

### D4 — Reads are domain-family doors, and unsafe separations are coherent aggregates

One read session exposes domain-family doors:

```text
read.aave()
read.pools()
read.tokens()
read.discovery()
read.sync()
read.inspection()
```

Simple lookups stay simple. Related facts whose separation would be unsafe return decision-shaped
aggregates: `PoolSnapshot` (liquidity map and its update stamp), `MarketSnapshot<P>` (market rows,
cursor, sync status), `MarketSeedFacts` (complete writer-scoped resolution input), `Inspection`
(coherent operator report), `Audit<FinalizedAt>` (settled export with an unforgeable witness),
`TokenCatalog`, `PathGraph`, `PoolConstructionInput`, `AaveMarketSnapshot` (users with debt, price
oracle, asset set), and `AaveAccountSnapshot` (user row, collateral positions, debt positions,
collateral configuration).

An Aave account read is scoped by the session's own market: the user row resolves by
`(market_id, user_id)`, so a user id from another market on the same database misses rather than
crossing scopes. The PyO3 position query owns one injected observation and exposes exactly those
two doors; its per-field read methods do not exist.

One read deliberately does not carry a `ProjectionId`. A pool snapshot spans every
pool-exchange writer scope on one chain, so no single exchange id names it, and inventing one
would fabricate a fence no updater holds. It therefore has its own scope —
`PoolChainScope { database, chain_id, family }` (the family absent for a chain-only scope),
canonicalizing the database exactly as
`ProjectionId` does — and its own session, `PoolChainReadSession`, which holds shared
maintenance participation, one read transaction, and the caller's observation and nothing else.
That session is read-only by type because a chain-family read has no single status to judge: no
run-registry status, no `RequireCurrent` or `RequireFinalized` admission, no writer
acquisition, no raw connection. `PoolChainScope` is not a `ProjectionFamily` member, is not
accepted by a `ProjectionWriterGuard` or a registry record, and cannot mint a current or
finalized proof. Its doors are coherent aggregates: `PoolSnapshot` (one pool's map and that
pool's OWN `liquidity_update_block`, with a reference whose family is not the scope's refused
rather than answered from the other family's rows), `PoolChainSnapshot` (the family's newest
exchange stamp and the pool membership as typed `PoolKey` identities), and
`PoolChainLiquiditySnapshot` (every pool's map with the chain identity it was read for), each from
the session's one transaction. The chain aggregate is deliberately two doors: materializing every
pool's tick map is a full scan of the chain's liquidity rows — the most expensive read this crate
offers — so a caller that wants only the family's clock or its membership must not pay for it, and
the bulk read keeps its maps and their chain/family identity in one transaction. Both halves of the
per-pool read resolve against the scope's own chain — a V3 pool address or a V4 manager/hash pair
is unique only within a chain, so a chain that holds no such pool misses instead of answering with
the identically-spelled pool another chain stores.

The session also answers the chain's one-fact lookups from that same transaction: the discovery
rows, the token catalog (its token rows, address index, and protocol-sentinel ids as one
aggregate), the graph edition, one exchange row by id or by name, and one pool row by address.
Those facts belong to no single pool family, so `PoolChainScope::chain` names only the chain; the
pool-family doors refuse a chain-only scope with `ScopeError::ChainScopeHasNoFamily` rather than
guessing the family it left out, and an exchange id that resolves a row on another chain answers
none. One owned observation-backed `DatabaseChainReader` is the Python consumer of those doors, and
the free raw-read functions they replace are retired rather than kept as shims. The projection-scoped `Observe` session takes
that chain from its own `PoolExchange` scope and refuses a scope that is not a pool exchange with
`ScopeError::UnsupportedFamily`; only the database-scoped held boot cut, whose cut names a
database rather than a chain, keeps the address-only resolution.

The per-pool stamp is the correction this door makes explicit. A snapshot's ticks are stamped from
that pool's own update block — the block its map is exact at — never from a separately read
chain-wide newest exchange block, which belongs to no single pool's rows: two pools stamped at
different blocks are two different clocks. A pool whose own row carries no stamp at all reports
no stamp, rather than inheriting one from the chain.

Bot construction uses closure-scoped one-shot reads and a policy-marked held read. The held form
generalizes `RetainedSnapshotTx`: all assembler handles share one frozen cut, new holders are
refused once closing starts, and close uses the existing bounded tracked-holder drain. Concurrent
holder ownership is retained, and the obsolete "advancement is an operator discipline violation"
canary is removed because advancement is expected. No public generic query trait is required.

### D5 — Writes are typed capabilities

```text
BackfillWriter   -> BackfillChunkTx   -> relational apply only
ContinuousWriter -> ContinuousChunkTx -> relational apply + frames/deltas/checkpoints
StartingWriter::catch_up -> BackfillChunkTx -> journal-free baseline catch-up only
StartingWriter::finish_baseline/resume -> ContinuousWriter (consumed on success)
MetadataWriter   -> token metadata only
MaintenanceGuard -> reset/heal/compact/cutover/upgrade/clear only
PreviewGuard     -> pending-ceiling diagnostic write only
BackupGuard      -> pinned backup only
```

The pool family reads the same way one level tighter: `PoolBackfillChunkTx::commit` hands the
driver's relational apply a `PoolChunkApply` — a typed surface over the chunk's own transaction,
minted only after the chunk's fence, cursor, and registry preflight and exposing neither the
connection, nor SQL text, nor transaction control — so the apply can create pool rows, read the
state those rows key, and compute and persist a V3/V4 delta, and can do nothing else with the
transaction the capability is about to commit.

Every writer acquisition creates a new `RunId` and writer epoch in the run registry, after checking
previous terminal dispositions. An `InterventionRequired` record whose `clear_ack` does not match
its current `record_version` refuses as `ClearRequired` (69), naming the `ProjectionId` and the
declared clear. An `OperatorActionRequired` record refuses as `OperatorActionPending` (64) only
while the incoming request repeats the refused target/mode and the current comparison still fails;
an identical target proceeds once finality makes it eligible, and a corrected spec or compatible
mode supersedes without a clear. Pending ceiling actions take one lock-free pre-fence
latest/finalized preview, advisory only, and a fresh authoritative post-fence recheck that wins any
disagreement; preview failure writes its diagnostic under `PreviewGuard` instead of proceeding
blind.

A multi-scope acquisition is all-or-nothing: any blocking record refuses the whole run, and clean or
retryable scopes proceed only when every pending action is resolved. Preview diagnostics follow the
same rule — evaluate every observation, take sorted `PreviewGuard`s only for
diagnostic-producing scopes, revalidate predecessor identities, then commit every diagnostic
atomically or none. An all-eligible preview takes no preview guard and therefore cannot fail from
the preview phase.

`RunId`s are never derived from a cursor. Every semantic chunk transaction carries the `RunId`,
epoch, expected parent cursor, and scope; a multi-exchange pool run uses one `RunId`/epoch across N
per-exchange records, each with its own expected parent. `commit(self)` compare-and-swaps every
active run identity and epoch, expected parent, and fence device plus inode inside that
transaction, reconciled with `stat(path)` so `NotFound` is compromised (`fstat(fd)` would only
report the originally held inode). Any mismatch rolls the whole chunk back.

Conflict outcomes are distinct:

- `StaleWriter` — superseded run identity or epoch. The run exits locally through
  `Stopping -> Stopped` with a last error but writes no terminal record: the successor row is
  authoritative and logs the predecessor.
- `CursorMoved` — expected-parent mismatch inside a valid epoch. Aave backfill re-reads and
  verifies canonicity; continuous enters `Recovering` only for a noncanonical cursor. A canonical
  but unexpectedly moved cursor enters `Failed`/`FenceCompromised` with no adoption and no
  mandatory history deletion. Pools re-plan up to the existing four-retry cap, then exit
  `Stopped`.
- Fence replacement while held returns `Failed`/`FenceCompromised`.

Only a successful compare-and-swap advances relational state, cursor, evidence, and the run record
atomically.

Authority is expressed by type, not by convention. Backfill and `StartingWriter` catch-up cannot
call recovery persistence at all. `StartingWriter` is the only phase exposing `catch_up`/resume,
and finishing either consumes it into `ContinuousWriter`, so `Following` cannot mint a
journal-free transaction or skip its required frame. Metadata writers cannot reach projection
methods. Maintenance and backup functions require their guards in the signature.

### D6 — The run registry is the cross-process run record

One current record per projection scope, not an unbounded heartbeat log. A record carries:

- canonical DB identity and `ProjectionId`;
- `RunId`, writer epoch, process identity, and mode (`Backfill | Continuous`);
- fence device and inode captured at acquisition and reconciled on probes and commits;
- lifecycle and pause/failure reason;
- the mirrored numeric cursor, terminal resume-anchor hash, or continuous branch cursor — the
  projection rows remain authoritative;
- mirrored cursor origin (`ColdBoot | Forward | Continuous | Unknown`);
- observed head and finalized watermark;
- heartbeat and writer start/stop timestamps;
- recovery-evidence rows and bytes, and checkpoint identities;
- continuous eligibility (`NotEvaluated | Eligible | ContinuousResetRequired`) with the finalized
  observation that produced it and that observation's timestamp;
- last error;
- terminal disposition (`Clean | Retryable | OperatorActionRequired | InterventionRequired`);
- record origin (`RunOwned | Diagnostic`), where a run-less preview-failure diagnostic records
  predecessor identity and is authorized only by `PreviewGuard`, never by a fabricated epoch;
- predecessor `RunId` and `superseded_record_origin`, preserving both the latest RunOwned
  ancestor and the immediate superseded record kind;
- a monotonic per-projection `record_version`, incremented by every diagnostic, administrative,
  reset, or run write;
- an optional `clear_ack` (`cleared_at`, reason, `record_version`, predecessor identity, record
  origin), written only by `MaintenanceGuard` after record and fence revalidation;
- the refused raw target spec and command family when the disposition is `OperatorActionRequired`.

Continuous eligibility and its finalized observation are projection-persistent beside the Aave
cursor (`continuous_eligibility`, `continuous_observed_finalized`, observation timestamp), not
run-owned state: run supersession never alters the cursor, the hash, the origin, or that evidence.

Logs, traces, and metrics hold history. Every chunk updates status in the same transaction. An idle
heartbeat uses the same writer fence and `RunId`/epoch compare-and-swap without moving the cursor;
heartbeat, status, and evidence-counter writes all fail on mismatch, including after a clear. One
pool `RunId`/epoch spans all per-exchange records and a status write compare-and-swaps every scoped
record. A `MetadataWriter` is a maintenance participant, not a projection updater run, and receives
no lifecycle or health row.

Every later record write increments `record_version` and invalidates an existing `clear_ack`. A
reset writes `ColdBoot`, clears the hash, resets continuous eligibility to `NotEvaluated`,
increments the version, and writes a matching acknowledgement in the same guarded operation, so a
reset cannot leave a post-reset `ClearRequired` wedge. A `Clean` or `Retryable` `Stopped` outcome
restarts without an administrative step. `OperatorActionRequired` also proceeds without a clear,
but only once its authoritative comparison changes: an identical above-ceiling target proceeds when
finality makes it eligible, and a corrected target spec or compatible mode supersedes the record.
Every `InterventionRequired` outcome keeps its gate — automatic restart is refused until the
declared clear acknowledges the current `record_version`.

### D7 — Lifecycle is explicit and health is derived

```text
Starting -> CatchingUp | Following | Paused | Stopping | Failed
CatchingUp -> Following | Recovering | Paused | Stopping | Failed
Following -> CatchingUp | Recovering | Paused | Stopping | Failed
Recovering -> CatchingUp | Paused | Failed | Stopping
Paused -> CatchingUp | Following | Recovering | Stopping | Failed
Stopping -> Stopped | Failed
```

`Failed` and `Stopped` are terminal for one `RunId`; a restart creates a new one. `CatchingUp`
means more than two blocks behind the observed head or a baseline/recovery replay in progress.
`Following` means within two blocks and performing normal operation. `Paused` means a healthy
process intentionally refusing new commits (evidence cap, stalled finality, administrative pause,
retryable observation failure) while continuing its 5-second heartbeat; status displays lifecycle
before health, so a fresh `Paused (Live)` run is not mistaken for a dead writer and is still
rejected by `RequireCurrent`. `Stopping` takes no new unit, heartbeats until the current unit
reaches its atomic boundary, then reaches `Stopped`.

Health is a reader-time judgment, never a persisted lifecycle state:

| Health | Derivation | RequireCurrent |
|---|---|---|
| `Compromised` | the projection lock file is missing while a run is active, or its identity cannot be reconciled with the registry | refuses |
| `Stale` | heartbeat older than 30 seconds, or a present projection writer fence is free | refuses |
| `Lagging` | fence held and heartbeat fresh, but the cursor is more than two blocks behind the caller's fresh `Observation` head (the registry head is diagnostic only) | refuses |
| `Live` | fence held, heartbeat fresh, and within the lag threshold | admits only with `Following` |

Heartbeat age alone never authorizes takeover. The deliberate availability choice is recorded here:
Aave strategies remain blocked throughout `CatchingUp` rather than reading an incomplete current
snapshot, because a partially caught-up market is not a coherent current world state. Milestone one
exposes `RequireCurrent` and its `NoStatus` behaviour but does not activate the Aave strategy
dependency; activation arrives with continuous `Following`. Pool strategies keep coherent
`Observe` construction snapshots plus their live chain feed and pinned anchors. Idle heartbeat
interval (5 seconds) and the lag threshold are operator-tunable defaults, not ADR invariants.

**M2.6b activation (card `GERUB2`).** The Aave strategy dependency is now activated. A strategy that
declares the Aave market DB state it consumes
([`AaveStateDependency`](../architecture/adding-a-strategy.md)) gates its work through one
`AaveStateGate`. Startup admits only `Following + Live` over every declared market scope against a
fresh `Observation`, and fails closed with a typed, actionable refusal (`AaveStartupRefusal`, whose
remedy names the operator command) for `NoStatus`, every non-following lifecycle, `Stale`,
`Lagging`, `Compromised`, and stale evidence. After startup the same judgment runs at the work-admission
seam before NEW work reads unpinned current state (`AaveWorkRefusal`), with bounded
`HealthLossReason` labels on the `aave` telemetry domain and the offline-review capture;
work already admitted finishes against the `PinnedAaveState` it took at its own admission — the pin
carries the chain anchor and the admitted snapshot facts and offers no re-read or downgrade, so a
late finish never re-fetches under a weaker policy. The position read seam carries the same activation
(`AavePositionReader::read_current`, `AaveCurrentPositionObserver` — the composition the strategy
session's boot binds, so settlement/backrun `read_position` is a `RequireCurrent` read against a
fresh observation), and a strategy that declares no dependency — every pool-only strategy today —
keeps `Observe` construction snapshots, the live chain feed, and pinned anchors with no updater
requirement at all. The declaration is the facet's `aave_markets` config key
(`strategy.*_backrun.aave_markets`); the backrun driver's boot composes and admits the gate before
any driver starts (`BackrunDriver::start`'s typed `AaveAdmission` refusal), `run_frame` admits each
new frame and anchors the work unit on its own pin's chain head, and exploratory position show and
offline analysis keep their `Observe` doors. Updater advancement is expected: the retired held-read
era's "advancement is an operator discipline violation" canary is gone with its surface (D4), and
no startup warning frames expected updater advancement as an operator fault. The concurrent
active-bot soak over this seam is M2.6c's, not this activation's.

### D8 — `ContinuousResetRequired`, `ResetRequired`, and `AlreadyAdvanced` are three different things

The names are close and the remedies are not interchangeable:

| Term | Kind | Persisted where | Disposition | Remedy | It never means |
|---|---|---|---|---|---|
| `ContinuousResetRequired` | continuous **eligibility** value | projection-persistent beside the Aave cursor with the finalized observation that produced it | `Retryable` | wait for finality to pass the cursor, then resume or backfill normally; an explicit reset is the alternative, not the requirement | that stored state is untrusted; that the eligibility row should be cleared by an ordinary restart |
| `ResetRequired` | updater **stop reason** | run record last error, after `Stopping -> Stopped` | `InterventionRequired` | the declared administrative clear (`aave reset`, which is also the administrative clear for this outcome) before any new `RunId` | a failed invariant; an automatic reset; a `Paused(ResetRequired)` state |
| `AlreadyAdvanced` | **outcome** of a target comparison | the run's terminal record | `Clean` | nothing: the target is at or below the numeric cursor | a refusal; a resettable state; a reason to rewind |

`ContinuousResetRequired` is produced when a `Forward` cursor is above the finalized watermark
observed at startup. It is evaluated per startup attempt, records the watermark that produced it,
and is not a claim that the numeric cursor is wrong. `ResetRequired` is produced for untrusted or
unusable state: `Unknown` origin, a noncanonical stored parent, malformed or incomplete continuous
evidence, or a reorg at or below the finalized watermark. `AlreadyAdvanced` is produced after the
origin and anchor checks pass and the target comparison fails only because the cursor already
covers it.

For pools, `AlreadyAdvanced` is a per-exchange exclusion inside a multi-exchange run: each excluded
exchange is reported, and a run whose every exchange is excluded is an overall no-op. `ResetRequired`
has no pool owner in this epic: pools retain range-end cursor semantics and re-plan on conflict.

### D9 — Runtime exclusion is one fence hierarchy with ordered acquisition

`ProjectionId` identifies an Aave market or a pool exchange on one canonical DB identity. Every
lock path derives from that identity and uses the existing sibling-file `flock` idiom, extended
with shared holds and a non-mutating take/release probe.

| Participant | Global maintenance | Projection scope | Backup exclusion |
|---|---|---|---|
| read session | shared | — | — |
| projection writer | shared | exclusive | — |
| metadata writer | shared | — | — |
| backup | shared | — | exclusive |
| preview diagnostic write | shared | exclusive, short | — |
| market activation/deactivation/reset, heal/compact/cutover/upgrade/clear | exclusive | — | — |

A multi-exchange pool run acquires all selected projection fences in deterministic sorted order
after its shared global hold; failure releases the complete set. Metadata writes hold shared global
participation but no projection fence and never move a projection cursor. Acquisition is ordered
global then sorted projection scopes. Maintenance refuses while any participant is active;
participants refuse while maintenance is active. The `RequireCurrent` probe is
`LOCK_SH|LOCK_NB` take-and-release without truncating or writing the lock file. Writer and preview
exclusive acquisition retry `WouldBlock` for a bounded 250 ms before refusing `MarketHeld` (75),
which covers probe/acquire interleaving. No forced takeover exists in the prototype.

### D10 — Lock identity: holders never unlink, and recreation is detected

Lock files are created if absent, and holders never unlink or replace them. A missing lock file
with any active registered run is `FenceCompromised` for every acquirer and produces
`Compromised` health for readers — never an automatic stale-run supersession, and never proof that
the old process is gone. Supersession requires a present lock whose exclusive hold is provably
free, or an explicit administrative compromised-run clear after the operator has stopped the old
process.

`clear-updater` therefore has three cases, each requiring exclusive maintenance and a revalidation
of the exact record and fence:

1. recreate a missing lock;
2. re-record a foreign inode identity;
3. acknowledge an intact-fence `InterventionRequired` record — `RunOwned` or `Diagnostic` —
   without touching the file.

Every case writes `clear_ack` with timestamp, reason, record identity, origin, and the current
`record_version`, and fabricates no writer `RunId` or epoch. The acknowledgement is valid only for
that version: every later record write of either origin increments `record_version` and invalidates
it. A subsequent acquisition therefore stops returning `ClearRequired` only until the next record
write. A `StaleWriter` never writes such a record itself: the successor is authoritative and logs the
predecessor, so a guarded clear is needed only when the successor is also `InterventionRequired`.

`aave reset` is the other acknowledgement writer, and it owns only the clear its own outcome
declares: under the same exclusive maintenance hold it writes the `AaveReset` acknowledgement inside
the transaction that purges and re-seeds the market, pinned to the version that clear produces, so the
cold-boot state and the clearance it authorizes cannot separate. A record declaring `clear-updater`
is left to that command, a market with no record gets no fabricated acknowledgement, and a record that
moved under the hold rolls the whole reset back.

Held-file deletion and unexpected recreation are both detectable: a chunk commit compare-and-swaps
the fence device and inode reconciled against `stat(path)`, and a replacement while held returns
`Failed`/`FenceCompromised`.

### D11 — The console surface is one command model with one exit-code mapping

- `degenbot database status` — all registered updater runs, cursors, health, evidence, terminal
  dispositions, refused raw target specs and pending actions, offending `ProjectionId`s, declared
  administrative clears, predecessor `RunId`, `superseded_record_origin`, `record_version`, and
  `clear_ack`. Read-only, and independent of the optional operator socket.
- `degenbot database upgrade` — explicit schema migration under exclusive global maintenance.
  Ordinary opens against an unmigrated schema refuse with `MigrationRequired`; an old binary
  against a newer schema keeps `SchemaAhead` behaviour. The Python `db_upgrade_database` and
  `degenbot.db` mirror adopt the same fenced operation, and the retired-command error path is
  deleted in the same change.
- `degenbot database clear-updater --projection <id>` — explicit intervention after the operator
  stops the old process, with the three cases in D10. It is never an automatic takeover.
- `degenbot aave sync` — milestone-two foreground continuous process. An external supervisor owns
  restart; no self-daemonization or PID-file supervisor is added.

Supervisors consume `database status` and these exit codes: `0` Clean, `75` Retryable
(`EX_TEMPFAIL`, including `RecordChanged`), `64` `OperatorActionRequired` (`EX_USAGE`), and
`69` `InterventionRequired` (`EX_UNAVAILABLE`). `MarketHeld` and `StaleWriter` map to 75;
`ClearRequired` to 69; `OperatorActionPending` to 64; `MigrationRequired` and acquisition
`FenceCompromised` to 69. `BootRefused` remains 78, the lone `EX_CONFIG` arm, for configuration
repair. Generic `Failure` remains 1 and requires diagnosis rather than automatic retry, and the
pre-existing invocation errors (`InvalidBlockTag`, `InvalidArgument`, `OperatorRefused`) stay at
1: `OperatorActionRequired` is an updater disposition, not a general argv verdict. The rule is
console-wide through the one `CliError -> ExitCode` mapping site.

**One supervision contract, both hosts (Q14, 2026-12-04).** The typed disposition table (ADR-111 D8) is
the supervision contract itself, and it is host-neutral: the console maps each disposition to the exit
code above, while an embedded host maps the same typed value to restart-or-stand-down. No host restates the policy — a bot
arm does not derive a retry choice from lifecycle or health, does not turn a `Retryable` outcome into a
hard stop, and never auto-restarts an `InterventionRequired` one. Adding a host adds an adapter over the
one contract; the pool family's policies join the command model as commands (ADR-111 D1), never as a
second supervision policy.

### D12 — Clause-level supersession and coordination

This record does not retire any ADR. It replaces named clauses, and the owning ADR's status line
and index row move at the implementing card.

| Related ADR | Preserved | Replaced or coordinated, and when |
|---|---|---|
| [ADR-052](ADR-052-db-auto-upgrade-alembic-retirement.md) **D2** | The `SchemaAhead` refusal verbatim — a stamp above the running binary's constant refuses with "the binary is older than the database (schema N > binary M)" — and fresh-file creation at the current schema | "DB stamp < `RUST_SCHEMA_VERSION` → apply the pending embedded `ALTER` steps strictly in order at open". Application moves out of open into the explicit guarded upgrade; an ordinary open against an older stamp refuses with `MigrationRequired` instead of mutating. Effective at **M1.1**. |
| ADR-052 **D4** | `database heal` and `database cutover` remain the explicit repair entry points, now under `MaintenanceGuard` | "`database upgrade` becomes a dead subcommand": reversed. The verb is the explicit upgrade path, and the pointed error text plus the Python retired-command error path are deleted. Effective at **M1.1**. |
| ADR-052 **D1**, **D3**, **D5**, **D7** | Unaffected: explicit heal-at-open, the migration mechanism choice, the released-schema fixture matrix, and the completed SQLAlchemy retirement note stand | — |
| [ADR-070](ADR-070-updaters-are-the-sole-db-writers.md) **D5** | Pool `ExchangeTable.last_update_block` advances only over a complete `PoolCreated` range | The Aave numeric mirror is not a D5 `ExchangeTable` claim: it is paired with `cursor_origin` and a terminal resume anchor (ADR-111 D3), and continuous progress uses the exact branch cursor. |
| ADR-070 **D6** | Updaters remain the only writers of projection state through the migration | "Updaters are the sole writers" as a universal claim: a `MetadataWriter` is a legitimate non-updater writer class for token metadata. Effective at **M1.6**; the raw production API is deleted at **M1.8**, typed one protocol surface at a time (pool chunk apply at **M1.8b**, Aave chunk apply at **M1.8c**, Aave chunk preparation at **M1.8d**, Aave market lifecycle at **M1.8e**, cold-boot contract bootstrap at **M1.8f**, Aave updater write handle at **M1.8g**, pool updater write handle at **M1.8h**, Aave standalone verification and cleanup at **M1.8i**, pool standalone verification and cursor snapshots at **M1.8j**, strategy connector-roster reads at **M1.8k**, Aave operational and maintenance reads at **M1.8l**, Aave production reads and the position observer at **M1.8m2**, strategy token joins, Python graph builds, example reads and the crawl's discovery source at **M1.8m3**, CLI registration and exchange compositions at **M1.8m4**). |
| ADR-070 **D7** | The engine still never opens the database for writing | "The shell opens the write-capable handle for `attach_construction_io`": construction receives a metadata-only capability instead, so no write-capable handle exists to open. Effective at **M1.6**. |
| ADR-070 **D8** | The holder-never-unlinks invariant — every opener flocks the same inode, and a held `flock` is never unlinked — extended to every fence file; kernel-released locks leave no stale lock | The heal-specific lock file identity `<db>.heal.lock`: heal joins the global `.maintenance.lock` fence. D8's blocking-wait-then-no-op healer semantics are replaced by participant exclusion with a typed refusal naming the blocking registered participants; the second healer is refused, not queued. Fence recreation and missing files become `FenceCompromised` rather than assumed impossible. Effective at **M1.7**: the maintenance and backup guards landed at M1.7b, which also moved ADR-070's status line and index row; the PyO3 row reads landed at M1.7f; the typed fixture capabilities landed at M1.7i-M1.7j; and the the former EVM oracle generator and facade `updater_replay_bench` conversions landed at M1.7k. |
| ADR-070 **D1**, **D2**, **D3**, **D4** | Unaffected as build-level and read-side fences: the `writer` feature gate, the owner set, `query_only=on` reads (strengthened: reader handles are physically query-only), and path-only schema init | — |
| [ADR-106](ADR-106-pinned-snapshot-atomic-backup.md) **D1-D4** | The pinned-backup identity in full: one page-image copy at one committed snapshot, sibling `.db.bak` artifact, temp build plus verified atomic rename, unconditional destination `integrity_check`, zero knobs, disk preflight, and the `<db>.backup.lock` exclusion whose identity this ADR does not replace | Coordinated only: backup also holds shared global maintenance participation through `BackupGuard`, so exclusive maintenance cannot start under a running copy, and a backup refuses (rather than races) an active maintenance operation. The artifact and its verification contract are unchanged. |
| [ADR-051](ADR-051-rust-owned-console.md) **D1** | One clap-free command crate, one execution entry, and the single `CliError -> ExitCode` mapping site | The mapping's value set is extended with `TempFail=75`, `Usage=64`, and `Unavailable=69` as described in D11; `BootRefused=78` and `Failure=1` keep their roles. ADR-051 D1 and its index row move with the console change at **M1.1**. |

### D13 — Migration is explicit and one-way

The migration is a named, operator-driven operation, designed in
[`docs/architecture/updater-durability-migration.md`](../architecture/updater-durability-migration.md):
backup first, exclusive upgrade, stored-evidence-only classification, preserved live relational
state, the fifteen retired projection-persistence tables dropped, forward cursor repair, no
downgrade, and compaction as a separate explicit step. The schema version assignment belongs to the
implementation, and the continuous evidence schema is a later forward step rather than speculative
milestone-one DDL.

The identity-evidence step (schema v13, card `LPRXIO`) follows the same contract: it adds the
durable identity sequence and the identity-creation journal from the head's own DDL, seeds every
sequence at its table's stored maximum so no stored id is ever handed out again, and records the
typed outcome for evidence it cannot vouch for — every market holding retained frames or deltas
from before the identity cut-over is marked `continuous_reset_required`. The evidence rows
themselves are kept for the reset; their own encoding version refuses them at replay (ADR-111
D12).

No dual read/write API and no compatibility layer survives the cutover: raw production
`lock()`, the `_on_conn` doors, and the write-capable handles are deleted at **M1.8**, and
production commands, examples, benches, and fixture tools use typed capabilities. The
read-side snapshot handle is already gone: `SnapshotDb` and the raw `TickMapDb`
implementations were deleted at **M1.8a**, leaving that trait as the consumer seam
`HeldTickMaps` and pool-assembly test fakes implement. Explicit test-only
fixtures may use gated test support; a fixture executable gets no production raw-write escape hatch.

### D14 — Not claimed here

- No query DSL, method-per-column repository translation, or ports-and-adapters layer.
- No public generic policy-marker constructor, and no `read_at::<P>()` escape hatch.
- No self-daemonizing CLI, required operator socket, or internal process supervisor.
- No automatic writer takeover and no PID-file or heartbeat-based arbitration.
- No indefinite heartbeat history and no second definition of a run's state in logs.
- No Python-side projection, policy, registry, or recovery implementation.

## Consequences

Readers state a policy and receive a typed answer. A strategy that declares a current-state
dependency fails closed without a healthy updater instead of reading an incoherent cut; a settled
export cannot be assembled from unfinalized rows without a witness that a private constructor
guards. Writers cannot reach authority their phase does not own, and the compiler enforces the
phase boundaries that prose used to.

Cross-process coordination becomes observable and conservative. One registry row per projection
names the run, its fence, its cursor mirror, its evidence usage, and its terminal disposition, so a
supervisor reads a decision instead of inferring one. Exclusion is a typed refusal naming the
blocking participant, not a hang and not a race. The cost is operational: a compromised or failed
scope requires an explicit clear, and a backup or maintenance operation can now refuse because a
participant is active.

The migration is deliberately one-way and requires a coordinated stop of old participants, because
old binaries do not know the new fence. Rollback is restoring the backup, not a schema
down-migration, and post-migration writes are lost by that restoration. Ordinary opens refuse an
unmigrated database instead of mutating it, which trades a first-run convenience for one explicit,
supervised step.

## Alternatives considered

- **Keep the public connection and document the rules.** Rejected: coherence, policy, and exclusion
  become review conventions again, which is the defect this record exists to remove.
- **A new crate for the typed interface.** Rejected: the tokens must wrap private connection and
  transaction state; a crate boundary either exposes that state or forces a re-exported internal
  API, which is the same leak with more code.
- **Caller-constructed policy markers with validation at use.** Rejected: a marker that can be
  forged is a runtime check standing in for a type, and the failure mode is a silent stale read.
- **A ports-and-adapters or query-DSL layer over SQLite.** Rejected: SQLite is already
  local-substitutable in tests, so the layer buys testability the interface already has while
  costing every consumer a translation.
- **Keep applying migrations at open.** Rejected: an implicit file-level mutation cannot hold a
  maintenance exclusion, and it makes schema state a function of whichever process opened first.
- **Automatic takeover by heartbeat age or PID file.** Rejected: both cannot distinguish a live
  holder from a crashed one without relying on the fence, and both can hand one projection to two
  writers.
- **A second, backup-specific global lock instead of shared participation.** Rejected: it would
  coordinate backup with maintenance only, leaving readers and writers outside the exclusion the
  copy actually needs.

## Amendment — liquidity-updater full-drain semantics

The status line above is untouched. A fully-drained pool (every position burned to
gross=0, every tick pruned from `tick_data`) produces empty live-key sets in
`persist_v3`/`persist_v4`, and `delete_stale_rows` must issue the unconditional
`DELETE` for the pool (matching the Python `db_ticks - helper_ticks`
complement-delete-all semantics). An early `Ok(())` on the empty path leaves ghost
rows that corrupt the next apply's reconstituted base.
