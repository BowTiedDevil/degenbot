//! Typed console failures and the single [`CliError`] → [`ExitCode`] mapping
//! (ADR-051 D1).
//!
//! The workspace lint `exit = "deny"` forbids a library from aborting the host
//! process: `run` returns codes. `EX_CONFIG` (78, sysexits) is the typed fleet
//! boot refusal, `EX_USAGE` (64) is the operator-action refusal a supervisor
//! must not retry, and `EX_TEMPFAIL` (75) is the retryable refusal (ADR-112
//! D11).

use std::fmt;

use degenbot_aave::RunError as AaveRunError;
use degenbot_config::ConfigError;
use degenbot_db::sync::{PendingAction, StopReason, SyncError, TerminalDisposition};
use degenbot_db::DbError;

/// One active exchange's resume state, derived read-only from its per-pool
/// cursor rows (counts and synced-through coverage) by the pool updater's
/// diagnostic handle; legacy exchange-marker metadata is not consulted.
pub use degenbot_db::read::ExchangeResumeState;
use degenbot_pool_updater::RunError as PoolDriverError;
use degenbot_rpc::block_target::BlockTargetError;

/// The process exit code a command run maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// `0`: the command completed (including a `--dry-run`, which writes nothing,
    /// and a cooperative `Cancelled` run, whose committed chunks stay durable),
    /// or every entry of a multi-scope report carried the `Clean` disposition.
    Success,
    /// `1`: a typed command failure, including a declined confirmation and the
    /// pre-existing invocation verdicts (`InvalidBlockTag`, `InvalidArgument`,
    /// `OperatorRefused`) — a diagnosed failure, never an automatic retry.
    Failure,
    /// `69` (sysexits `EX_UNAVAILABLE`): the `InterventionRequired` disposition —
    /// the database, the run's record, or its fence needs an explicit operator
    /// remedy (the fenced schema upgrade, the declared administrative clear, a
    /// reset, a compromised fence — ADR-112 D11).
    Unavailable,
    /// `78` (sysexits `EX_CONFIG`): the typed fleet boot refusal — the host cannot
    /// host the fleet configuration.
    Config,
    /// `64` (sysexits `EX_USAGE`): the `OperatorActionRequired` disposition — the
    /// run's request is coherent but not eligible, so a supervisor retries
    /// nothing and a person must choose a different value (an eligible finalized
    /// target, a compatible mode, a resolved pending action — ADR-111 D2,
    /// ADR-112 D11).
    Usage,
    /// `75` (sysexits `EX_TEMPFAIL`): the `Retryable` disposition — the record the
    /// caller conditioned on moved, another writer holds the fence, or a
    /// transport/observation class ran out, so a supervisor re-reads and retries
    /// instead of escalating (ADR-112 D11).
    TempFail,
}

impl ExitCode {
    #[must_use]
    pub const fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Failure => 1,
            Self::Unavailable => 69,
            Self::Config => 78,
            Self::Usage => 64,
            Self::TempFail => 75,
        }
    }
}

/// An unrecognized label for a closed variant set: the rejected input plus the
/// known labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownVariant {
    /// The rejected input, verbatim.
    pub raw: String,
    /// The known labels, in declaration order.
    pub known: Vec<&'static str>,
}

impl fmt::Display for UnknownVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown variant {:?}: expected one of {}",
            self.raw,
            self.known.join(", ")
        )
    }
}

impl std::error::Error for UnknownVariant {}

/// A `pool update` (or `pool verify`) core failure plus the run context the
/// arm held when the core returned it.
///
/// The bare library text (`api error: backend connection task has stopped`)
/// alone is not an operator diagnostic, and the arm must not have to
/// reconstruct the run's identity at the print site — so the payload carries
/// it structurally: the endpoint, the chain, the requested block range, and,
/// for a mid-run failure, the per-exchange resume state read out of the
/// operator database. The updater commits per chunk, so a failed run keeps
/// every committed chunk and leaves the remaining exchanges' outstanding
/// work recorded in their cursors; the failure report makes it visible.
#[derive(Debug)]
pub struct PoolUpdateFailure {
    /// The underlying driver error.
    pub error: PoolDriverError,
    /// The RPC endpoint the run was bound to.
    pub rpc_url: String,
    /// The chain the run advances.
    pub chain_id: i64,
    /// The first block the run intended to process (the earliest committed
    /// cursor + 1; mirrors the core's own `initial_start_block`), or `None`
    /// when the pre-run resume read failed: an unreadable cursor is an unknown
    /// start, never the requested stop wearing a block number.
    pub from_block: Option<u64>,
    /// The resolved target block the run was advancing to; `None` when the
    /// request named no block (the head the run observed at its start).
    pub to_block: Option<u64>,
    /// The post-failure per-exchange resume snapshot; `None` when the
    /// read-only cursor read itself failed (or a non-run failure carried no
    /// snapshot).
    pub resume: Option<Vec<ExchangeResumeState>>,
}

