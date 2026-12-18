//! The clap v4 argv tree and the argv -> [`Command`] mapping (ADR-051 D2).
//!
//! This is the ONE place argv is spelled. The mapping below translates clap
//! matches into the constructor-parsed values of `degenbot-cli-core` and never
//! re-encodes semantics: every arm, flag, prompt and exit code lives there.
//!
//! # Command-tree shape (ADR-051)
//!
//! - **`exchange` (ADR-051 D5):** one data-driven command,
//!   `exchange activate|deactivate --chain <slug|id> --name <dex>`, resolving
//!   the pair against [`RETIRED_EXCHANGES`](degenbot_cli_core::RETIRED_EXCHANGES).
//! - **`aave activate|deactivate`:** takes `chain_id` and resolves the
//!   deployment from [`AAVE_DEPLOYMENTS`](degenbot_cli_core::AAVE_DEPLOYMENTS),
//!   so the tree is `aave activate [--chain-id <id>]` with the Ethereum
//!   default (1) when no chain layer supplied a value.
//! - **`aave position show <ADDRESS>`:** its chain selector IS the global
//!   `--chain-id` (ADR-051 D8); cli-core's arm takes the resolved session
//!   chain id.
//! - **`--socket`:** cli-core resolves the operator socket through the cascade
//!   `--socket` > `DEGENBOT_OPERATOR_SOCKET` > `~/.config/degenbot/operator.sock`
//!   ([`resolve_socket`](degenbot_cli_core::resolve_socket)); the flag is
//!   optional here because cli-core owns the cascade.
//! - **`database reset`:** present and visible here (cli-core carries the arm).
//! - **Flag help text** is the console's public help text. Inputs are argv-only:
//!   the only env vocabulary the console owns is the driver-domain set of
//!   ADR-051 D8.

use std::io::Write as _;
use std::path::PathBuf;

use clap::{ArgAction, Args, CommandFactory as _, Parser, Subcommand, ValueEnum};
use degenbot_cli_core::{
    AaveCommand, CliContext, CliError, Command, ConfigCommand, DatabaseCommand, ExchangeCommand,
    FleetCommand, PathCommand, PathDirection, PoolCommand, PoolFamily, PosturePatchEntry,
    StrategyCommand, StrategyFacet, DEFAULT_CHECKPOINT_CADENCE, DEFAULT_CHUNK_SIZE,
    DEFAULT_MAX_BLOCK_RANGE, DEFAULT_MAX_EVIDENCE_BYTES, DEFAULT_MAX_UNFINALIZED_BLOCKS,
    DEFAULT_VERIFY_ALL_INTERVAL,
};
use degenbot_config::{EnvVars, NodeTransport, ProcessEnv, DEFAULT_CHAIN_ID_ENV};

use crate::progress::Surfaces;
use crate::VERSION_LINE;

/// The degenbot console.
#[derive(Debug, Parser)]
#[command(
    name = "degenbot",
    about = "Perform cli.",
    version = VERSION_LINE,
    arg_required_else_help = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Path to the SQLite database (`--database` > `DEGENBOT_DB_PATH` >
    /// `<state_home>/degenbot/db/degenbot.db`).
    #[arg(long, global = true, value_name = "PATH")]
    pub database: Option<String>,

    /// Session chain id (`--chain-id` > `DEGENBOT_DEFAULT_CHAIN_ID`).
    #[arg(long, global = true, value_name = "CHAIN_ID")]
    pub chain_id: Option<String>,

    /// Node RPC endpoint; the value's own scheme picks its transport
    /// (`wss://` > ws, `http://` > http, `ipc://` or a socket path > ipc).
    /// Repeat it to set one endpoint per transport. The explicit layer
    /// outranks the per-chain endpoint env families and the `nodes.*` file
    /// tables.
    #[arg(long = "node", global = true, value_name = "URI", value_parser = parse_node)]
    pub node: Vec<NodeArg>,

    /// Typed config file the `strategy` verbs read and write (`--config` >
    /// `DEGENBOT_CONFIG` > the XDG config home).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<String>,
}

/// The command groups.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Database commands.
    Database {
        /// The database command.
        #[command(subcommand)]
        command: DatabaseSub,
    },
    /// Exchange commands.
    Exchange {
        /// The exchange command.
        #[command(subcommand)]
        command: ExchangeSub,
    },
    /// Pool commands.
    Pool {
        /// The pool command.
        #[command(subcommand)]
        command: PoolSub,
    },
    /// Aave commands.
    Aave {
        /// The aave command.
        #[command(subcommand)]
        command: AaveSub,
    },
    /// Steer the live worker fleet over the operator command channel.
    Fleet {
        /// The fleet command.
        #[command(subcommand)]
        command: FleetSub,
    },
    /// Steer a live bot over the operator command channel.
    Path {
        /// The path command.
        #[command(subcommand)]
        command: PathSub,
    },
    /// Inspect the operator config file and the values it resolves to.
    Config {
        /// The config command.
        #[command(subcommand)]
        command: ConfigSub,
    },
    /// Inspect the typed strategy facets (ADR-055).
    Strategy {
        /// The strategy command.
        #[command(subcommand)]
        command: StrategySub,
    },
}

