//! # `degenbot-db` — `SQLite` persistence substrate for the degenbot Rust core
//!
//! A pyo3-free read handle over a degenbot `SQLite` DB, with a Rust-owned
//! schema gate. Owns connection/pool management, the schema DDL (the Rust
//! schema head), typed row structs for every table, low-level read row
//! functions, and the migration runner that classifies an existing
//! `alembic_version`-marked `SQLite` DB (read-only, no heal) and rebuilds it
//! to Rust ownership only when the caller opts into the out-of-place heal.
//!
//! # Open path
//!
//! [`DegenbotDb::open`] sets `PRAGMA journal_mode=WAL; busy_timeout` at the
//! declared write-window budget (`pragma::BUSY_TIMEOUT_MS`), then
//! synchronous=NORMAL (matching the Python open path), runs the schema gate
//! (`migrate::ensure_schema_at_open`) — a legacy DB carrying the
//! `alembic_version` marker table opens `SchemaState::LegacyAlembic`
//! read-only and unhealed (the out-of-place heal to `RustOwned` is opt-in:
//! `open_with(path, auto_heal = true, …)` or `ops::upgrade_database`), a
//! fresh standalone file gets the embedded DDL, an unrecognized file refuses,
//! a Rust-owned DB behind the binary refuses `DbError::MigrationRequired`
//! (schema application belongs to the explicit, maintenance-fenced
//! `ops::upgrade_database`), and a DB ahead of the binary refuses with
//! `DbError::SchemaAhead` — then sets `PRAGMA query_only=on;`: the
//! load-bearing guarantee that the returned Rust **reader** cannot mutate the
//! DB (ADR-070 binding #2).
//!
//! # The `VARCHAR(78)` ↔ `U256` boundary
//!
//! Every EVM big-int column is stored as a `VARCHAR(78)` decimal string
//! (mirrors Python's `IntMappedToString` `TypeDecorator`) and decoded to
//! [`alloy::primitives::U256`] at the row boundary via
//! the strict decimal read `degenbot_core::hex_utils::parse_decimal_quantity`
//! (see [`rows::decode`]). Zero schema change
//! vs. the Alembic head; the round-trip is lossless across the full 32-byte
//! EVM range.
//!
//! # The writer fence (ADR-070)
//!
//! The write substrate (the `write` module + the write-capable constructors
//! `open_for_writes` / `open_in_memory_for_writes`) is
//! compiled ONLY under the `writer` feature. A bot/engine crate opens the DB
//! read-only ([`connection::DegenbotDb::open`], `PRAGMA query_only=on`) and
//! never enables the feature, so the write fns do not exist in its build; the
//! updater shells are the sole writers. `cfg(any(test, feature = "writer"))`
//! keeps this crate's own unit tests exercising the writer.
//!
//! [`ExchangeConfigWriter`] is that substrate's configuration capability: one
//! participant-guarded write handle over the `exchanges` / `pool_managers` rows,
//! each operation in one transaction, no raw connection or transaction escaping.
//!
//! [`SupportedRegistrationWriter`] is the registration capability beside it: one
//! participant-guarded write handle that creates the supported `(chain, DEX)`
//! and Aave-market rows a write seam needs, the existence read that gates each
//! one and the rows themselves inside ONE transaction, so a half-registered
//! database is not a state this crate can produce (see [`registration`]).
//!
//! [`MetadataWriter`] is the one write capability outside that feature, and it
//! is outside the substrate by construction rather than by exemption: one
//! connection, shared maintenance participation, and a single token-metadata
//! update, with no general write door over it (see [`metadata`]).
//!
//! [`aave_lifecycle::AaveLifecycleWriter`] is the market-lifecycle capability
//! inside it: one private write connection under the EXCLUSIVE maintenance hold,
//! exposing typed target lookup, activation, deactivation, and the whole reset
//! composition (purge, cold-boot rewind, re-seed, read-back) as single
//! transactions rather than a connection or transaction a caller could write
//! through (see [`aave_lifecycle`]).
//!
//! [`pool_lifecycle::PoolLifecycleWriter`] is the pool family's lifecycle
//! capability beside it: one private write connection under the SAME exclusive
//! maintenance hold, exposing one exchange's purge plan and its whole reset
//! composition (purge, cold-boot rewind, re-seed, read-back) as single
//! transactions. Every door takes exactly one `exchanges.id` — there is no
//! all-exchanges form (see [`pool_lifecycle`], ADR-111 D15).
//!
//! [`aave_updater::AaveUpdaterDb`] is the run's write handle: the connection an
//! Aave run writes through, opened by `AaveUpdaterDb::open`
//! and — in the `sql-ledger` lane only — borrowed from the capture suite's
//! instrumented handle. It exposes typed read doors and the registry doors the
//! run needs, never a lock, connection, or transaction: [`sync::CatchUpWriter`]
//! borrows the handle for its lifetime and takes the lock inside its own
//! synchronous windows (see [`aave_updater`]).
//!
//! [`pool_updater::PoolUpdaterDb`] is the pool updater's twin of that handle:
//! the connection a pool run writes through, opened by
//! `PoolUpdaterDb::open` and — in the `sql-ledger` lane only — borrowed from the
//! capture suite's instrumented handle. Its typed read doors are the run's own
//! reads on that one connection (the read pass's planned maps and the pre-commit
//! gate's committed maps), and it exposes no lock, connection, or transaction:
//! the coordinator's chunk transaction borrows it and takes the lock inside
//! each of its synchronous windows (see [`pool_updater`]).
//!
//! [`aave_diagnostics`] is the operational read boundary over that handle: the
//! market lookup, the active-market catalog, a purge plan and the market row it
//! counts for, the completed-market digest, and one account's positions, each
//! read inside ONE transaction the door owns and rolls back, so no caller holds a
//! connection or a snapshot (see [`aave_diagnostics`]).
//!
//! [`sync::RunRegistry::acknowledge_updater`] is the guarded clear: one registry
//! operation that takes the exclusive maintenance hold, opens the write database,
//! reads the record under that hold, and acknowledges the version it read, so no
//! caller composes a hold, an open, or a lock to clear a record (see
//! [`sync::registry`]).
//!
//! [`aave_seed::AaveSeedWriter`] is the FIXTURE capability, compiled only under
//! `sql-ledger`: one participant-guarded write handle that seeds the synthetic
//! Aave market a recorded capture replays against and is the replay-seed codec's
//! transactional door (restore, dump, and the exact `Forward` claim a restored
//! market resumes from), one transaction per operation, no raw connection or
//! transaction escaping (see [`aave_seed`]).