impl PoolUpdateFailure {
    /// The operator-facing failure text.
    #[must_use]
    pub fn message(&self) -> String {
        let error_text = self.error.to_string();
        let range = self.range_text();
        let mut lines = if self.is_rpc_connection_failure(&error_text) {
            vec![
                format!(
                    "Chain {}: the RPC connection to {} dropped mid-run while advancing blocks \
                     {}; chunks already committed are kept. Rerunning resumes from the recorded \
                     per-exchange cursors.",
                    self.chain_id, self.rpc_url, range
                ),
                format!("  underlying error: {error_text}"),
            ]
        } else {
            vec![format!(
                "Chain {}: pool update against {} failed while advancing blocks {}: {error_text}",
                self.chain_id, self.rpc_url, range
            )]
        };
        lines.extend(self.resume_lines());
        lines.join("\n")
    }

    /// The range half of the failure line: `A-B`, or the run's own observed
    /// start head when the request named no block. An unreadable pre-run resume
    /// snapshot renders as an unknown start rather than borrowing the requested
    /// stop as though it were the committed one.
    fn range_text(&self) -> String {
        match (self.from_block, self.to_block) {
            (Some(from), Some(to)) => format!("{from}-{to}"),
            (Some(from), None) => format!("{from} to the head observed at run start"),
            (None, Some(to)) => format!("an unknown start to {to}"),
            (None, None) => String::from("an unknown start to the head observed at run start"),
        }
    }

    /// Whether the driver error is the RPC-connection class — a dropped or
    /// unreachable transport. The provider layer maps the transport's
    /// `BackendGone` (and the rest of the connection class) onto the
    /// `Connection failed` / `Request timeout` variants, which is what the
    /// updater surfaces inside the shared pipeline's provider error.
    ///
    /// The class is read off the stable `#[error]` prefixes
    /// `degenbot-core`'s `ProviderError` renders; the variant boundary is
    /// still matched structurally.
    fn is_rpc_connection_failure(&self, error_text: &str) -> bool {
        matches!(&self.error, PoolDriverError::Provider(_))
            && (error_text.starts_with("rpc error: Connection failed: ")
                || error_text.starts_with("rpc error: Request timeout: "))
    }

    /// The per-exchange resume lines: derived per-pool counts and synced-through
    /// coverage classify each active exchange as current, behind, or lacking any
    /// ready per-pool coverage — the outstanding work a rerun picks up.
    fn resume_lines(&self) -> Vec<String> {
        let Some(rows) = &self.resume else {
            return vec![
                "  exchange cursor state unavailable: the read-only resume check failed"
                    .to_string(),
            ];
        };
        if rows.is_empty() {
            return vec![format!(
                "  no active exchanges were registered for chain {}.",
                self.chain_id
            )];
        }
        let mut current = Vec::new();
        let mut behind = Vec::new();
        let mut never_updated = Vec::new();
        let to = self
            .to_block
            .map_or(i64::MAX, |to| i64::try_from(to).unwrap_or(i64::MAX));
        for row in rows {
            if row.total == 0 || row.ready == 0 {
                never_updated.push(format!(
                    "{} ({} pool(s) incomplete, {} missing cursor, no ready coverage)",
                    row.name, row.incomplete, row.missing_cursor
                ));
            } else if row.incomplete == 0 && row.min_synced_through.is_some_and(|block| block >= to)
            {
                let coverage = row.min_synced_through.unwrap_or_default();
                current.push(format!(
                    "{} (coverage {coverage}, {} pool(s) ready)",
                    row.name, row.ready
                ));
            } else {
                let coverage = row
                    .min_synced_through
                    .map_or_else(|| String::from("unknown"), |block| block.to_string());
                behind.push(format!(
                    "{} (minimum coverage {coverage}, {} of {} pool(s) incomplete, {} missing cursor)",
                    row.name, row.incomplete, row.total, row.missing_cursor
                ));
            }
        }
        let mut lines = Vec::new();
        if !current.is_empty() {
            lines.push(format!(
                "  current at the requested target: {}",
                current.join(", ")
            ));
        }
        if !behind.is_empty() {
            lines.push(format!(
                "  behind (derived per-pool coverage): {}",
                behind.join(", ")
            ));
        }
        if !never_updated.is_empty() {
            lines.push(format!(
                "  never updated or without ready coverage: {}",
                never_updated.join(", ")
            ));
        }
        lines
    }
}