/// The `database` command group.
#[derive(Debug, Subcommand)]
pub enum DatabaseSub {
    /// Back up the database.
    Backup,
    /// Remove and recreate the database.
    Reset {
        /// Skip confirmation prompt.
        #[arg(long)]
        force: bool,
    },
    /// Apply the pending Rust schema steps to the database (explicit and
    /// maintenance-fenced; an ordinary open never migrates).
    Upgrade {
        /// Skip confirmation prompt.
        #[arg(long)]
        force: bool,
    },
    /// Compact the database.
    Compact,
    /// Flip an Alembic-stamped DB into Rust schema ownership (ADR-010).
    Cutover {
        /// Report the schema state + what cutover would do; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt and run the cutover.
        #[arg(long)]
        force: bool,
    },
    /// Rebuild an Alembic-stamped DB into Rust ownership via dump-and-restore
    /// (ADR-011).
    Heal {
        /// Report the schema state + what heal would do; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt and run the heal.
        #[arg(long)]
        force: bool,
    },
    /// Classify and apply the per-pool sync migration for one exchange
    /// (explicit and operator-driven; an ordinary open never migrates).
    MigratePoolSync {
        /// The exchange whose legacy fixed-pin rows are migrated.
        #[arg(long)]
        exchange: i64,
        /// The resume anchor: the block the plan targets.
        #[arg(long)]
        target: u64,
        /// What one resnapshot is assumed to cost, in pool-blocks. Without it the
        /// plan is measured by the policy constant, which is NOT calibrated against
        /// a live node; the report then marks the unit uncalibrated and an apply
        /// that would commit a `resnapshot_required` choice asks first.
        #[arg(long)]
        resnapshot_unit: Option<u64>,
        /// Report the plan and write nothing. It writes nothing to EXISTING state:
        /// the open still applies the head schema, so a missing or empty file is
        /// initialised before the plan is read.
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt.
        #[arg(long)]
        force: bool,
    },
    /// Inspect the database schema state (read-only; never writes).
    Inspect,
    /// Report every registered projection's updater run record, cursor,
    /// continuous eligibility, discovery/liquidity summary, and fence health
    /// (read-only, no RPC, no maintenance hold; ADR-112 D11).
    Status {
        /// Render the snapshot as one deterministic JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Acknowledge a blocked updater run record so the next acquisition is
    /// admitted (ADR-112 D10). Never an automatic takeover: stop the old
    /// process first.
    ClearUpdater {
        /// The projection whose record is acknowledged:
        /// `aave-market:<id>` or `pool-exchange:<chain>:<exchange>`.
        #[arg(long, value_name = "KEY")]
        projection: String,
        /// Why the record is cleared (recorded in the acknowledgement).
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// Restore a verified pre-upgrade backup onto the destination database
    /// (normal rollback path), or run recovery-only phase-table recovery with
    /// `--recover <path>`. Normal mode requires --source, --destination,
    /// --expect-sha256, --expect-schema-version, --row-probe, and
    /// --previous-binary before any staging or destination mutation.
    Restore {
        /// Recovery-only mode: destination carrying a sibling restore manifest.
        /// Performs ONLY manifest phase-table recovery/rollback/cleanup under
        /// the destination maintenance fence.
        #[arg(long, value_name = "PATH")]
        recover: Option<PathBuf>,
        /// Verified pre-upgrade backup path (normal mode, required).
        #[arg(long, value_name = "PATH")]
        source: Option<PathBuf>,
        /// Destination database path (normal mode, required).
        #[arg(long, value_name = "PATH")]
        destination: Option<PathBuf>,
        /// Expected SHA-256 of the backup (normal mode, required).
        #[arg(long, value_name = "HEX")]
        expect_sha256: Option<String>,
        /// Expected schema version stamped in the backup (normal mode, required).
        #[arg(long, value_name = "N")]
        expect_schema_version: Option<u32>,
        /// Stage-A read-only row expectation as inline JSON or a JSON file
        /// (normal mode, at least one required; repeatable).
        #[arg(long, value_name = "JSON_OR_FILE", action = ArgAction::Append)]
        row_probe: Vec<String>,
        /// Previous release binary used for Stage-B status validation and
        /// automatic golden derivation (normal mode, REQUIRED).
        #[arg(long, value_name = "PATH")]
        previous_binary: Option<PathBuf>,
        /// Skip the restore confirmation prompt.
        #[arg(long)]
        force: bool,
        /// Render the restore/recovery outcome as one deterministic JSON object.
        #[arg(long)]
        json: bool,
    },
}

/// The `exchange` command group.
#[derive(Debug, Subcommand)]
pub enum ExchangeSub {
    /// Activate the exchange. Liquidity pools for all activated exchanges are
    /// included when running "pool update".
    Activate {
        /// The chain selector: a chain slug (`base`, `ethereum`) or a numeric
        /// chain id.
        #[arg(long, value_name = "CHAIN")]
        chain: String,
        /// The DEX name slug stored in the database (`aerodrome_v2`,
        /// `uniswap_v3`, …).
        #[arg(long, value_name = "NAME")]
        name: String,
    },
    /// Deactivate the exchange. Liquidity pools for all deactivated exchanges
    /// are not included when running "pool update".
    Deactivate {
        /// The chain selector: a chain slug (`base`, `ethereum`) or a numeric
        /// chain id.
        #[arg(long, value_name = "CHAIN")]
        chain: String,
        /// The DEX name slug stored in the database.
        #[arg(long, value_name = "NAME")]
        name: String,
    },
    /// List the supported exchanges and their activation state.
    List {
        /// Restrict the list to one chain (a chain slug or numeric id).
        #[arg(long, value_name = "CHAIN")]
        chain: Option<String>,
    },
}

/// The `pool` command group.
#[derive(Debug, Subcommand)]
pub enum PoolSub {
    /// Update liquidity pool information for activated exchanges across all
    /// chains, or only the chain named by an explicit `--chain-id`.
    ///
    /// Without `--chain-id`, every chain with an active exchange is updated in
    /// ascending chain-id order. The env/config session chain default does not
    /// narrow the run; pass `--chain-id <CHAIN_ID>` to update one chain.
    ///
    /// The run is driven by the pool-sync coordinator: each pool carries its own
    /// snapshot and synced-through coordinate. One-shot runs accept `--to-block`
    /// as a target CEILING; `--follow` runs until interrupted with no target.
    Update {
        /// Follow every active exchange until cooperative cancellation
        /// (Ctrl+C). Mutually exclusive with `--to-block`.
        #[arg(long = "follow", action = ArgAction::SetTrue, conflicts_with = "to_block")]
        follow: bool,
        /// The one-shot run's target CEILING. Must be a valid block identifier:
        /// 'earliest', 'finalized', 'safe', 'latest', 'pending', with an optional
        /// offset (e.g. 'latest:-64'). Every pool reaches the ceiling through its
        /// own coverage, so pools legitimately end at different snapshot heights;
        /// omitted, the run drives the registry to the head it observes until no
        /// pool is pending.
        #[arg(long = "to-block", value_name = "BLOCK")]
        to_block: Option<String>,
        /// Keep the console quiet for the whole run: no progress bar and no
        /// progress lines. The run's final report still renders.
        #[arg(long = "silent", action = ArgAction::SetTrue)]
        silent: bool,
    },
    /// Reset ONE exchange: purge its pools, liquidity maps, and continuous
    /// evidence, then re-seed the cold-boot substrate a fresh activation writes.
    /// The disaster door for a pool exchange whose progress no evidence can
    /// restore — one exchange per invocation, never every exchange.
    Reset {
        /// The chain selector: a chain slug (`base`, `ethereum`) or a numeric
        /// chain id.
        #[arg(long = "chain", value_name = "CHAIN", required = true)]
        chain: String,
        /// The DEX name slug stored in the database (`aerodrome_v2`,
        /// `uniswap_v3`, …). Required: a reset never names a set of exchanges.
        #[arg(long = "name", value_name = "NAME", required = true)]
        name: String,
        /// Preview the purge's per-relation counts without deleting anything.
        #[arg(long = "dry-run", action = ArgAction::SetTrue)]
        dry_run: bool,
    },
    /// Show the derived discovery, liquidity, and run status for one chain's
    /// pool exchanges, including orphan registry records (read-only, no RPC,
    /// no maintenance hold).
    Status {
        /// The chain selector: a chain slug (`base`, `ethereum`) or a numeric
        /// chain id.
        #[arg(long = "chain", value_name = "CHAIN", required = true)]
        chain: String,
        /// Restrict to one DEX name slug stored in the database.
        #[arg(long = "name", value_name = "NAME")]
        name: Option<String>,
        /// Render the status as one deterministic JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Adopt a legacy-synced exchange one time (ADR-119 W1-W10), or record the
    /// local recovery disposition for its unresolved legacy evidence.
    AdoptLegacy {
        /// The chain selector: a chain slug (`base`, `ethereum`) or a numeric
        /// chain id.
        #[arg(long = "chain", value_name = "CHAIN", required = true)]
        chain: String,
        /// The DEX name slug stored in the database.
        #[arg(long = "name", value_name = "NAME", required = true)]
        name: String,
        /// Read-only pre-v24 (schema-21) backup carrying the legacy marker.
        #[arg(
            long = "legacy-db",
            value_name = "PATH",
            conflicts_with_all = ["anchor_block", "anchor_hash", "resnapshot_unresolved"]
        )]
        legacy_db: Option<std::path::PathBuf>,
        /// Operator-attested marker block (requires --anchor-hash).
        #[arg(
            long = "anchor-block",
            value_name = "BLOCK",
            requires = "anchor_hash",
            conflicts_with_all = ["legacy_db", "resnapshot_unresolved"]
        )]
        anchor_block: Option<u64>,
        /// Operator-attested marker hash (requires --anchor-block).
        #[arg(
            long = "anchor-hash",
            value_name = "HASH",
            requires = "anchor_block",
            conflicts_with_all = ["legacy_db", "resnapshot_unresolved"]
        )]
        anchor_hash: Option<String>,
        /// Canonical-hash verification endpoint for adoption modes.
        #[arg(
            long = "rpc-url",
            value_name = "URL",
            required_unless_present = "resnapshot_unresolved"
        )]
        rpc_url: Option<String>,
        /// Local/offline recovery disposition (no RPC required or issued).
        #[arg(
            long = "resnapshot-unresolved",
            action = ArgAction::SetTrue,
            conflicts_with_all = ["legacy_db", "anchor_block", "anchor_hash"]
        )]
        resnapshot_unresolved: bool,
        /// Compute and report the plan/refusal/resolution counts; write nothing.
        #[arg(long = "dry-run", action = ArgAction::SetTrue)]
        dry_run: bool,
        /// Skip interactive confirmation of an already-valid plan only.
        #[arg(long = "force", action = ArgAction::SetTrue)]
        force: bool,
    },
    /// Verify a pool's committed liquidity map against on-chain truth.
    Verify {
        /// The HTTP RPC endpoint to read on-chain truth from.
        #[arg(long = "rpc-url", value_name = "URL", required = true)]
        rpc_url: String,
        /// The chain id the pool lives on. The Rust field is named
        /// `pool_chain_id` so its clap arg id cannot collide with the global
        /// `--chain-id` driver flag; the argv spelling stays `--chain`.
        #[arg(long = "chain", value_name = "CHAIN_ID", required = true)]
        pool_chain_id: i64,
        /// The block number to read on-chain truth at.
        #[arg(long = "block", value_name = "BLOCK", required = true)]
        block_number: u64,
        #[arg(
            long = "pool",
            value_name = "POOL",
            required = true,
            help = "The pool to verify. V3: the pool contract address. V4: the PoolId (pool_hash, bytes32 hex 0x…)."
        )]
        pool: String,
        #[arg(
            long = "family",
            value_enum,
            required = true,
            help = "The pool family (selects ticks()/tickBitmap() vs PoolManager extsload)."
        )]
        family: FamilyArg,
        #[arg(
            long = "pool-manager",
            value_name = "ADDRESS",
            help = "(V4 only) The deployed V4 PoolManager singleton address (the V4 exchange's factory). Required for --family v4."
        )]
        pool_manager: Option<String>,
    },
}