pub mod aave;
/// The Aave operational read boundary; see [`aave_diagnostics`].
pub mod aave_diagnostics;
/// The Aave market-lifecycle capability; see [`aave_lifecycle`] and this
/// crate's writer-fence section (ADR-070).
#[cfg(any(test, feature = "writer"))]
pub mod aave_lifecycle;
/// The fixture-only synthetic Aave seed capability; see [`aave_seed`] for the
/// `sql-ledger` gate and the one-transaction seed contract.
#[cfg(feature = "sql-ledger")]
pub mod aave_seed;
/// The Aave updater's write handle; see [`aave_updater`].
pub mod aave_updater;
pub mod backup;
pub mod connection;
pub mod digest;
pub mod discovery;
/// The exchange's durable discovery-coverage record; see [`discovery_coverage`]
/// (ADR-120 P2).
pub mod discovery_coverage;
pub mod discovery_read;
pub mod error;
/// The exchange/pool-manager configuration capability; see [`exchange_config`]
/// and this crate's writer-fence section (ADR-070).
#[cfg(any(test, feature = "writer"))]
pub mod exchange_config;
/// The derived exchange status read over `exchange_sync_status`; see
/// [`exchange_status`].
pub mod exchange_status;
/// The fixture/test lane's raw database capability; see [`fixture`] for the
/// `sql-ledger` gate that keeps it out of every production shape.
#[cfg(any(test, feature = "sql-ledger"))]
pub mod fixture;
pub mod heal;
pub mod held_read;
pub mod identity;
pub mod integer_column;
pub mod liquidity_updater;
pub mod maintenance;
pub mod metadata;
pub mod migrate;
pub mod migrations;
pub mod ops;
pub mod pathfinding;
/// The pool exchange-lifecycle capability; see [`pool_lifecycle`] on the one
/// exchange a reset names and this crate's writer-fence section (ADR-070,
/// ADR-111 D15).
#[cfg(any(test, feature = "writer"))]
pub mod pool_lifecycle;
/// The pool updater's write handle; see [`pool_updater`].
pub mod pool_updater;
pub(crate) mod pragma;
pub mod read;
pub mod read_session;
/// The supported-registration capability; see [`registration`] for the
/// one-transaction composition and the writer-fence gate.
#[cfg(any(test, feature = "writer"))]
pub mod registration;
/// The failure-atomic restore and interrupted-recovery engine.
pub mod restore;
pub mod rows;
pub mod schema;
pub mod snapshot;
pub mod species;
/// The statement-ledger + canonical DB-dump golden machinery (ADR-068 D3).
/// Test/bench-only: compiled ONLY under the `sql-ledger` feature (default
/// OFF) — see [`sql_ledger`] for the structural zero-overhead argument.
#[cfg(feature = "sql-ledger")]
pub mod sql_ledger;
pub mod sync;
/// The whole-database updater status read; see [`updater_status`] (ADR-112 D11).
pub mod updater_status;
/// The durable verification passes: which pass ran, at which block, over which
/// scope, and when (ADR-111 D13/D14); see [`verification`].
pub mod verification;
/// The write substrate; see this crate's writer-fence section (ADR-070).
#[cfg(any(test, feature = "writer"))]
pub mod write;