/// A typed console failure.
///
/// Every variant carries the data the argv facade needs to render the
/// operator-facing line through [`CliError::message`]; rendering itself is the
/// facade's job (ADR-051 Q1).
#[derive(Debug)]
pub enum CliError {
    /// The host cannot host the fleet configuration; exits `EX_CONFIG` 78.
    BootRefused(String),
    /// The operator declined a confirmation prompt.
    Aborted,
    /// The database is stamped behind this binary's schema: an ordinary open
    /// refuses it (ADR-112 D11), and `database upgrade` is the explicit remedy.
    MigrationRequired {
        /// The schema version stamped in the database.
        current: u32,
        /// The schema version this binary requires.
        required: u32,
    },
    /// An unresolved restore manifest blocks a normal open or command: run
    /// `database restore --recover <path>` with the new binary first.
    RecoveryRequired {
        /// Sibling restore manifest path.
        manifest_path: String,
    },
    /// The file is a foreign `SQLite` database — the arm refuses to adopt it.
    DatabaseForeign,
    /// The schema state offers nothing for this arm (e.g. `cutover` on an empty
    /// file with no legacy history).
    DatabaseNothingToDo,
    /// The file is Alembic-stamped (a legacy schema). No arm of this binary writes
    /// into one outside `database heal` (ADR-011), and a write open hands back a
    /// writer over it — so the arm whose open produced this state refuses it,
    /// before any prompt and before any write.
    LegacyAlembic,
    /// Any other database failure (I/O, integrity, heal verification).
    Database(DbError),
    /// A filesystem failure outside the database (e.g. `database reset`
    /// bootstrapping a missing state-home directory chain).
    Io(std::io::Error),
    /// Driver-domain config resolution failed (ADR-051 D8).
    Config(ConfigError),
    /// An unknown chain selector (`--chain foo`): the console names chain slugs
    /// (`base`, `ethereum`) or numeric chain ids.
    UnknownChain {
        /// The rejected selector, verbatim.
        chain: String,
    },
    /// The deployments registry has no record for the resolved
    /// `(chain_id, name)` pair.
    UnknownDeployment {
        chain_id: u64,
        /// The DEX name slug (the `--name` value).
        name: String,
    },
    /// A `pool reset` target that no `exchanges` row matches on the resolved
    /// chain. The reset refuses rather than registering one: a mistyped DEX name
    /// must not silently create an exchange to then wipe.
    UnknownExchange {
        /// The chain the selector resolved to.
        chain_id: i64,
        /// The DEX name slug the operator named.
        name: String,
    },
    /// A malformed block identifier — the exact `Invalid block tag: {tag}`
    /// refusal.
    InvalidBlockTag(String),
    /// The RPC read that resolves a block identifier failed, or the resolved
    /// block number landed outside `u64`.
    BlockResolution(String),
    /// The provider cannot answer the `finalized` block tag: invalid params,
    /// method not found, or an unknown tag (ADR-111 D2).
    FinalizedUnsupported(String),
    /// The `finalized` watermark itself could not be observed: a transport,
    /// timeout, decode, or null-result failure. There is no fallback target
    /// (ADR-111 D2).
    FinalizedObservationFailed(String),
    /// The supplied address does not parse (`aave position show`).
    InvalidAddress(String),
    /// A required command argument is missing or malformed (`--pool-manager`
    /// on `--family v4`, an out-of-range chain id).
    InvalidArgument(String),
    /// `aave update` found no active Aave markets.
    NoActiveAaveMarkets,
    /// An `aave reset` target that no `aave_v3_markets` row matches. The reset
    /// refuses rather than registering one: a mistyped market name must not
    /// silently create a market to then wipe.
    UnknownAaveMarket { chain_id: u64, market_name: String },
    /// An Aave market another process may be mid-update or mid-reset. The arm
    /// refuses rather than racing a concurrent writer's chunk or purge.
    AaveMarketMidUpdate {
        market_id: i64,
        /// The distributor lock path another process holds.
        lock_path: String,
    },
    /// The record's `OperatorActionRequired` disposition still names the action
    /// this acquisition repeats, and the fresh preview proves the current
    /// request does not resolve it: a person chooses a different target or
    /// mode, and no clear is owed (ADR-112 D11). Exits `EX_USAGE` 64.
    OperatorActionPending {
        /// The blocked projection's key.
        projection: String,
        /// The action the operator must take.
        pending: PendingAction,
        /// The current invocation's raw target text; `None` is the default
        /// request. The message names THIS request, not the record's older one.
        request: Option<String>,
    },
    /// A `pool update` / `pool verify` core failure (DB/RPC/cancelled/
    /// verification), wrapped with the run context the arm held when the core
    /// returned it (endpoint, chain, requested range, per-exchange resume
    /// state) so the rendered diagnostic is complete.
    ///
    /// The payload is boxed to keep the variant out of the
    /// `result_large_err` budget every arm's `Result` shares.
    PoolUpdate(Box<PoolUpdateFailure>),
    /// A `pool update` driven through the coordinator failed outside a per-pool
    /// refusal: a census, assembly, ceiling, or coordinator read failed, so the
    /// run states the endpoint, the chain, and the cause.
    PoolCoordinated {
        /// The chain the run advances.
        chain_id: i64,
        /// The RPC endpoint the run was bound to.
        rpc_url: String,
        /// The refusal, spelled for the operator.
        message: String,
    },
    /// An `aave` core failure (DB/RPC/verification/market-not-found).
    AaveUpdate(AaveRunError),
    /// An `aave sync` run that recorded a terminal outcome: the stop reason it
    /// wrote and the refusal that produced it. The reason's own disposition is
    /// the supervisor consequence, so the run's record and this exit code cannot
    /// disagree.
    AaveSync {
        /// The market the run projected.
        market_id: i64,
        /// Why the run stopped; its disposition is this reason's own.
        reason: StopReason,
        /// The refusal that ended the run.
        message: String,
    },
    /// A refusal from the updater coordination substrate: the run registry, its
    /// fences, or a guarded clear (ADR-112 D5-D10). A wrapped database failure
    /// keeps its own typed class through `From<SyncError>`.
    Sync(SyncError),
    /// A read-session refusal outside the database and coordination classes (a
    /// frozen-cut closure, a scope refusal): it keeps its own class instead of
    /// being reported as a database decode failure.
    ReadSession(String),
    /// A command arm that `block_on`s the process-wide shared runtime was invoked
    /// from inside an existing `tokio` runtime. `the pool coordinator`/`run_aave_update`
    /// ride `get_runtime()` and must not nest; the arms hold the same
    /// constraint.
    RuntimeNested,
    /// The operator host refused a command: the `{"ok": false, "error": ...}`
    /// frame, rendered as one line (ADR-051 D6).
    OperatorRefused(String),
    /// A protocol-level failure talking to the operator host: an unreachable
    /// socket, a timed-out exchange, or a malformed/non-object/missing-`ok`
    /// response frame.
    OperatorProtocol(String),
    /// A client-side wire-hygiene refusal (an unknown `cordon_*` key, an
    /// empty posture patch, an unknown hop-family string), raised BEFORE the
    /// socket is touched. Domain validation stays server-side.
    OperatorHygiene(String),
    /// Migrating one exchange's fixed-pin rows to per-pool sync cursors failed.
    MigratePoolSync { exchange: i64, reason: String },
    /// `database migrate-pool-sync` refused an exchange carrying legacy
    /// adoption staging/baseline/provenance/invalidation/resolution state.
    LegacyAdoptionRefusal { exchange: i64, reason: String },
}