/// The `--verify-all` / `--no-verify-all` pair — the market-wide policy the
/// pool updater exposes. The pool updater's per-chunk on-chain-truth gate is
/// unconditional (the chunk's coherence mechanism, not an option), so this
/// group has no `--verify-chunk` spelling: passing one is an unknown-argument
/// error at the boundary.
#[derive(Debug, Clone, Args)]
pub struct MarketVerifyFlags {
    /// Run a pre-commit FULL verification at the block boundary set by
    /// `--verify-all-interval` AND when the run completes its last block. Off
    /// by default (operator opt-in).
    #[arg(long = "verify-all", action = ArgAction::SetTrue, overrides_with = "no_verify_all")]
    pub verify_all: bool,
    /// Disable the market-wide `--verify-all` gate.
    #[arg(long = "no-verify-all", action = ArgAction::SetTrue, overrides_with = "verify_all")]
    pub no_verify_all: bool,
}

impl MarketVerifyFlags {
    /// The market-wide gate value: default OFF, `--verify-all` turns it on.
    ///
    /// # Errors
    ///
    /// A non-clap construction that sets both flags is refused here rather than
    /// silently resolving the contradiction differently at each call site.
    #[expect(clippy::result_large_err)]
    pub fn all_gate(&self) -> Result<bool, CliError> {
        verify_gate(self.verify_all, self.no_verify_all, false, "verify-all")
    }
}

/// The `--verify-chunk` / `--verify-all` gate pairs the AAVE updater exposes.
#[derive(Debug, Clone, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the two on/off gate pairs are argv vocabulary, not state: each pair is two mutually-overriding flags"
)]
pub struct VerifyFlags {
    /// Run the pre-commit per-chunk on-chain-truth gate before each chunk's
    /// persist commits. A divergence rolls back the chunk + does NOT advance
    /// `last_update_block`.
    #[arg(long = "verify-chunk", action = ArgAction::SetTrue, overrides_with = "no_verify_chunk")]
    pub verify_chunk: bool,
    /// Disable the pre-commit per-chunk on-chain-truth gate.
    #[arg(long = "no-verify-chunk", action = ArgAction::SetTrue, overrides_with = "verify_chunk")]
    pub no_verify_chunk: bool,
    /// Run a pre-commit FULL verification at the block boundary set by
    /// `--verify-all-interval` AND when the run completes its last block. Off
    /// by default (operator opt-in).
    #[arg(long = "verify-all", action = ArgAction::SetTrue, overrides_with = "no_verify_all")]
    pub verify_all: bool,
    /// Disable the market-wide `--verify-all` gate.
    #[arg(long = "no-verify-all", action = ArgAction::SetTrue, overrides_with = "verify_all")]
    pub no_verify_all: bool,
}

impl VerifyFlags {
    /// The per-chunk gate value: default ON, `--no-verify-chunk` turns it off.
    ///
    /// # Errors
    ///
    /// A non-clap construction that sets both flags is refused by the owner.
    #[expect(clippy::result_large_err)]
    pub fn chunk_gate(&self) -> Result<bool, CliError> {
        verify_gate(
            self.verify_chunk,
            self.no_verify_chunk,
            true,
            "verify-chunk",
        )
    }

    /// The market-wide gate value: default OFF, `--verify-all` turns it on.
    ///
    /// # Errors
    ///
    /// A non-clap construction that sets both flags is refused by the owner.
    #[expect(clippy::result_large_err)]
    pub fn all_gate(&self) -> Result<bool, CliError> {
        verify_gate(self.verify_all, self.no_verify_all, false, "verify-all")
    }
}

