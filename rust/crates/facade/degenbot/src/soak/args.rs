//! The soak binary's argv surface.
//!
//! One clap declaration for the on-demand harness executable, behind the same
//! `soak` feature that compiles the driver: the default, publishable consumer
//! tree carries no argv library, so this is ADR-051's narrow exception — a
//! soak-gated harness binary's own arguments, not a second operator console.
//!
//! The binary reads NO environment: the justfile's `scripts/concurrent-soak.sh`
//! resolves the capture (and `DEGENBOT_SOAK_DATABASE`) and passes it here, so
//! there is no env allowlist to widen and no command-wide self-override. A
//! normal run therefore REQUIRES `--database`; `--help` never does, and an
//! unknown, duplicated, or malformed flag is clap's error before any work
//! starts.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

use super::SoakConfig;

/// Where the soak's working copy, trace, backups, and report live when the
/// caller names no `--work-dir`: the recipe runs from the repository root.
pub const DEFAULT_WORK_DIR: &str = "rust/target/concurrent-soak";

/// The block window an engine child drives above its copy's stored cursor when
/// the parent names none.
pub const DEFAULT_CHILD_BLOCKS: u64 = 96;

/// What one invocation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Role {
    /// A normal soak run: copy the capture, drive every phase, report.
    Soak,
    /// The SIGKILL phase's updater process: a real engine run over the copy the
    /// parent kills, re-executed from the same binary.
    EngineChild,
}

/// The soak binary's whole argv surface.
#[derive(Debug, Parser)]
#[command(
    name = "concurrent_soak",
    about = "The concurrent continuous-sync acceptance soak (M2.6c).",
    long_about = "Drives the REAL continuous Aave runner and the real run_frame work-admission path concurrently over a production capture's copy, injects the seeded fault schedule through the runner's observation and provider adapters, and renders one verdict table. Never a gate: on-demand only.",
    disable_help_subcommand = true
)]
pub struct Args {
    /// The role this invocation plays (the SIGKILL phase re-executes the binary
    /// as its updater child).
    #[arg(long, value_enum, default_value_t = Role::Soak)]
    pub role: Role,
    /// The v13 production capture to copy and drive (read-only; required).
    #[arg(long)]
    pub database: PathBuf,
    /// Where the copy, trace, backups, and report live.
    #[arg(long)]
    pub work_dir: Option<PathBuf>,
    /// The fault schedule's seed.
    #[arg(long)]
    pub seed: Option<u64>,
    /// The scripted block window above the capture's stored cursor.
    #[arg(long)]
    pub blocks: Option<u64>,
    /// The wall-clock ceiling of the whole run, in seconds.
    #[arg(long)]
    pub max_seconds: Option<u64>,
    /// The sustained concurrent-traffic window, in seconds.
    #[arg(long)]
    pub soak_seconds: Option<u64>,
    /// The declared WAL bound the resource verdict judges, in bytes.
    #[arg(long)]
    pub wal_cap_bytes: Option<u64>,
    /// The declared whole-database growth bound the resource verdict judges, in
    /// bytes.
    #[arg(long)]
    pub growth_cap_bytes: Option<u64>,
    /// Where the machine-readable report is also written.
    #[arg(long)]
    pub report: Option<PathBuf>,
    /// (engine child) The readiness marker the parent waits for before killing.
    #[arg(long)]
    pub ready: Option<PathBuf>,
    /// (engine child) Fork the scripted branch at this height.
    #[arg(long)]
    pub reorg_from: Option<u64>,
}

/// Why a parsed invocation is still not runnable: the flags clap cannot judge
/// without knowing the role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgsError {
    /// An engine child was requested with no readiness marker to arm.
    MissingReady,
}

impl std::fmt::Display for ArgsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingReady => formatter.write_str(
                "usage: --role engine-child requires --ready <PATH> (the marker the parent waits for)",
            ),
        }
    }
}

impl std::error::Error for ArgsError {}

/// The engine-child invocation: the copy, the window it drives, the marker it
/// arms, and the optional fork its scripted branch states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildConfig {
    /// The copy the child drives.
    pub database: PathBuf,
    /// The block window above the copy's stored cursor.
    pub blocks: u64,
    /// The readiness marker written once the child's run is following.
    pub ready: PathBuf,
    /// The height the scripted branch forks at, when the parent asks for a
    /// reorg child.
    pub reorg_from: Option<u64>,
}

impl Args {
    /// The soak configuration these arguments state: the standard configuration
    /// over the named capture, with every explicit flag applied.
    #[must_use]
    pub fn into_config(self) -> SoakConfig {
        let work_dir = self
            .work_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_WORK_DIR));
        let mut config = SoakConfig::standard(self.database, work_dir);
        if let Some(seed) = self.seed {
            config.seed = seed;
        }
        if let Some(blocks) = self.blocks {
            config.blocks = blocks;
        }
        if let Some(seconds) = self.max_seconds {
            config.max_seconds = seconds;
        }
        if let Some(seconds) = self.soak_seconds {
            config.soak_seconds = seconds;
        }
        if let Some(bytes) = self.wal_cap_bytes {
            config.wal_cap_bytes = bytes;
        }
        if let Some(bytes) = self.growth_cap_bytes {
            config.growth_cap_bytes = bytes;
        }
        config.report = self.report;
        config
    }

    /// The engine-child invocation these arguments state.
    ///
    /// # Errors
    ///
    /// [`ArgsError::MissingReady`] when the child's readiness marker is absent.
    pub fn into_child(self) -> Result<ChildConfig, ArgsError> {
        let ready = self.ready.ok_or(ArgsError::MissingReady)?;
        Ok(ChildConfig {
            database: self.database,
            blocks: self.blocks.unwrap_or(DEFAULT_CHILD_BLOCKS),
            ready,
            reorg_from: self.reorg_from,
        })
    }
}