impl CliError {
    /// The operator-facing line for this failure.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::FinalizedUnsupported(message) => {
                format!("The RPC provider cannot answer the finalized block tag: {message}")
            }
            Self::FinalizedObservationFailed(message) => {
                format!("The finalized block watermark could not be observed: {message}")
            }
            Self::BootRefused(message)
            | Self::BlockResolution(message)
            | Self::InvalidArgument(message)
            | Self::OperatorRefused(message)
            | Self::OperatorProtocol(message)
            | Self::OperatorHygiene(message) => message.clone(),
            Self::Aborted => "Aborted!".to_string(),
            Self::MigrationRequired { current, required } => format!(
                "The database schema is at version {current} and this binary requires \
                 {required}; run `degenbot database upgrade`."
            ),
            Self::RecoveryRequired { manifest_path } => format!(
                "RecoveryRequired: an interrupted database restore left {manifest_path}; run \
                 `degenbot database restore --recover <database-path>` with the new binary before \
                 opening the database or invoking any previous binary."
            ),
            Self::DatabaseForeign => {
                "The database is unrecognized (a foreign SQLite file); refused.".to_string()
            }
            Self::DatabaseNothingToDo => {
                "The database has no legacy history; there is nothing to cut over.".to_string()
            }
            Self::LegacyAlembic => {
                "The database is Alembic-stamped (a legacy schema); this command writes nothing \
                 into one. Run `degenbot database heal` first."
                    .to_string()
            }
            Self::Database(err) => err.to_string(),
            Self::Io(err) => err.to_string(),
            Self::Config(err) => err.to_string(),
            Self::PoolCoordinated {
                chain_id,
                rpc_url,
                message,
            } => format!("Chain {chain_id}: pool update against {rpc_url} failed: {message}"),
            Self::UnknownChain { chain } => format!(
                "Unknown chain {chain:?}: expected a chain slug (base, ethereum) or a numeric \
                 chain id."
            ),
            Self::UnknownDeployment { chain_id, name } => {
                format!("The deployments registry has no record for {name:?} on chain {chain_id}.")
            }
            Self::UnknownExchange { chain_id, name } => {
                format!("No exchange named {name:?} on chain {chain_id}.")
            }
            Self::InvalidBlockTag(tag) => format!("Invalid block tag: {tag}"),
            Self::InvalidAddress(address) => format!("Invalid address: {address}"),
            Self::NoActiveAaveMarkets => "No active Aave markets found.".to_string(),
            Self::UnknownAaveMarket {
                chain_id,
                market_name,
            } => format!("No Aave V3 market named {market_name:?} on chain {chain_id}."),
            Self::AaveMarketMidUpdate {
                market_id,
                lock_path,
            } => format!(
                "Aave market {market_id} is mid-update (another process holds {lock_path}); \
                 refusing to proceed."
            ),
            Self::OperatorActionPending {
                projection,
                pending,
                request,
            } => format!(
                "{projection} holds a pending {pending} action; the current request ({}) does not \
                 resolve it. Choose a different target or mode.",
                request.as_deref().unwrap_or("the default target")
            ),
            Self::PoolUpdate(failure) => failure.message(),
            Self::AaveUpdate(err) => err.to_string(),
            Self::AaveSync {
                market_id,
                reason,
                message,
            } => format!("Aave market {market_id} continuous sync failed: {message} ({reason})."),
            Self::Sync(err) => err.to_string(),
            Self::ReadSession(reason) => reason.clone(),
            Self::MigratePoolSync { exchange, reason } => {
                format!("migrating exchange {exchange}'s per-pool sync rows failed: {reason}")
            }
            Self::LegacyAdoptionRefusal { exchange, reason } => {
                format!("migrating exchange {exchange}'s per-pool sync rows refused: {reason}")
            }
            Self::RuntimeNested => "the command arms own their tokio runtime; do not run them \
                 from inside an existing runtime"
                .to_string(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(err) => Some(err),
            Self::Config(err) => Some(err),
            Self::PoolUpdate(failure) => Some(&failure.error),
            Self::AaveUpdate(err) => Some(err),
            Self::Sync(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// Map a database error onto its typed console failure.
///
/// A foreign-file failure stays typed here — the facade must be able to point
/// the operator at the right remedy without string matching.
impl From<DbError> for CliError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::UnrecognizedSchema => Self::DatabaseForeign,
            DbError::MigrationRequired { current, required } => {
                Self::MigrationRequired { current, required }
            }
            DbError::RecoveryRequired { manifest_path } => Self::RecoveryRequired { manifest_path },
            other => Self::Database(other),
        }
    }
}