/// Resolve one mutually-overriding flag pair in its owner: both set is a
/// refusal, never a per-site expression with its own idea of which wins.
#[expect(clippy::result_large_err)]
fn verify_gate(enable: bool, disable: bool, default: bool, name: &str) -> Result<bool, CliError> {
    match (enable, disable) {
        (true, true) => Err(CliError::InvalidArgument(format!(
            "--{name} and --no-{name} are mutually exclusive"
        ))),
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        (false, false) => Ok(default),
    }
}

/// The pool family selector.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FamilyArg {
    /// V3 (`ticks()`/`tickBitmap()`).
    V3,
    /// V4 (`PoolManager` `extsload`).
    V4,
}

/// The `aave` command group.
#[derive(Debug, Subcommand)]
pub enum AaveSub {
    /// Activate an Aave market. Positions for activated markets are included
    /// when running `degenbot aave position update`.
    Activate,
    /// Deactivate an Aave market. Positions for deactivated markets are not
    /// included when running `degenbot aave position update`.
    Deactivate {
        /// Market name to flip (default: Aave Ethereum Market).
        #[arg(
            long = "name",
            value_name = "MARKET",
            default_value = "Aave Ethereum Market"
        )]
        market_name: String,
    },
    /// Print one market's completed-market record: per-table row counts +
    /// digests over the market tables, as the manifest JSON (redirect
    /// stdout to pin it).
    Digest {
        /// Market name to digest (default: the chain's only registered
        /// market).
        #[arg(long = "market-name", value_name = "MARKET")]
        market_name: Option<String>,
        /// A previous completed-market record whose `market.drive` block is
        /// carried into the output verbatim (the drive facts are the
        /// drive's own bookkeeping, not DB state).
        #[arg(long = "drive-manifest", value_name = "PATH")]
        drive_manifest: Option<std::path::PathBuf>,
    },
    /// Follow every active market's continuous branch in the foreground:
    /// classify the stored state, catch up to the finalized baseline when
    /// required, then process every block up to the observed head until
    /// interrupted. `--name` narrows the scope to one market.
    Sync {
        /// Market name to follow; omitted, every active market on the chain
        /// follows.
        #[arg(long = "name", value_name = "MARKET")]
        market_name: Option<String>,
        /// The catch-up chunk width, in blocks.
        #[arg(long = "chunk", value_name = "BLOCKS", default_value_t = DEFAULT_CHUNK_SIZE)]
        chunk_size: u64,
        /// The maximum number of blocks a single `eth_getLogs` request may
        /// span, independent of `--chunk`.
        #[arg(long = "max-block-range", value_name = "BLOCKS", default_value_t = DEFAULT_MAX_BLOCK_RANGE)]
        max_block_range: u64,
        /// Capture a checkpoint every this many blocks.
        #[arg(
            long = "checkpoint-cadence",
            value_name = "BLOCKS",
            default_value_t = DEFAULT_CHECKPOINT_CADENCE
        )]
        checkpoint_cadence: u64,
        /// The most unfinalized blocks one candidate block may leave above the
        /// observed finalized watermark. A candidate that would cross it pauses
        /// the run instead of starting.
        #[arg(
            long = "max-unfinalized-blocks",
            value_name = "BLOCKS",
            default_value_t = DEFAULT_MAX_UNFINALIZED_BLOCKS
        )]
        max_unfinalized_blocks: u64,
        /// The most recovery-evidence storage, in bytes, one market may retain.
        /// A candidate whose projected post-reaper evidence would cross it rolls
        /// back whole and pauses the run.
        #[arg(
            long = "max-evidence-bytes",
            value_name = "BYTES",
            default_value_t = DEFAULT_MAX_EVIDENCE_BYTES
        )]
        max_evidence_bytes: u64,
        /// The pre-commit verification gates.
        #[command(flatten)]
        verify: VerifyFlags,
        /// Block interval for the `--verify-all` gate. Ignored unless
        /// `--verify-all` is set.
        #[arg(
            long = "verify-all-interval",
            value_name = "BLOCKS",
            default_value_t = DEFAULT_VERIFY_ALL_INTERVAL,
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        verify_all_interval: u64,
        /// Keep the console quiet for the whole run: no per-block status lines
        /// and no progress bar. The run's final report still renders.
        #[arg(long = "silent", action = ArgAction::SetTrue)]
        silent: bool,
    },
    /// Update positions for active Aave markets: a bounded catch-up to the
    /// target (default: the head observed at run start), then a clean stop.
    Update {
        /// Market name to update; omitted, every active market on the chain
        /// updates.
        #[arg(long = "name", value_name = "MARKET")]
        market_name: Option<String>,
        /// The maximum number of blocks to process before committing changes to
        /// the database.
        #[arg(long = "chunk", value_name = "BLOCKS", default_value_t = DEFAULT_CHUNK_SIZE)]
        chunk_size: u64,
        /// The maximum number of blocks a single `eth_getLogs` request may
        /// span, independent of `--chunk`. Lower it for RPC providers that
        /// cap the `eth_getLogs` block range (e.g. dRPC's free plan).
        #[arg(long = "max-block-range", value_name = "BLOCKS", default_value_t = DEFAULT_MAX_BLOCK_RANGE)]
        max_block_range: u64,
        /// The last block in the update range. Must be a valid block
        /// identifier: 'earliest', 'finalized', 'safe', 'latest', 'pending'.
        /// An identifier can be given with an optional offset, e.g. 'latest:-64'
        /// stops 64 blocks before the chain tip, 'safe:128' stops 128 blocks
        /// after the last 'safe' block. Omitted, the target is the chain's
        /// observed finalized block: the lower of the run's observed tip and its
        /// finalized block, with no reorg-horizon term.
        #[arg(long = "to-block", value_name = "BLOCK")]
        to_block: Option<String>,
        /// The pre-commit verification gates.
        #[command(flatten)]
        verify: VerifyFlags,
        /// Block interval for the `--verify-all` full-verification gate. A chunk
        /// that crosses or lands-on a multiple of this interval triggers a
        /// pre-commit market-wide verify. Ignored unless `--verify-all` is set.
        #[arg(
            long = "verify-all-interval",
            value_name = "BLOCKS",
            default_value_t = DEFAULT_VERIFY_ALL_INTERVAL,
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        verify_all_interval: u64,
        /// Stop processing after the first chunk.
        #[arg(long = "one-chunk", action = ArgAction::SetTrue)]
        stop_after_one_chunk: bool,
        /// Preview changes without committing to the database.
        #[arg(long = "dry-run", action = ArgAction::SetTrue)]
        dry_run: bool,
        /// Create a database backup after the completion verification runs
        /// (once per market, at the end of the run).
        #[arg(long = "backup", action = ArgAction::SetTrue, overrides_with = "no_backup")]
        backup: bool,
        /// Disable the completion backup.
        #[arg(long = "no-backup", action = ArgAction::SetTrue, overrides_with = "backup")]
        no_backup: bool,
        /// Keep the console quiet for the whole run: no per-market status lines
        /// and no progress bar. The run's final report still renders.
        #[arg(long = "silent", action = ArgAction::SetTrue)]
        silent: bool,
    },
    /// Reset one market: purge its populated state, then re-run the cold-boot
    /// update a fresh empty database takes for it.
    Reset {
        /// Market name to reset (default: Aave Ethereum Market).
        #[arg(
            long = "name",
            value_name = "MARKET",
            default_value = "Aave Ethereum Market"
        )]
        market_name: String,
        /// Preview the purge's per-relation counts without deleting anything.
        #[arg(long = "dry-run", action = ArgAction::SetTrue)]
        dry_run: bool,
    },
    /// Verify a market's committed positions against on-chain truth (read-only).
    Verify {
        /// Market name to verify (default: Aave Ethereum Market).
        #[arg(
            long = "market-name",
            value_name = "NAME",
            default_value = "Aave Ethereum Market"
        )]
        market_name: String,
        /// The block number to read on-chain truth at (default: the market's
        /// committed cursor).
        #[arg(long = "block", value_name = "BLOCK")]
        block: Option<u64>,
    },
    /// Position commands.
    Position {
        /// The position command.
        #[command(subcommand)]
        command: AavePositionSub,
    },
}

