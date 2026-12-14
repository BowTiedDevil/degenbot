//! Pure-Rust pool-updater chunk-loop RPC + decode bridge .
//!
//! This crate is the typed async glue between three existing core crates:
//! - [`degenbot_rpc`] (`AlloyProvider` + `LogFilter` + `fetch_logs_chunked`)
//!   for the RPC fetching the chunk loop drives,
//! - [`degenbot_decoders`] (the `PoolCreated`/`Mint`/`Burn`/`ModifyLiquidity`
//!   decode leaves) for hand-slicing the returned `alloy::Log`s,
//! - [`degenbot_db`] (`V2/V3/V4PoolRowInput` + `LiquidityDelta`) for
//!   the row-input types the chunk-loop writers consume.
//!
//! The fetcher wrappers here are the foundation for The chunk loop (the
//! `run_pool_update` core function): they expose the chunk loop's exact needs
//! as a typed async API (`fetch_pool_created_logs` + per-family
//! `fetch_*_liquidity_logs`) returning decoder-native structs (for pool
//! creation) and the workspace's one [`LiquidityDelta`] (for liquidity), so the
//! chunk loop never touches raw `alloy::Log`s itself.
//!
//! The `run_pool_update_with_registry`, `run_pool_sync_with_registry`, and
//! `run_pool_bootstrap_with_registry` entry points accept verified schema-v1
//! V3 factory registries and schema-v2 V4 PoolManager registries.
//!
//! The `PoolCreated` decoders themselves live in `degenbot-decoders`
//! (`pool_created_decoder`) — pure alloy-only leaves (this crate wraps them;
//! it does not re-implement decode logic). The decoder-struct →
//! `V*PoolRowInput` mapping (which carries the `fee_denominator`/`kind`
//! DB-specific concerns the leaf correctly avoids) is deferred to Task
//! the chunk loop's `run_pool_update` (the chunk loop is the natural owner — it
//! knows the `exchange_id`/`chain_id`/`fee_denominator` context per batch).
//!
//! No `pyo3` (enforced by `just check-no-pyo3-in-cores`). The `PyO3` seam will
//! live in `degenbot-python` (a later task).

pub mod backfill;
pub mod boot_gap;
pub mod bootstrap;
pub mod coordinator;
pub mod coordinator_run;
pub mod family_sync;
pub mod fetch;
pub mod migration;
pub mod migration_runner;
pub mod registry;
pub mod run;
pub mod spec;
pub mod v4_batch;
pub mod v4_events;
pub mod v4_read;
pub mod v4_replay;
pub mod v4_replay_verify;
pub mod verify;

pub use backfill::{
    run_pool_sync, run_pool_sync_with_registry, PoolSyncError, PoolSyncReport, PoolSyncSpec,
    POOL_SYNC_FAMILY,
};
pub use boot_gap::{
    BootClocks, BootGapDisposition, BootGapInflation, BootGapPolicy, BootGapReading,
    BootGapRefusal, FamilyClock, OverrideSource, BOOT_GAP_OVERRIDE_ENV, BOOT_GAP_OVERRIDE_FLAG,
    DEFAULT_MAX_BOOT_GAP,
};
pub use bootstrap::{
    run_pool_bootstrap, run_pool_bootstrap_with_registry, set_v4_snapshot_read_concurrency,
    v4_snapshot_read_concurrency, BootstrapBatch, BootstrapEnumeration, BootstrapError,
    BootstrapExchangeReport, BootstrapSink, BootstrapStop, EnumerationBoundary,
    NoBootstrapProgress, PoolBootstrapReport, PoolBootstrapSpec, BOOTSTRAP_BATCH_SIZE,
    POOL_BOOTSTRAP_FAMILY,
};
pub use coordinator::{
    AbortReason, AdapterError, CoordinatorError, CoordinatorTrace, CoverageAdvance,
    DbPoolSyncStore, FamilyWrite, PoolSyncAdapter, PoolSyncCoordinator, PoolSyncEvent,
    PoolSyncStore, ResnapshotReason, ScanReceipt, SnapshotRead, StepOutcome, StoredCursor,
    SyncReportView, RECEIPT_RETENTION_WINDOW_BLOCKS,
};
pub use coordinator_run::{
    assemble_v2_run, drive_assembled, run_exchange_sync, BatchTiming, CoordinatorRunError,
    CoordinatorRunReport, RunContext, RunStop,
};
pub use family_sync::{
    V2AdapterSpec, V2Creation, V2EventPayload, V2Observed, V2ObservedKind, V2PoolAdapter,
    V2Reserves, V2SnapshotWrite, V3AdapterSpec, V3Creation, V3EventPayload, V3LiquidityMovement,
    V3Observed, V3PoolAdapter, V3SnapshotWrite,
};
pub use fetch::{
    decode_pool_created_log, decode_v3_liquidity_log, decode_v3_liquidity_log_with_pool,
    decode_v4_liquidity_log, decode_v4_liquidity_log_with_identity,
    decode_v4_liquidity_log_with_pool, fetch_pool_created_logs, fetch_pool_created_logs_for_spec,
    fetch_v3_liquidity_logs, fetch_v3_liquidity_logs_grouped, fetch_v4_liquidity_logs,
    fetch_v4_liquidity_logs_grouped, fetch_v4_state_change_logs, group_v4_liquidity_logs,
    AlloyLiquidityLogSource, DecodedPoolCreated, LiquidityLogSource, PoolFamily,
};
pub use registry::{
    DiscoveredIdentitySet, DiscoveredPool, DiscoveredPoolIdentity, DiscoveredPoolSet,
    DiscoveredPoolSets, RegistryError,
};
pub use run::{
    apply_chunk_relations, map_pool_creation, run_pool_update, run_pool_update_with_registry,
    ChunkInputs, ChunkProgress, ChunkWriteReport, MapError, NoProgress, PlannedLiquidityMap,
    PoolCreationToWrite, PreVerifiedLiquidity, ProgressSink, ResetDoor, RunError, RunTerminal,
    UpdateReport, V4PoolIdentity,
};
pub use spec::{load_active_exchange_specs, ExchangeSpec, RpcFeeCall};
pub use v4_batch::{apply_v4_delta, persist_v4_snapshot, V4SnapshotWrite};
pub use v4_events::{
    V4Creation, V4EventPayload, V4LiquidityMovement, V4Observed, V4ObservedKind, V4PoolEvents,
};
pub use v4_read::{
    PinnedLane, ReadPlanRefusal, V4ChainAdapter, V4EventHalf, V4PinnedSnapshot, V4ReadIdentity,
    V4ReadIdentityRefusal, V4SnapshotReadPlan, DEFAULT_PIN_AGE_BUDGET_BLOCKS,
};
pub use verify::{
    inherited_map_present, inherited_pass_due, verify_inherited_map, verify_liquidity_map_on_chain,
    LiquidityDivergence, PoolMapDivergence,
};