/// Map a coordination-substrate refusal onto its typed console failure.
///
/// A `SyncError::Db` payload IS the database failure it wraps, so it keeps the
/// class the rest of the console already gives that failure (an unmigrated
/// schema stays `MigrationRequired`, a foreign file keeps its own refusal);
/// every other refusal is the substrate's own typed answer.
impl From<SyncError> for CliError {
    fn from(err: SyncError) -> Self {
        match err {
            SyncError::Db(err) => Self::from(err),
            other => Self::Sync(other),
        }
    }
}

impl From<ConfigError> for CliError {
    fn from(err: ConfigError) -> Self {
        Self::Config(err)
    }
}

/// Map a read-session refusal onto its typed console failure: the database
/// keeps its own class, a coordination refusal keeps the substrate's typed
/// answer, and every remaining session refusal keeps its own message rather
/// than being re-encoded as a decode failure.
impl From<degenbot_db::read_session::ReadError> for CliError {
    fn from(err: degenbot_db::read_session::ReadError) -> Self {
        match err {
            degenbot_db::read_session::ReadError::Db(error) => Self::from(error),
            degenbot_db::read_session::ReadError::Sync(error) => Self::from(error),
            other => Self::ReadSession(other.to_string()),
        }
    }
}

/// Map a block-target failure onto its typed console failure, preserving the
/// variant and the message each arm already rendered (ADR-111 D2).
impl From<BlockTargetError> for CliError {
    fn from(err: BlockTargetError) -> Self {
        match err {
            BlockTargetError::InvalidBlockTag(raw) => Self::InvalidBlockTag(raw),
            BlockTargetError::BlockResolution(message) => Self::BlockResolution(message),
            BlockTargetError::FinalizedUnsupported(message) => Self::FinalizedUnsupported(message),
            BlockTargetError::FinalizedObservationFailed(message) => {
                Self::FinalizedObservationFailed(message)
            }
        }
    }
}