/// The `aave position` command group.
#[derive(Debug, Subcommand)]
pub enum AavePositionSub {
    /// Display current Aave positions for a user.
    Show {
        /// The user address.
        #[arg(value_name = "ADDRESS")]
        address: String,
        /// Market name to query (default: Aave Ethereum Market).
        #[arg(
            long = "market",
            value_name = "MARKET",
            default_value = "Aave Ethereum Market"
        )]
        market: String,
    },
}

/// The `fleet` command group.
#[derive(Debug, Subcommand)]
pub enum FleetSub {
    /// Inspect or re-tune the live cordon posture thresholds.
    Posture {
        /// The posture command.
        #[command(subcommand)]
        command: FleetPostureSub,
    },
}

/// The `fleet posture` command group.
#[derive(Debug, Subcommand)]
pub enum FleetPostureSub {
    /// Show the LIVE cordon posture: thresholds + Nominal|Cordoned.
    Show {
        #[arg(
            long,
            value_name = "PATH",
            help = "Unix domain socket path of the running bot's OperatorServer."
        )]
        socket: Option<String>,
    },
    /// Re-tune the LIVE cordon thresholds (a partial patch).
    Set {
        #[arg(
            long,
            value_name = "PATH",
            help = "Unix domain socket path of the running bot's OperatorServer."
        )]
        socket: Option<String>,
        /// Throttle events within the enter window that cordon the fleet.
        #[arg(long = "cordon-enter-events", value_name = "COUNT")]
        cordon_enter_events: Option<u64>,
        /// Throttled-time duty percent over the duty window that cordons the
        /// fleet.
        #[arg(long = "cordon-duty-percent", value_name = "PERCENT")]
        cordon_duty_percent: Option<f64>,
        /// Rolling window (ms) for the throttle-event burst enter trigger.
        #[arg(long = "cordon-enter-window-ms", value_name = "MS")]
        cordon_enter_window_ms: Option<u64>,
        /// Trailing window (ms) over which throttled-time duty is evaluated.
        #[arg(long = "cordon-duty-window-ms", value_name = "MS")]
        cordon_duty_window_ms: Option<u64>,
        /// Clean-window hysteresis (ms) required before cordon exits.
        #[arg(long = "cordon-exit-clean-ms", value_name = "MS")]
        cordon_exit_clean_ms: Option<u64>,
        #[arg(
            long = "cordon-sim-intake-floor",
            value_name = "COUNT|null",
            help = "SimDriver new-lease cap while cordoned. The literal null restores half the slot cap."
        )]
        cordon_sim_intake_floor: Option<String>,
    },
}

/// The `path` command group.
#[derive(Debug, Subcommand)]
pub enum PathSub {
    /// Add ONE specific path to the live bot mid-run.
    Add {
        #[arg(
            long,
            value_name = "PATH",
            help = "Unix domain socket path of the running bot's OperatorServer."
        )]
        socket: Option<String>,
        /// A path hop as FAMILY:ADDRESS, or V4:ADDRESS:HASH (pool id). Repeat
        /// for each hop, in path order.
        #[arg(long = "hop", value_name = "HOP", required = true)]
        hops: Vec<String>,
        /// Applied to every hop when set: 'zfo' (zero-for-one, True for each
        /// hop) or 'ozf' (one-for-zero, False for each hop). Omit to let the bot
        /// auto-resolve directions.
        #[arg(long = "direction", value_enum)]
        direction: Option<DirectionArg>,
    },
    /// Trigger a bounded on-demand discovery sweep on the live bot.
    Discover {
        #[arg(
            long,
            value_name = "PATH",
            help = "Unix domain socket path of the running bot's OperatorServer."
        )]
        socket: Option<String>,
        /// Maximum number of paths to process in this discovery sweep.
        #[arg(long = "bound", value_name = "COUNT")]
        bound: Option<u64>,
    },
}

/// The `--direction` choice on `path add`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DirectionArg {
    /// Zero-for-one.
    Zfo,
    /// One-for-zero.
    Ozf,
}

/// The `strategy` command group (ADR-055 facets): the strategy activation
/// and parameter surface over the typed config.
#[derive(Debug, Subcommand)]
pub enum StrategySub {
    /// List the declared strategy facets.
    List,
    /// Show one strategy facet: declared keys, activation, and the settled
    /// endpoint posture.
    Show {
        /// The facet to show.
        #[arg(value_enum)]
        facet: FacetArg,
    },
    /// Activate a strategy and settle its endpoint posture. Exactly one of
    /// `--endpoints` / `--endpoints-default` unless the facet already carries
    /// a settled choice.
    Activate {
        /// The facet to activate.
        #[arg(value_enum)]
        facet: FacetArg,
        /// The explicit endpoint set (comma-separated URLs).
        #[arg(
            long = "endpoints",
            value_name = "URLS",
            conflicts_with = "endpoints_default"
        )]
        endpoints: Option<String>,
        /// Adopt the documented default endpoint set.
        #[arg(long = "endpoints-default")]
        endpoints_default: bool,
    },
    /// Deactivate a strategy (its recorded endpoint choice is kept).
    Deactivate {
        /// The facet to deactivate.
        #[arg(value_enum)]
        facet: FacetArg,
    },
    /// Set one declared facet key.
    Set {
        /// The facet to mutate.
        #[arg(value_enum)]
        facet: FacetArg,
        /// The config key name.
        key: String,
        /// The raw value.
        value: String,
    },
    /// Drop one key's override so the declared default applies again
    /// ("set the default if you have no preference").
    Default {
        /// The facet to mutate.
        #[arg(value_enum)]
        facet: FacetArg,
        /// The config key name.
        key: String,
    },
}