pub use aave::{
    AaveCollateralPositionRecord, AaveDebtPositionRecord, AaveGhoAsset, AaveUserRecord,
};
pub use aave_diagnostics::{AavePositionLookup, AaveUserPositions};
#[cfg(any(test, feature = "writer"))]
pub use aave_lifecycle::{
    AaveActivationSeed, AaveLifecycleWriter, AaveMarketActivated, AaveMarketReset,
    AaveMarketResetFacts, AaveResetClear, AaveResetClearOutcome, AaveResetError,
};
pub use aave_updater::{AaveFetchSpecRows, AaveUpdaterDb, AaveVerificationTx};
pub use backup::{BackupGuard, BackupProgress, BackupReport};
pub use connection::DegenbotDb;
/// Re-export the workspace's one movement delta: the apply path's input type
/// (a fetch seam decodes straight into it) and the liquidity updater's
/// per-event currency.
pub use degenbot_math::concentrated_liquidity::liquidity_map::{ChainPosition, LiquidityDelta};
/// Re-export the concentrated-liquidity-math in-memory tick type
/// (`liquidity_gross: U128`, `liquidity_net: I256`) the liquidity updater
/// applies against — aliased so it doesn't collide with the snapshot batch-read
/// `U256` flavor above. This is the field type of `ComputedLiquidityUpdate`.
pub use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick as ApplyLiquidityAtTick;
/// The canonical pool-family taxonomy (`degenbot-pathfinding`'s graph
/// discriminant), re-exported because this crate's schema gate, species
/// manifest, and row types all project through it: a DB consumer resolves the
/// same vocabulary without a direct dependency on the zero-dependency leaf.
pub use degenbot_pathfinding::PoolKind;
pub use digest::{
    digest_encoded_rows, encode_field, parse_completed_market_manifest,
    render_completed_market_manifest, CompletedMarketDrive, CompletedMarketManifest, MarketDigest,
    MarketFacts, TableDigest, MARKET_DIGEST_SERIALIZATION, MARKET_DIGEST_TABLES,
    NATURAL_KEY_SERIALIZATION,
};
pub use discovery::{V2PoolRowInput, V3PoolRowInput, V4PoolRowInput};
pub use discovery_read::{
    ConnectorV3Row, DiscoveryPoolRow, DiscoveryV2Row, DiscoveryV3Row, DiscoveryV4Row,
};
pub use error::DbError;
#[cfg(any(test, feature = "writer"))]
pub use exchange_config::{
    ExchangeActivation, ExchangeActivationSeed, ExchangeConfigWriter, ExchangeDeactivation,
    PoolManagerRegistration,
};
pub use exchange_status::{
    read_exchange_status, DiscoveryState, DiscoveryStatus, ExchangeStatusEntry,
    ExchangeStatusSnapshot, ExchangeSyncStatus, LiquidityStatus,
};
pub use heal::{heal_database, HealReport};
pub use held_read::{HeldRead, HeldReadCloseError, HeldReadHolder, HOLDER_DRAIN_BUDGET};
pub use identity::{
    attach_identity_creations_on_conn, create_identity_row_on_conn,
    delete_identity_creations_through_on_conn, discard_identity_creations_on_conn,
    identity_creation_rows_on_conn, journal_identity_creation_on_conn, next_identity_id_on_conn,
    replay_identity_creation_on_conn, reserve_identity_id_on_conn, seed_identity_sequences_on_conn,
    CreationReplay, IdentityCell, IdentityCreation, IdentityCreationError, IdentityTable,
    IDENTITY_CREATION_ENCODING,
};
pub use liquidity_updater::{
    derive_liquidity_delta_from_computed, BlockLog, ComputedLiquidityUpdate, LiquidityWriteSet,
    PoolUpdateState,
};
pub use maintenance::{maintenance_lock_path, MaintenanceGuard, ParticipantGuard};
pub use metadata::MetadataWriter;
pub use migrate::SchemaState;
pub use migrations::{MigrationBody, MigrationOutcome, MigrationStep, RUST_MIGRATIONS};
pub use ops::{
    backup_database, compact_database, convert_alembic_to_rust_owned, create_new_database,
    inspect_schema_state, recover_interrupted_restore, restore_database, upgrade_database,
    RecoverOutcome, RestoreReport, RestoreRequest, RowProbe, UpgradeOutcome,
};
pub use pathfinding::{is_protocol_native_sentinel, PathEdge, PathGraphData};
#[cfg(any(test, feature = "writer"))]
pub use pool_lifecycle::{
    PoolExchangePurgePlan, PoolExchangeReset, PoolExchangeResetFacts, PoolLifecycleWriter,
    PoolResetClear, PoolResetClearOutcome, PoolResetError,
};
pub use pool_updater::PoolUpdaterDb;
pub use read::{
    ExchangeClocks, ExchangeFamily, FamilyAnchor, GraphEdition, PoolRowId, UnsupportedPoolAddress,
};
pub use read_session::{
    AaveAccountSnapshot, AaveMarketSnapshot, AavePositionRead, AavePositionReader, ConnectorRoster,
    CursorError, CursorHashConflict, CursorPeek, CursorSource, ExchangeStatuses, FinalityEvidence,
    FinalityFacts, FinalizedAt, FinalizedProof, Observation, ObservationError, ObservationFacts,
    ObservationProvider, Observe, PathGraph, Policy, PoolChainLiquiditySnapshot,
    PoolChainReadSession, PoolChainScope, PoolChainSnapshot, PoolConstructionInput, PoolRef,
    PoolSnapshot, ReadError, ReadSession, Refusal, RequireCurrent, RequireFinalized, ScopeError,
    ScopeStatus, StaleCause, TokenCatalog, OBSERVATION_MAX_AGE_MS,
};
#[cfg(any(test, feature = "writer"))]
pub use registration::{
    AaveMarketRegistration, ExchangeRegistration, RegisteredSupported, SupportedRegistrationReport,
    SupportedRegistrationWriter, SupportedRegistrations,
};
pub use restore::{
    has_unresolved_restore_manifest, read_restore_manifest, restore_manifest_path, RestoreManifest,
    RestorePhase, RESTORE_MANIFEST_SUFFIX,
};
pub use rows::{
    AaveV3MarketRow, LfjPoolRow, LiquidityPoolRow, LiquidityPositionRow, ManagedLiquidityPoolRow,
    ManagedPoolLiquidityPositionRow, PoolKindRow, PoolManagerRow, V2PoolRow, V3PoolRow, V4PoolRow,
};
pub use schema::ScaledTokenPosition;
pub use snapshot::{LiquidityAtTick, LiquidityMap, PoolKey};
pub use species::{ChainIdentifiers, Family, Manifest, ManifestError, SlotLayout, Species};
pub use sync::{
    AbandonedError, AbandonedReport, Acknowledge, BlockCoordinate, BlockFrame, BranchCursor,
    CanonicalDeltaEncoding, CanonicalRound, CanonicalSegment, CheckpointError, CheckpointMetadata,
    CheckpointRecord, CheckpointTable, ClearAck, ContinuousDriver, ContinuousEligibility,
    ContinuousObservation, ContinuousRecoveryApply, CursorOrigin, DeclaredClear, DeltaSequence,
    DiagnosticWrite, DriverError, EventPosition, EvidenceError, EvidenceUsage, FenceIdentity,
    FenceProbe, Health, Lifecycle, Machine, Mode, ObservationRound, PendingAction, PlanFailure,
    PoolSyncCursor, PoolSyncError, PoolSyncReport, PoolSyncState, PoolSyncTransaction,
    PreviewGuard, ProjectionFamily, ProjectionId, ProjectionScope, ProjectionWriterGuard,
    ReceiptVerdict, RecordOrigin, RecordedMode, RecoveryError, RecoveryInput, RecoveryInputError,
    RecoveryOutcome, RecoveryPlan, RecoveryPlanError, RefusedRequest, ResetRequired, RetainedFrame,
    RoundOutcome, RoundRefusal, RunId, RunOutcome, RunRecord, RunRegistry, RunStart, SegmentError,
    StartedRun, StatusUpdate, StopOutcome, StopReason, SyncError, SyncField, TerminalDisposition,
    WriterEpoch, AAVE_MARKET_CHECKPOINT_VERSION, FINALIZED_UNSUPPORTED_STRIKES,
    OBSERVATION_UNAVAILABLE_STRIKES, RECEIPT_RETENTION_BLOCKS, RETRY_DELAY_MS,
};
#[cfg(any(test, feature = "writer"))]
pub use sync::{UpdaterClear, UpdaterClearError};
pub use updater_status::{
    read_updater_status, ContinuousEvidence, ProjectionCursor, Registration, UpdaterStatus,
    UpdaterStatusSnapshot,
};
pub use verification::{
    VerificationPass, VerificationPassKind, VerificationPassOutcome, VERIFICATION_PASSES_DDL,
};
#[cfg(any(test, feature = "writer"))]
pub use write::AaveMarketPurgeCount;
#[cfg(any(test, feature = "writer"))]
pub use write::PoolExchangePurgeCount;
#[cfg(any(test, feature = "writer"))]
pub use write::{
    decode_reserve_configuration_bitmap, AaveGhoDiscountHolderRow, AaveReserveDataUpdate,
    AaveStkAaveHolderRow, AaveVerificationPositionRow, AssetRow, ReserveConfiguration,
};