/// The supervisor disposition an acquisition refusal carries (ADR-112
/// D5-D11): a held, moved, or superseded record is retryable; a missing clear or
/// a compromised fence is the operator's intervention; a pending action is the
/// operator's choice. Every other substrate refusal is a diagnosed failure.
fn sync_disposition(err: &SyncError) -> Option<TerminalDisposition> {
    match err {
        SyncError::MarketHeld { .. }
        | SyncError::RecordChanged { .. }
        | SyncError::StaleWriter { .. } => Some(TerminalDisposition::Retryable),
        SyncError::ClearRequired { .. } | SyncError::FenceCompromised { .. } => {
            Some(TerminalDisposition::InterventionRequired)
        }
        SyncError::OperatorActionPending { .. } => {
            Some(TerminalDisposition::OperatorActionRequired)
        }
        SyncError::Db(_)
        | SyncError::DatabaseMismatch { .. }
        | SyncError::ScopeNotHeld { .. }
        | SyncError::RunActive { .. }
        | SyncError::ClearMismatch { .. }
        | SyncError::RecordMissing { .. }
        | SyncError::NothingToClear { .. }
        | SyncError::Transition { .. }
        | SyncError::GuardMismatch { .. }
        | SyncError::Evidence(_)
        | SyncError::RecoveryEvidence(_)
        | SyncError::Unknown { .. }
        | SyncError::NoScopes
        | SyncError::ScopeShape { .. }
        | SyncError::Refused { .. }
        | SyncError::CursorMoved(_) => None,
    }
}

/// The ONE terminal-disposition → exit-code table (ADR-112 D7/D11). A failure
/// and a completed report both route through it, so no surface can disagree with
/// the disposition its own record carries.
impl From<TerminalDisposition> for ExitCode {
    fn from(disposition: TerminalDisposition) -> Self {
        match disposition {
            TerminalDisposition::Clean => Self::Success,
            TerminalDisposition::Retryable => Self::TempFail,
            TerminalDisposition::OperatorActionRequired => Self::Usage,
            TerminalDisposition::InterventionRequired => Self::Unavailable,
        }
    }
}