/// The `config` command group: the read-only view of the operator file.
#[derive(Debug, Subcommand)]
pub enum ConfigSub {
    /// Show the driver-domain values: the file's own with no flag, or every
    /// layer's winning value (with its source) under `--resolved`.
    Show {
        /// Render each value with the layer that supplied it.
        #[arg(long)]
        resolved: bool,
    },
    /// Print the config file the mutating arms read and write.
    Path,
    /// Print one resolved driver-domain value and the layer that supplied it.
    Get {
        /// The dotted key or `table.entry` path (e.g. `nodes.http.1`).
        key: String,
    },
    /// Write one declared key or `str_map` entry through the config writer.
    Set {
        /// The dotted key or `table.entry` path.
        key: String,
        /// The raw value.
        value: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        force: bool,
    },
    /// Remove one key or `str_map` entry override so the default applies.
    Unset {
        /// The dotted key or `table.entry` path.
        key: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        force: bool,
    },
}

/// The strategy facet selector.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FacetArg {
    /// The settled-block strategy.
    Settlement,
    /// The MEVBlocker-ecosystem pending-transaction strategy.
    #[value(name = "mevblocker_backrun")]
    MevblockerBackrun,
    /// The public-mempool pending-transaction strategy.
    #[value(name = "txpool_backrun")]
    TxpoolBackrun,
}

/// One `--node` occurrence: the endpoint, plus the transport its own value
/// classified as (ADR-062 D6). clap carries the classification so a value no
/// transport can serve is a usage error at parse time, not a later refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeArg {
    /// The endpoint verbatim.
    pub uri: String,
    /// The transport the value serves.
    pub transport: NodeTransport,
}

/// Classify one `--node` value into its transport.
///
/// # Errors
///
/// A usage message naming the three accepted forms, which clap renders as an
/// invalid-value error (exit 2).
fn parse_node(raw: &str) -> Result<NodeArg, String> {
    let Some(transport) = NodeTransport::classify(raw) else {
        let forms = [
            "http:// or https:// URL (requests)",
            "ws:// or wss:// URL (requests and feeds)",
            "ipc:// URL or absolute socket path (requests and feeds)",
        ];
        return Err(format!(
            "{raw:?} names no node transport; accepted forms: {}",
            forms.join("; ")
        ));
    };
    Ok(NodeArg {
        uri: raw.to_string(),
        transport,
    })
}

/// The [`CliContext`] the argv overrides describe (ADR-051 D8).
#[must_use]
pub fn context<'a>(cli: &Cli, env: &'a dyn EnvVars) -> CliContext<'a> {
    let mut ctx = CliContext::new(env);
    if let Some(database) = &cli.database {
        ctx = ctx.with_database(database.clone());
    }
    if let Some(chain_id) = &cli.chain_id {
        ctx = ctx.with_chain_id(chain_id.clone());
    }
    for node in &cli.node {
        ctx = ctx.with_node(node.uri.clone(), node.transport);
    }
    if let Some(config) = &cli.config {
        ctx = ctx.with_config(config.clone());
    }
    ctx
}

/// The console surfaces this invocation asked for.
///
/// `pool update --silent` and `aave sync|update --silent` select the silent
/// surface. A surface is rendering, and rendering is the façade's (ADR-051
/// D1/D2), so the flag is read here — before `boot` installs the painter the
/// run's own events are reported through.
#[must_use]
pub fn console_surfaces(cli: &Cli) -> Surfaces {
    match &cli.command {
        Some(
            Commands::Pool {
                command: PoolSub::Update { silent: true, .. },
            }
            | Commands::Aave {
                command: AaveSub::Sync { silent: true, .. } | AaveSub::Update { silent: true, .. },
            },
        ) => Surfaces::Silent,
        _ => Surfaces::Status,
    }
}

/// Map argv into a [`Command`], reading the driver-domain env through the real
/// process environment.
///
/// # Errors
///
/// [`CliError`] when an arm needs a driver-domain value no layer supplied, or a
/// malformed `--chain-id` / `cordon_sim_intake_floor`.
#[expect(clippy::result_large_err)]
pub fn resolve(cli: &Cli) -> Result<Command, CliError> {
    resolve_with_env(cli, &ProcessEnv)
}

/// Map argv into a [`Command`] over an injectable env seam (tests never mutate
/// the process environment).
///
/// # Errors
///
/// As [`resolve`].
///
/// # Panics
///
/// Never: a missing subcommand is a typed [`CliError::InvalidArgument`].
#[expect(clippy::result_large_err)]
pub fn resolve_with_env(cli: &Cli, env: &dyn EnvVars) -> Result<Command, CliError> {
    let ctx = context(cli, env);
    let Some(command) = &cli.command else {
        return Err(CliError::InvalidArgument(
            "a subcommand is required".to_string(),
        ));
    };
    match command {
        Commands::Database { command } => Ok(Command::Database(database(command)?)),
        Commands::Exchange { command } => Ok(Command::Exchange(exchange(command))),
        Commands::Pool { command } => Ok(Command::Pool(pool(command)?)),
        Commands::Aave { command } => Ok(Command::Aave(aave(command, cli, &ctx)?)),
        Commands::Fleet { command } => Ok(Command::Fleet(fleet(command)?)),
        Commands::Path { command } => Ok(Command::Path(path(command))),
        Commands::Strategy { command } => Ok(Command::Strategy(strategy(command))),
        Commands::Config { command } => Ok(Command::Config(config(command))),
    }
}

/// Print clap's own usage block for the no-subcommand-but-args case.
pub fn write_missing_subcommand_error() {
    let mut command = Cli::command();
    let usage = command.render_usage().to_string();
    let _ = writeln!(
        std::io::stderr().lock(),
        "error: a subcommand is required\n\n{usage}"
    );
}

