# Capability catalog

One page answering, for each capability: where it lives, what its door items
are, which consumer's task proves it (C5), and what a user of that capability
must **not** have to pull. Decided by
[ADR-084](adr/ADR-084-capability-homes.md) (D1): one capability, one home, one
door. The homes below are pinned by
`architecture_gates.rs::capability_catalog_covers_every_public_crate` — every
publishable crate appears at least once, every path resolves to real code, and
every umbrella alias lands on a catalogged crate.

Consumers: **(i)** `cargo add degenbot` · **(ii)** `cargo add degenbot-pools` ·
**(iii)** Python driver (`pip install degenbot`) · **(iv)** `ExecutionAdapter`
implementor · **(v)** console operator (`degenbot`).

| Capability | Rust home | Python name | Door items | C5 consumer · probe | Must not pull |
| --- | --- | --- | --- | --- | --- |
| **Configuration** | `degenbot_config` | `degenbot.config` | crate root (`Config`) | (i) typed config load in `examples/settlement_bot`; consumer probe (v) `degenbot config show --resolved` | no tokio, no alloy, no pyo3 |
| **Engine session & workers** | `degenbot_workers` | Rust-only | crate root (`WorkerRole`, `FleetBudget`, telemetry) | (i) pure-Rust consumer in `examples/settlement_bot` | no pyo3; no C-build dep |
| **Core runtime & telemetry** | `degenbot_core` | Rust-only | `runtime`, `telemetry`, `block_notification`, `retry` | (i) pure-Rust consumer in `examples/settlement_bot` | no pyo3; no C-build dep |
| **Pool builder & registration lifecycle** | `degenbot_bot::bot_core` | Rust-only | `build_v2`, `build_v3`, `build_v4`, `ConstructionVerdict`, `PoolBuilderError`, `degenbot_pools::sim::registration_refusal::SpecRefusal` | (i) `run_registration_lifecycle` used by the pure-Rust driver | no pyo3 in `pools`; the builder owns no family match arms (ADR-078) |
| **Pool identity resolution** | `degenbot_bot::bot_core::pool_builder::pool_identity` | `degenbot._ffi.PoolIdentity` (`BotIo.resolve_pool_identity`) | `resolve_pool_identity`, `ResolvedPoolIdentity`, `PoolIdentityError`, `PoolIdentityFamily`, `identity_for_kind`, `registered_identity`, `probe_pool_type`, `probe_balancer_type`, `fetch_balancer_factory`, `BalancerFamily` | (iii) the Python companion resolves what to build (`Bot.resolve_pool_type` / `build_pool`) and the construction route consumes the resolved factory; the ladder's arms are pinned by `degenbot-bot`'s `pool_identity` tests and the fork-tier identity cases | no Python class names cross the seam; no second `factory()` read beside the ladder's one (ADR-085); no pyo3 |
| **Registration verify lifecycle** | `degenbot_bot::bot_core` | Rust-only | `VerifyLifecycle`, `build_verify_provider`, `run_verify_lifecycle`, `run_registration_lifecycle`, `RefusalKind` | (i) registration admission runs the lifecycle per pool (`arb_engine/crawl/admission.rs`) | no pump pose, no `EngineDriver`; no per-family verify verb matrix (ADR-022); the at-most-once claim table and the verified-pool projection are the lifecycle's internals — `VerifyLifecycle::live_claim_count` is the claim witness and `RegistrationLedgerHandle::pool_verified` / `verified_pool_count` read the completed fact |
| **Registration admission** | `degenbot_bot::bot_core` + `degenbot_bot::arb_engine::crawl` | Rust-only | `RegistrationAdmission`, `RegistrationLedgerHandle`, `Settlement`, `PoolStanding`, `PoolStandingConflict`, `PathStanding`, `PathDenial`, `PathStandingConflict`, `PathAdmission`, `CrawlPathPolicy`, `BuildFlights` | (i) the crawl adapter submits candidates to the one implementation (`arb_engine/crawl/unit.rs`) and `examples/settlement_bot` calls it directly (`live.rs`); both answer the same receipt and the same report for the same candidate sequence | no EngineDriver back-reference from the crawl (ADR-093 D4); no hand-wired admission twin; the standings store is private to the ledger and only fact-named operations write it (ADR-113) |
| **Pool state & swap simulation** | `degenbot_pools::families` | Rust-only | `sim::registry::PoolEntry`, `simulate_swap`, family read modules (ADR-073) | (ii) pools-path solve probe: `just check-consumer-probes` (`solve_path_probe` example) | no tokio, no registry/db, no pyo3; no C-build dep outside `capture-fixtures` |
| **Multi-hop solve** | `degenbot_pools::solve` | Rust-only | `solve_path_with_min_profit`, `SolveOutcome`, `GateDeps`, `WalkMemo` (the solve door, watched by the facade crate's door table) | (ii) pools-path solve probe: `just check-consumer-probes`; production caller `bot` `solve_cycle` | no pyo3, no db, no async runtime; fixture I/O gated behind `capture-fixtures` |
| **CL walk memo & telemetry** | `degenbot_pools::solve::concentrated_liquidity` | Rust-only | `WalkMemo`, `WalkTelemetry`, `PreparedConcentratedLiquidityHop` | production: `bot` lane walk + telemetry | no I/O; telemetry shapes pinned by the pipeline census (ADR-083) |
| **Path search** | `degenbot_pathfinding` | Rust-only | crate root | production: `bot` path registry | no tokio, no db, no pyo3 |
| **Dense-index primitives** | `degenbot_primitives` | Rust-only | `Interner`, `FrozenInterner` | (i) pure-Rust consumer: registry-side tables indexed by interned ids | no alloy, no tokio, no pyo3 |
| **Arbitrage orchestration** | `degenbot_arbitrage` | Rust-only | crate root | production: engine stage consumers | no pyo3 |
| **The engine** | `degenbot_bot` | `degenbot.bot` (driver shell) | crate root; `arb_engine` is the driver door (its trees are `pub(crate)`) | (i) pure-Rust consumer: `examples/settlement_bot` | engine owns orchestration, not family math (ADR-073); no solver math duplication |
| **Session lifecycle (Driver seam)** | `degenbot_bot::arb_engine` | `degenbot.bot` (`ArbitrageEngine` shell) | `EngineDriver`, `DriverError`, `PhaseError`, `PumpPhase`, `PumpEvent`, `PumpDecline`, `ConnectRefusal`, `Connected`, `ClaimRefusal`, `ConsumerClaim`, `EventHandoff`, `SessionEvent`, `SessionStream`, `TeardownReport`, `CrawlRefusal`, `SessionEnd`, `SessionEndSlot`, `SessionEndWrite`, `SessionEndCause`, `ALL_SESSION_END_CAUSES`, `SessionEndObservation`, `SessionEndRanking`, `SessionEndVerdict`, `RaiseSlot`, `ConsumerOutcome`, `RegistrationOutcome`, `rank` | (i) `examples/settlement_bot` drives the whole session with no Python (`main.rs`, `live.rs`); the Session-end ranking folds one closed end observation into verdict + raise slot (`rank`); the session's ONE end fact (`SessionEnd`, written once through `SessionEndSlot` and reported by `session_end()` / `wait_session_end()`) is the whole answer to why it ended | no pyo3; no engine operation on the seam — `EngineStages` carries those (ADR-093 D1); one ordered event stream + one non-cloneable consumer claim (ADR-093 D5); the end fact is write-once with a typed duplicate policy (`SessionEndWrite`), and the ranking fold owns no tasks, no cancellation, and no rendering |
| **Shared substrate (state owner)** | `degenbot_substrate` | Rust-only | `BotState`, `PoolLookup`, `planning`, `AccountCache` (session account-value live state, per-block depth-8 FIFO streams) | (i) `examples/settlement_bot` drives through it | the state owner carries no strategy policy (ADR-003); the caches hold read values only and perform no I/O |
| **Strategy plane boot & hosting** | `degenbot_bot::bot_core` + `degenbot_bot::strategy_host` | Rust-only | `EngineSession`, `SessionConstruction`, `FacetBoot`, `HostedBoot`, `HostedArmBoot`, `HeadTriggerComposer`, `StrategyHost`, `HostedSources` | (i) `cargo add degenbot` boots and starts the hosted plane: `tests/strategy_plane_hosting.rs::the_umbrella_boots_the_hosted_strategy_plane` | the boot takes the head trigger, reconciler, and arm feeds as values — no `submission`/`strategy` dependency under it; no pyo3 |
| **Strategy layer & adapter seam inputs** | `degenbot_strategy` | Rust-only | `CmdExecutorAdapter`, `ExecutionContext` | (iv) `ExecutionAdapter` implementor in `examples/degenbot-execution-sample` | no pyo3 |
| **Execution adapter seam** | `degenbot_execution` | `degenbot._ffi.execution` | crate root (`ExecutionAdapter` contract side + the neutral `path` descriptors `PathInfo` / `HopInfo` / the family hop payloads) | (iv) `examples/degenbot-execution-sample` implements the seam | foundation layer; no C-build dep, no pyo3, no tokio of its own; **no `degenbot-executor` edge** (ADR-098 D1) |
| **Batch execution** | `degenbot_batch_executor` | Rust-only | `BatchExecutor`, `ExecutorConfig`, `SessionConsumer`, `ConsumerPolicy`, `SessionReport`, `ConsumerReport` | production: the submission path and the session consume loop; both first-class consumers drive `SessionConsumer` (ADR-093 D6) | no pyo3; no consume loop outside the core |
| **Submission** | `degenbot_submission` | `degenbot._ffi.submission` | crate root | production: engine submit stage | no pyo3 |
| **Transaction simulation** | `degenbot_simulation` | `degenbot._ffi.simulation` | crate root | production: sim gate | no pyo3 |
| **Log decoding** | `degenbot_decoders` | Rust-only | crate root | production: ingestion + updaters | no db, no async runtime |
| **Log ingestion plane** | `degenbot_ingestion` | Rust-only | crate root | production: `substrate`/`bot` consumers | foundation-resident: nothing above the engine depends down |
| **RPC transport** | `degenbot_rpc` | Rust-only | crate root | production: every chain-facing consumer | no pyo3; no C-build dep outside `capture-fixtures` |
| **ERC-20 metadata & account reads** | `degenbot_rpc::erc20` | Rust-only | `MetadataShape`, `FieldMask`, `TokenMetadata`, `read`, `read_batch`, `decode_string_return`, `balance_of`, `balance_of_batch`, `allowance`, `total_supply`, `AccountReadError` | (i) standalone token-metadata resolution (`build_erc20_metadata`), parity-pinned against the Python consumer in `rust/crates/facade/degenbot/tests/parity_erc20.rs` + `tests/standalone_parity/test_erc20_dual_driver.py`; account reads serve the Curve data provider, Aave's stkAAVE refresh, and the `Bot.fetch_token_*` session read-through | no pyo3; no consumer policy (UNKNOWN sentinels, DB write-back, nullable columns, zero-intolerance, provider absence) inside the read |
| **Native token identity & chain facts** | `degenbot_core::chain_facts` + `degenbot_substrate::session_registry` | `degenbot._ffi.NativeToken` (`degenbot.NativeToken`) | `NativeTokenFacts`, `native_facts`, `UnknownChainFacts`, `TokenIdentity` | (i) a pure-Rust consumer names the native asset without a protocol address; session identity treats it as one chain-scoped token | no operator config and no species manifest (ADR-065/ADR-097 D2); no sentinel address in any generic input; no pyo3 in the cores |
| **Persistence** | `degenbot_db` | `degenbot._ffi.db` | crate root (`read_updater_status`, `read_exchange_status`, `ops::restore_database`, `ops::recover_interrupted_restore`) | production: updaters; Aave update in pure Rust; (v) console `database status [--json]`, `pool status --chain`, and `database restore`/`--recover` | no pyo3; v24 schema is configuration-only `exchanges` with `exchange_discovery_state`, `exchange_sync_status`, and `pending`/`incomplete`/`missing_cursor` per-pool vocabulary |
| **Run artifacts** | `degenbot_runs` | Rust-only | crate root | production: session logging | std-only |
| **Aave updater** | `degenbot_aave` | `degenbot.aave` | `run_aave_sync` over a `degenbot_db::AaveUpdaterDb` handle + a `ContinuousSyncSpec`; `ContinuousSyncRunner` over the same spec (the reusable full-lifecycle continuous run: startup classification, catch-up handoff, branch proof and recovery, bounded observation rounds, reap watermark, one terminal epilogue), with `ObservationSource` and `PollPolicy` as its observation/fault seam and wall-clock policy | (i) a `cargo add degenbot` consumer opens `degenbot::db::AaveUpdaterDb` and runs `run_aave_sync` over a `ContinuousSyncSpec`, updating with no Python; the console's `aave sync` drives one foreground continuous run through `ContinuousSyncRunner`, and the on-demand concurrent soak plus the continuous-evidence lane's canonical reference pass drive the SAME runner over their own adapters | no pyo3; the handle owns the write connection, the writer locks it internally |
| **Standalone pool updater** | `degenbot_pool_updater` | `degenbot.updater` (`run_pool_update`, `verify_liquidity_map`) | `run_chain_sync` with `ChainSyncPolicy` (one-shot and follow variants) over a `degenbot_db::PoolUpdaterDb` handle, plus `run_exchange_sync`/`run_exchange_forever` per-exchange entries | (i) a `cargo add degenbot` consumer opens `degenbot::db::PoolUpdaterDb` and runs the shared coordinator; (iii) Python calls `degenbot.updater.run_pool_update` with the same one-shot/follow policy and truthful report dict (with a Unix SIGINT-to-cancel bridge for detached follow runs); (v) the console drives `pool update` / `pool update --follow` through the same entry | foundation-resident; cold start and follow both belong to the shared coordinator; the handle owns the write connection and the writer locks it internally. The retired forward pool follower, legacy sync flags, and exchange-marker liquidity authority are gone; shared Aave continuous machinery stays. |
| **Fork management** | `degenbot_fork` | `degenbot._ffi.fork` | crate root | production: fork lanes | no pyo3 |
| **External command executor** | `degenbot_executor` | `degenbot._ffi.executor` | crate root | production: strategy `CmdExecutorAdapter` | no pyo3 |
| **Price feeds** | `degenbot_price` | `degenbot._ffi.price` | crate root | production: engine pricing | no pyo3 |
| **Event hub** | `degenbot_eventhub` | Rust-only | crate root | production: engine event fan-out | no pyo3 |
| **Worker fleet** | `degenbot_workers` | `degenbot._ffi.fleet` | crate root (`WorkerRole`, `FleetBudget`) | production: engine resource posture (ADR-042) | no pyo3 |
| **Arithmetic leaves** | `degenbot_math` | `degenbot._ffi.v2_math` (+ family math modules) | crate root | every pool/solve consumer | no I/O, no async, no pyo3 |
| **Uniswap family encoding & DEX identity** | `degenbot_uniswap::dex_identity` | `degenbot._ffi.dex_identity` | `DexIdentity`, `DexVariant`, `preset_for_variant` | production: every V2/V3 path | no pyo3 |
| **ABI encoding** | `degenbot_abi` | `degenbot._ffi.abi` | crate root | production: submission/decoders | no pyo3 |
| **Orderbook index** | `degenbot_order_index` | Rust-only | crate root | production: orderbook consumers | one minimal default-features-off dep |
| **The umbrella capability map** | `degenbot` | `degenbot` (the Python package) | the 57 `pub use degenbot_*` aliases + curated items | (i) `cargo add degenbot`; (iii) Python driver probe: `just check-consumer-probes` (`test_solve_surface_probe.py`) | aliases only; no new logic |
| **The console** | `degenbot_cli` + `degenbot_cli_core` | `degenbot` console shim (`uv run degenbot`) / native binary | `Command` tree, `config show --resolved` | (v) `degenbot config show --resolved` — asserted in `just check-consumer-probes` | the CLI is a thin caller of `degenbot_cli_core::run_args` |

## Notes

- **The database's one raw-connection surface (M1.8m):** `degenbot_db`'s
  production surface is typed doors only. No `SQLite` connection, connection
  lock, or per-call SQL body is public in any default or release shape, and
  `DegenbotDb::main_database_file` is the only identity a production handle
  states. The fixture lane (`degenbot_db::fixture::FixtureDb`) is the one
  explicit exception: it owns the lock, the `try_lock` probe, and the
  `_on_conn` wrappers the replay, parity, and cassette suites drive, and it
  compiles only under the `sql-ledger` feature (or `degenbot-db`'s own tests).
  It also owns the exchange-configuration primitives (`upsert_exchange`,
  `set_exchange_active`, `upsert_pool_manager`) since WP3 retired the legacy
  `DegenbotDb` configuration doors and the id-keyed `set_exchange_active`:
  production writes those rows only through `ExchangeConfigWriter` (`activate`
  / `deactivate_named` for the atomic compositions; `upsert_exchange` /
  `upsert_pool_manager` stay the independent pre-registration and manager
  repair doors), and a fixture — in-memory or `sql-ledger` — seeds through
  `FixtureDb`.
- **Milestones one and two are accepted:** the updater-durability and updater-aware-database
  scope of ADR-111/ADR-112 is complete — the unified `update`/`sync` engine and finality-bounded continuous Aave
  sync (`aave sync` over the reusable `ContinuousSyncRunner`, the typed startup classification and
  its `StartingWriter::catch_up` transition, and the continuous recovery-evidence schema) — every
  acceptance clause maps to named executable evidence in
  [updater-durability-acceptance](updater-durability-acceptance.md), and the gate ladder behind that
  claim is recorded there.
- **The read-only updater status (M1.8q) and schema v24:** schema v24 makes
  `exchanges` configuration only (no legacy progress columns), moves discovery
  completeness to `exchange_discovery_state` (independent `covered_from_genesis`
  claim and durable canonical-hash scan frontier, chain-qualified doors,
  claim-only valid), and exposes the derived `exchange_sync_status` view over the
  subject union (`pools` plus managed V4 via `pool_managers`, LEFT JOIN cursors)
  with `pending`/`incomplete`/`missing_cursor` and sticky-unknown floors.
  `degenbot_db::read_updater_status` is the whole-database status capability
  behind `degenbot database status [--json]`: every registered projection's
  authoritative cursor row, current run record, pool-exchange
  discovery/liquidity summary from `exchange_sync_status`, and fence-derived
  health, from ONE query-only transaction under shared maintenance participation.
  Configured never-run exchanges appear once with real discovery/liquidity data
  and no run; orphan registry rows whose exchange configuration was deleted
  remain composed with null discovery/liquidity and preserved run/disposition/
  fence health. `degenbot_db::read_exchange_status` is the probe-backed pool
  status reader behind `degenbot pool status --chain CHAIN [--name NAME]
  [--json]`, rendering discovery/liquidity/run groups (including `claim_only` as
  `from genesis: yes; scan frontier unavailable (claim retained)`, never `never
  scanned`) and the same orphan and exit behavior. Both take no chain observation
  (no RPC, never cursor-lagging; Aave database status uses
  `RunRecord::health(probe, None, now_ms)`, while observation-backed read
  sessions keep cursor-based Aave health), never take the exclusive maintenance
  hold, and serialize deterministic JSON with exit parity. Production
  restore/recovery is exposed as `ops::restore_database` /
  `ops::recover_interrupted_restore` behind `degenbot database restore
  [--recover]`; normal restore requires `--previous-binary`, validates Stage A/B
  over a manifest-free disposable copy, holds `PUBLISHED` fail-closed (requiring
  `--recover`) on validation failure, refuses normal opens with
  `RecoveryRequired` while a manifest exists, and the `run_bot.sh` launcher
  refuses any driver launch while a sibling restore manifest is present.
- "Rust-only" rows have no Python binding; the binding surface is generated
  under `degenbot._ffi` (see `rust/crates/shells/degenbot-python`).
- The C5 probes run under `just check-consumer-probes` (also part of
  `just test`): the pools-path solve example, the Python FFI solve probe, and
  the console's offline `config show --resolved` task.
- **The soak harness (ADR-051 D11):** `just concurrent-soak` is the
  one on-demand acceptance run over the real runner; `scripts/concurrent-soak.sh`
  owns the capture default (`DEGENBOT_SOAK_DATABASE` overrides it) and injects
  `--database` only when the forwarded arguments name none. The binary's argv
  lives in the soak-gated library module (`degenbot::soak::args`, clap behind
  `dep:clap`), it reads no environment, and its faults enter through the
  runner's observation and provider adapters — a scripted chain answer or a
  refused acquisition — never through a production writer's round door.
- **The pools root surface (ADR-084):** the `degenbot-pools` root is the four
  capability modules - `state` / `families` / `sim` / `solve` - with the
  umbrella-grade re-exports (`TickInfo`, the storage-slot encoders, the seam
  traits) kept at the crate root. The executed mapping is pinned by
  `rust/crates/facade/degenbot/tests/pools_root_surface_census.txt` (the
  pre-move 34-row record is preserved in ADR-084). ADR-080's
  concentrated-liquidity state module lives at
  `families/concentrated_liquidity/` with `v3_state`/`v4_state` as its
  storage adapters; the shared state verbs live once in
  `state_journal`/`state_seeding`/`state_walk` over the
  `JournalHost`/`WalkHost` seams.
- The door discipline (ADR-084 D2): `pub` items are a curated surface, the
  trees beneath are `pub(crate)` unless a named consumer needs them, and a
  type reachable through a door item's public fields is itself a door item.
  The solve tree's door is its module boundary, and the door table's solve row
  (`consumer_paths_cross_only_the_door`) judges every external solve-tree
  module reference; the tree carries no census.
- The dependency charter (ADR-084 D3) is the "must not pull" column turned
  into a gate: `just check-dependency-charter` (ratchet #7).
- Breaking path cuts ship with a "was → is" migration table (ADR-084 D7).