impl CliError {
    /// The terminal disposition this failure carries, when it names one
    /// (ADR-112 D7/D11). `None` is an ordinary diagnosed failure that exits `1`
    /// and requires a person's diagnosis rather than a supervisor's retry.
    #[must_use]
    #[expect(clippy::match_same_arms)]
    pub fn disposition(&self) -> Option<TerminalDisposition> {
        match self {
            Self::MigrationRequired { .. }
            | Self::RecoveryRequired { .. }
            | Self::FinalizedUnsupported(_) => Some(TerminalDisposition::InterventionRequired),
            Self::FinalizedObservationFailed(_) | Self::AaveMarketMidUpdate { .. } => {
                Some(TerminalDisposition::Retryable)
            }
            Self::OperatorActionPending { .. } | Self::LegacyAdoptionRefusal { .. } => {
                Some(TerminalDisposition::OperatorActionRequired)
            }
            Self::Sync(err) => sync_disposition(err),
            Self::ReadSession(_) => None,
            Self::PoolUpdate(_) => None,
            Self::AaveUpdate(err) => Some(err.stop_reason().disposition()),
            Self::AaveSync { reason, .. } => Some(reason.disposition()),
            Self::BootRefused(_)
            | Self::Aborted
            | Self::DatabaseForeign
            | Self::DatabaseNothingToDo
            | Self::LegacyAlembic
            | Self::Database(_)
            | Self::Io(_)
            | Self::Config(_)
            | Self::UnknownChain { .. }
            | Self::UnknownDeployment { .. }
            | Self::UnknownExchange { .. }
            | Self::PoolCoordinated { .. }
            | Self::InvalidBlockTag(_)
            | Self::BlockResolution(_)
            | Self::InvalidAddress(_)
            | Self::InvalidArgument(_)
            | Self::NoActiveAaveMarkets
            | Self::UnknownAaveMarket { .. }
            | Self::RuntimeNested
            | Self::OperatorRefused(_)
            | Self::OperatorProtocol(_)
            | Self::OperatorHygiene(_)
            | Self::MigratePoolSync { .. } => None,
        }
    }
}

/// THE one `CliError → ExitCode` mapping site (ADR-051 D1, ADR-112 D11).
impl From<&CliError> for ExitCode {
    fn from(err: &CliError) -> Self {
        match err {
            // The typed fleet boot refusal is the lone `EX_CONFIG` arm.
            CliError::BootRefused(_) => Self::Config,
            other => other.disposition().map_or(Self::Failure, Self::from),
        }
    }
}

impl From<CliError> for ExitCode {
    fn from(err: CliError) -> Self {
        Self::from(&err)
    }
}

#[cfg(test)]
mod tests {
    //! The pool-failure rendering (the `pool update` diagnostic).
    use super::*;
    use degenbot_db::DbError;

    #[test]
    fn a_changed_record_is_the_one_retryable_refusal() {
        let err = CliError::Sync(SyncError::RecordChanged {
            projection: "aave-market:1".to_string(),
            expected_version: Some(4),
            current_version: Some(5),
        });

        assert_eq!(ExitCode::from(&err), ExitCode::TempFail);
        assert_eq!(ExitCode::from(&err).code(), 75);
        assert!(
            err.message().contains("aave-market:1 changed"),
            "{}",
            err.message()
        );
        assert!(
            std::error::Error::source(&err).is_some(),
            "the substrate refusal is the failure's source"
        );
    }

    #[test]
    fn a_wrapped_database_failure_keeps_its_own_console_class() {
        let migrated = CliError::from(SyncError::Db(DbError::MigrationRequired {
            current: 1,
            required: 2,
        }));
        assert!(matches!(migrated, CliError::MigrationRequired { .. }));
        assert_eq!(ExitCode::from(&migrated), ExitCode::Unavailable);

        let foreign = CliError::from(SyncError::Db(DbError::UnrecognizedSchema));
        assert!(matches!(foreign, CliError::DatabaseForeign));
    }