#[expect(clippy::result_large_err)]
fn database(command: &DatabaseSub) -> Result<DatabaseCommand, CliError> {
    match command {
        DatabaseSub::Backup => Ok(DatabaseCommand::Backup),
        DatabaseSub::Reset { force } => Ok(DatabaseCommand::Reset { force: *force }),
        DatabaseSub::Upgrade { force } => Ok(DatabaseCommand::Upgrade { force: *force }),
        DatabaseSub::Compact => Ok(DatabaseCommand::Compact),
        DatabaseSub::Cutover { dry_run, force } => Ok(DatabaseCommand::Cutover {
            dry_run: *dry_run,
            force: *force,
        }),
        DatabaseSub::Heal { dry_run, force } => Ok(DatabaseCommand::Heal {
            dry_run: *dry_run,
            force: *force,
        }),
        DatabaseSub::MigratePoolSync {
            exchange,
            target,
            resnapshot_unit,
            dry_run,
            force,
        } => Ok(DatabaseCommand::MigratePoolSync {
            exchange: *exchange,
            target: *target,
            resnapshot_unit: *resnapshot_unit,
            dry_run: *dry_run,
            force: *force,
        }),
        DatabaseSub::Inspect => Ok(DatabaseCommand::Inspect),
        DatabaseSub::Status { json } => Ok(DatabaseCommand::Status { json: *json }),
        DatabaseSub::ClearUpdater { projection, reason } => Ok(DatabaseCommand::ClearUpdater {
            projection: projection.clone(),
            reason: reason.clone(),
        }),
        DatabaseSub::Restore {
            recover,
            source,
            destination,
            expect_sha256,
            expect_schema_version,
            row_probe,
            previous_binary,
            force,
            json,
        } => {
            if let Some(recover_path) = recover {
                if source.is_some()
                    || destination.is_some()
                    || expect_sha256.is_some()
                    || expect_schema_version.is_some()
                    || !row_probe.is_empty()
                    || previous_binary.is_some()
                {
                    return Err(CliError::InvalidArgument(
                        "database restore --recover is recovery-only and cannot be combined with \
                         normal restore flags (--source/--destination/--expect-sha256/\
                         --expect-schema-version/--row-probe/--previous-binary)"
                            .to_string(),
                    ));
                }
                Ok(DatabaseCommand::Recover {
                    destination: recover_path.clone(),
                    json: *json,
                })
            } else {
                Ok(DatabaseCommand::Restore {
                    source: source.clone(),
                    destination: destination.clone(),
                    expect_sha256: expect_sha256.clone(),
                    expect_schema_version: *expect_schema_version,
                    row_probes: row_probe.clone(),
                    previous_binary: previous_binary.clone(),
                    force: *force,
                    json: *json,
                })
            }
        }
    }
}

fn exchange(command: &ExchangeSub) -> ExchangeCommand {
    match command {
        ExchangeSub::Activate { chain, name } => ExchangeCommand::Activate {
            chain: chain.clone(),
            name: name.clone(),
        },
        ExchangeSub::Deactivate { chain, name } => ExchangeCommand::Deactivate {
            chain: chain.clone(),
            name: name.clone(),
        },
        ExchangeSub::List { chain } => ExchangeCommand::List {
            chain: chain.clone(),
        },
    }
}

#[expect(clippy::result_large_err, clippy::unnecessary_wraps)]
fn pool(command: &PoolSub) -> Result<PoolCommand, CliError> {
    match command {
        PoolSub::Update {
            follow,
            to_block,
            silent: _,
        } => Ok(PoolCommand::Update {
            follow: *follow,
            to_block: to_block.clone(),
        }),
        PoolSub::Reset {
            chain,
            name,
            dry_run,
        } => Ok(PoolCommand::Reset {
            chain: chain.clone(),
            name: name.clone(),
            dry_run: *dry_run,
        }),
        PoolSub::Status { chain, name, json } => Ok(PoolCommand::Status {
            chain: chain.clone(),
            name: name.clone(),
            json: *json,
        }),
        PoolSub::AdoptLegacy {
            chain,
            name,
            legacy_db,
            anchor_block,
            anchor_hash,
            rpc_url,
            resnapshot_unresolved,
            dry_run,
            force,
        } => Ok(PoolCommand::AdoptLegacy {
            chain: chain.clone(),
            name: name.clone(),
            legacy_db: legacy_db.clone(),
            anchor_block: *anchor_block,
            anchor_hash: anchor_hash.clone(),
            rpc_url: rpc_url.clone(),
            resnapshot_unresolved: *resnapshot_unresolved,
            dry_run: *dry_run,
            force: *force,
        }),
        PoolSub::Verify {
            rpc_url,
            pool_chain_id,
            block_number,
            pool,
            family,
            pool_manager,
        } => Ok(PoolCommand::Verify {
            rpc_url: rpc_url.clone(),
            chain_id: *pool_chain_id,
            block_number: *block_number,
            pool: pool.clone(),
            family: match family {
                FamilyArg::V3 => PoolFamily::V3,
                FamilyArg::V4 => PoolFamily::V4,
            },
            pool_manager: pool_manager.clone(),
        }),
    }
}

#[expect(clippy::result_large_err)]
fn aave(command: &AaveSub, cli: &Cli, ctx: &CliContext<'_>) -> Result<AaveCommand, CliError> {
    match command {
        AaveSub::Activate => Ok(AaveCommand::Activate {
            chain_id: chain_or_default(cli, ctx, 1)?,
        }),
        AaveSub::Deactivate { market_name } => Ok(AaveCommand::Deactivate {
            chain_id: chain_or_default(cli, ctx, 1)?,
            market_name: market_name.clone(),
        }),
        AaveSub::Digest {
            market_name,
            drive_manifest,
        } => Ok(AaveCommand::Digest {
            chain_id: chain_or_default(cli, ctx, 1)?,
            market_name: market_name.clone(),
            drive_manifest: drive_manifest.clone(),
        }),
        AaveSub::Sync {
            market_name,
            chunk_size,
            max_block_range,
            checkpoint_cadence,
            max_unfinalized_blocks,
            max_evidence_bytes,
            verify,
            verify_all_interval,
            ..
        } => Ok(AaveCommand::Sync {
            chain_id: chain_or_default(cli, ctx, 1)?,
            market_name: market_name.clone(),
            chunk_size: *chunk_size,
            max_block_range: *max_block_range,
            checkpoint_cadence: *checkpoint_cadence,
            max_unfinalized_blocks: *max_unfinalized_blocks,
            max_evidence_bytes: *max_evidence_bytes,
            verify_chunk: verify.chunk_gate()?,
            verify_all: verify.all_gate()?,
            verify_all_interval: *verify_all_interval,
        }),
        AaveSub::Update {
            market_name,
            chunk_size,
            max_block_range,
            to_block,
            verify,
            verify_all_interval,
            stop_after_one_chunk,
            dry_run,
            backup,
            no_backup,
            ..
        } => Ok(AaveCommand::Update {
            chain_id: chain_or_default(cli, ctx, 1)?,
            market_name: market_name.clone(),
            chunk_size: *chunk_size,
            max_block_range: *max_block_range,
            to_block: to_block.clone(),
            verify_chunk: verify.chunk_gate()?,
            verify_all: verify.all_gate()?,
            verify_all_interval: *verify_all_interval,
            stop_after_one_chunk: *stop_after_one_chunk,
            dry_run: *dry_run,
            enable_backup: verify_gate(*backup, *no_backup, false, "backup")?,
        }),
        AaveSub::Reset {
            market_name,
            dry_run,
        } => Ok(AaveCommand::Reset {
            chain_id: chain_or_default(cli, ctx, 1)?,
            market_name: Some(market_name.clone()),
            dry_run: *dry_run,
        }),
        AaveSub::Verify { market_name, block } => Ok(AaveCommand::Verify {
            chain_id: chain_or_default(cli, ctx, 1)?,
            market_name: market_name.clone(),
            block_number: *block,
        }),
        AaveSub::Position { command } => match command {
            AavePositionSub::Show { address, market } => Ok(AaveCommand::PositionShow {
                address: address.clone(),
                market: market.clone(),
                chain_id: chain_or_default(cli, ctx, 1)?,
            }),
        },
    }
}

#[expect(clippy::result_large_err)]
fn fleet(command: &FleetSub) -> Result<FleetCommand, CliError> {
    match command {
        FleetSub::Posture { command } => match command {
            FleetPostureSub::Show { socket } => Ok(FleetCommand::PostureShow {
                socket: socket.clone(),
            }),
            FleetPostureSub::Set {
                socket,
                cordon_enter_events,
                cordon_duty_percent,
                cordon_enter_window_ms,
                cordon_duty_window_ms,
                cordon_exit_clean_ms,
                cordon_sim_intake_floor,
            } => {
                let mut patch = Vec::new();
                if let Some(value) = cordon_enter_events {
                    patch.push(PosturePatchEntry::int("cordon_enter_events", *value));
                }
                if let Some(value) = cordon_duty_percent {
                    patch.push(PosturePatchEntry::float("cordon_duty_percent", *value));
                }
                if let Some(value) = cordon_enter_window_ms {
                    patch.push(PosturePatchEntry::int("cordon_enter_window_ms", *value));
                }
                if let Some(value) = cordon_duty_window_ms {
                    patch.push(PosturePatchEntry::int("cordon_duty_window_ms", *value));
                }
                if let Some(value) = cordon_exit_clean_ms {
                    patch.push(PosturePatchEntry::int("cordon_exit_clean_ms", *value));
                }
                if let Some(value) = cordon_sim_intake_floor {
                    patch.push(PosturePatchEntry::new(
                        "cordon_sim_intake_floor",
                        degenbot_cli_core::parse_sim_intake_floor(value)?,
                    ));
                }
                Ok(FleetCommand::PostureSet {
                    socket: socket.clone(),
                    patch,
                })
            }
        },
    }
}

fn path(command: &PathSub) -> PathCommand {
    match command {
        PathSub::Add {
            socket,
            hops,
            direction,
        } => PathCommand::Add {
            socket: socket.clone(),
            hops: hops.clone(),
            direction: direction.map(|direction| match direction {
                DirectionArg::Zfo => PathDirection::Zfo,
                DirectionArg::Ozf => PathDirection::Ozf,
            }),
        },
        PathSub::Discover { socket, bound } => PathCommand::Discover {
            socket: socket.clone(),
            bound: *bound,
        },
    }
}

fn strategy(command: &StrategySub) -> StrategyCommand {
    match command {
        StrategySub::List => StrategyCommand::List,
        StrategySub::Show { facet } => StrategyCommand::Show {
            facet: facet_of(*facet),
        },
        StrategySub::Activate {
            facet,
            endpoints,
            endpoints_default,
        } => StrategyCommand::Activate {
            facet: facet_of(*facet),
            endpoints: endpoints.clone(),
            endpoints_default: *endpoints_default,
        },
        StrategySub::Deactivate { facet } => StrategyCommand::Deactivate {
            facet: facet_of(*facet),
        },
        StrategySub::Set { facet, key, value } => StrategyCommand::Set {
            facet: facet_of(*facet),
            key: key.clone(),
            value: value.clone(),
        },
        StrategySub::Default { facet, key } => StrategyCommand::Default {
            facet: facet_of(*facet),
            key: key.clone(),
        },
    }
}

fn config(command: &ConfigSub) -> ConfigCommand {
    match command {
        ConfigSub::Show { resolved } => ConfigCommand::Show {
            resolved: *resolved,
        },
        ConfigSub::Path => ConfigCommand::Path,
        ConfigSub::Get { key } => ConfigCommand::Get { key: key.clone() },
        ConfigSub::Set { key, value, force } => ConfigCommand::Set {
            key: key.clone(),
            value: value.clone(),
            force: *force,
        },
        ConfigSub::Unset { key, force } => ConfigCommand::Unset {
            key: key.clone(),
            force: *force,
        },
    }
}

fn facet_of(arg: FacetArg) -> StrategyFacet {
    match arg {
        FacetArg::Settlement => StrategyFacet::Settlement,
        FacetArg::MevblockerBackrun => StrategyFacet::MevblockerBackrun,
        FacetArg::TxpoolBackrun => StrategyFacet::TxpoolBackrun,
    }
}

/// The session chain id for the aave arms, which carry Python's Ethereum
/// default when NO chain layer named a value. A layer that IS present and
/// malformed stays an error.
#[expect(clippy::result_large_err)]
fn chain_or_default(cli: &Cli, ctx: &CliContext<'_>, default: u64) -> Result<u64, CliError> {
    let cli_layer = cli
        .chain_id
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let env_layer = ctx
        .env()
        .get(DEFAULT_CHAIN_ID_ENV)
        .is_some_and(|value| !value.is_empty());
    // The loaded config knows every layer, so the operator file's
    // `session.chain_id` counts exactly like the two argument/env layers.
    let file_layer = ctx.loaded_config()?.config.session.chain_id.is_some();
    if cli_layer || env_layer || file_layer {
        return Ok(ctx.chain_id()?.value);
    }
    Ok(default)
}

#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn migrate_pool_sync_requires_target() {
        assert!(
            Cli::try_parse_from([
                "degenbot",
                "database",
                "migrate-pool-sync",
                "--exchange",
                "17"
            ])
            .is_err(),
            "a migration without a target has no completion condition"
        );
    }

    #[expect(clippy::result_large_err)]
    fn mapped_pool(args: &[&str]) -> Result<PoolCommand, CliError> {
        let cli = Cli::try_parse_from(args).expect("the argv parses");
        let Some(Commands::Pool { command }) = &cli.command else {
            panic!("expected a pool command");
        };
        pool(command)
    }

    #[test]
    fn verify_flags_refuse_a_both_set_contradiction() {
        let contradictory = VerifyFlags {
            verify_chunk: true,
            no_verify_chunk: true,
            verify_all: true,
            no_verify_all: true,
        };
        assert!(contradictory.chunk_gate().is_err());
        assert!(contradictory.all_gate().is_err());

        let chunk_off = VerifyFlags {
            verify_chunk: false,
            no_verify_chunk: true,
            verify_all: false,
            no_verify_all: false,
        };
        assert!(!chunk_off.chunk_gate().expect("one flag is decisive"));
        assert!(!chunk_off.all_gate().expect("default off"));

        let chunk_default = VerifyFlags {
            verify_chunk: false,
            no_verify_chunk: false,
            verify_all: false,
            no_verify_all: false,
        };
        assert!(
            chunk_default.chunk_gate().expect("default on"),
            "the per-chunk gate defaults ON"
        );
        assert!(
            super::verify_gate(true, true, false, "backup").is_err(),
            "the backup pair refuses a both-set contradiction through the same owner"
        );
    }

    #[test]
    fn pool_update_defaults_to_the_coordinator_arm() {
        let mapped = mapped_pool(&["degenbot", "pool", "update"]).expect("the default maps");
        assert!(
            matches!(mapped, PoolCommand::Update { .. }),
            "the default maps to the coordinator update: {mapped:?}"
        );
    }
}