    #[test]
    fn every_other_sync_refusal_is_a_diagnosed_failure() {
        let err = CliError::Sync(SyncError::NothingToClear {
            projection: "aave-market:1".to_string(),
            disposition: degenbot_db::sync::TerminalDisposition::Clean,
        });

        assert_eq!(ExitCode::from(&err), ExitCode::Failure);
        assert_eq!(ExitCode::from(&err).code(), 1);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one row per coordination refusal is intrinsic to the table"
    )]
    fn every_coordination_refusal_states_its_console_disposition() {
        use degenbot_db::sync::error::CursorClaim;
        use degenbot_db::sync::{
            ChunkRefusal, DeclaredClear, Lifecycle, PendingAction, TerminalDisposition,
        };

        let projection = || "aave-market:1".to_string();
        let retryable = Some(TerminalDisposition::Retryable);
        let intervention = Some(TerminalDisposition::InterventionRequired);
        let action = Some(TerminalDisposition::OperatorActionRequired);
        let cases: Vec<(SyncError, Option<TerminalDisposition>)> = vec![
            (
                SyncError::MarketHeld {
                    projection: projection(),
                    lock_path: String::from("market.lock"),
                },
                retryable,
            ),
            (
                SyncError::StaleWriter {
                    projection: projection(),
                    expected_run: 2,
                    expected_epoch: 1,
                },
                retryable,
            ),
            (
                SyncError::RecordChanged {
                    projection: projection(),
                    expected_version: Some(1),
                    current_version: Some(2),
                },
                retryable,
            ),
            (
                SyncError::ClearRequired {
                    projection: projection(),
                    declared: DeclaredClear::ClearUpdater,
                },
                intervention,
            ),
            (
                SyncError::FenceCompromised {
                    projection: projection(),
                    fault: String::from("the fence moved"),
                },
                intervention,
            ),
            (
                SyncError::OperatorActionPending {
                    projection: projection(),
                    pending: PendingAction::TargetSelection,
                },
                action,
            ),
            (
                SyncError::NothingToClear {
                    projection: projection(),
                    disposition: TerminalDisposition::Clean,
                },
                None,
            ),
            (
                SyncError::Transition {
                    from: Lifecycle::Stopped,
                    to: Lifecycle::Following,
                },
                None,
            ),
            (
                SyncError::Refused {
                    projection: projection(),
                    refusal: ChunkRefusal::Dormant {
                        lifecycle: Lifecycle::Starting,
                    },
                },
                None,
            ),
            (
                SyncError::cursor_moved(
                    &projection(),
                    CursorClaim {
                        chain: None,
                        height: None,
                        hash: None,
                        origin: None,
                    },
                    CursorClaim {
                        chain: Some(1),
                        height: Some(2),
                        hash: None,
                        origin: None,
                    },
                ),
                None,
            ),
            (SyncError::NoScopes, None),
        ];
        for (error, disposition) in cases {
            assert_eq!(
                CliError::Sync(error).disposition(),
                disposition,
                "the console states the substrate's own disposition"
            );
        }
    }

    #[test]
    fn a_wrapped_run_class_keeps_its_disposition_at_every_wrapper_depth() {
        let held = || {
            degenbot_aave::RunError::Sync(SyncError::MarketHeld {
                projection: "aave-market:1".to_string(),
                lock_path: "market.lock".to_string(),
            })
        };
        assert_eq!(
            ExitCode::from(&CliError::AaveUpdate(held())),
            ExitCode::TempFail,
            "a held market is the supervisor's next acquisition"
        );
        assert_eq!(
            ExitCode::from(&CliError::AaveSync {
                market_id: 1,
                reason: held().stop_reason(),
                message: String::from("the fence is held"),
            }),
            ExitCode::TempFail,
            "the run's recorded reason and the console agree"
        );
        assert_eq!(
            ExitCode::from(&CliError::AaveUpdate(
                degenbot_aave::RunError::ContinuousWriter(degenbot_db::sync::WriterError::Sync(
                    SyncError::FenceCompromised {
                        projection: "aave-market:1".to_string(),
                        fault: String::from("the fence moved"),
                    }
                ))
            )),
            ExitCode::Unavailable,
            "the writer wrapper does not stop a lost fence's class"
        );
    }

    /// A read-session refusal that is neither the database's nor
    /// coordination's keeps its own class instead of being re-encoded as a
    /// decode failure; a coordination refusal keeps the substrate class.
    #[test]
    fn a_read_session_refusal_keeps_its_own_class() {
        let closed = CliError::from(degenbot_db::read_session::ReadError::HeldReadClosed);
        assert!(matches!(closed, CliError::ReadSession(_)), "{closed:?}");
        let sync = CliError::from(degenbot_db::read_session::ReadError::Sync(
            SyncError::MarketHeld {
                projection: "aave-market:1".to_string(),
                lock_path: "market.lock".to_string(),
            },
        ));
        assert!(matches!(sync, CliError::Sync(_)), "{sync:?}");
    }
}
