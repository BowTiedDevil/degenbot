//! The `Bot` snapshot + pump-lifecycle + block-stream cluster (ADR-006 D4).
//!
//! The held-read snapshot open ([`Bot::load_snapshot_from_db_path`]), the driver
//! connect/run/close wrappers, and the once-only block-stream hand-off. The `PyO3`
//! shell keeps only arg parsing + `PyErr` mapping for this surface; the typed
//! errors are re-exported from `bot.rs` so the shell's import paths hold.

use degenbot_db::held_read::HeldRead;
use degenbot_db::read_session::Observe;

use crate::arb_engine::{
    ConnectRefusal, Connected, ConsumerClaim, DriverError, EngineDriver, TeardownReport,
};
use crate::bot_core::bot::Bot;
use crate::bot_core::registration_ledger::RefusalKind;

/// Error from [`Bot::load_snapshot_from_db_path`]: the DB-open failure
/// (`Open`) is distinguishable from the snapshot-load failure (`Load`) so the
/// `PyO3` shell can preserve its two historical error surfaces byte-identically
/// (the DB `ValueError` convention and the `load_snapshot_from_db failed:`
/// `RuntimeError`).
#[derive(Debug)]
pub enum SnapshotOpenError {
    /// The held read could not open (connection/PRAGMA/schema/maintenance).
    Open(degenbot_db::DbError),
    /// The seed-block read inside the held read failed — the one
    /// [`RefusalKind::SnapshotLoadFailed`] refusal.
    Load(RefusalKind),
}

impl Bot {
    /// The snapshot seed block `S` (`None` = the cold-start path). The read
    /// the `PyO3` `snapshot_seed_block` getter routes through.
    #[must_use]
    pub fn snapshot_seed_block(&self) -> Option<u64> {
        self.state_arc()
            .read_at(degenbot_substrate::state_lock::LockSite::Orchestrator)
            .snapshot_seed_block()
    }

    /// Open the held read over `db_path` + load its seed block in one call —
    /// the `PyO3` shell's `load_snapshot_from_db` path.
    ///
    /// The core opens a [`HeldRead`]: one read-only connection with a held
    /// deferred read transaction, plus the database's shared maintenance
    /// participation, both alive for the returned handle's whole life. `S` and
    /// every per-pool tick-map and aggregate read the registration path performs
    /// therefore share ONE frozen WAL cut across `build_paths`. The handle comes
    /// back open for the caller to retain; the shell keeps it in its snapshot
    /// slot and closes it via `Bot::close_snapshot_tx` at the end of
    /// `build_paths`, which is what releases the WAL snapshot.
    ///
    /// # Errors
    /// [`SnapshotOpenError::Open`] on a held-read open failure,
    /// [`SnapshotOpenError::Load`] on a seed-block read failure or a liquidity
    /// value out of range.
    pub fn load_snapshot_from_db_path(
        &self,
        db_path: &str,
        chain_id: u64,
    ) -> Result<HeldRead<Observe>, SnapshotOpenError> {
        let chain = Self::snapshot_chain(chain_id).map_err(SnapshotOpenError::Load)?;
        let (held, _schema) = HeldRead::open_for_chain(&std::path::PathBuf::from(db_path), chain)
            .map_err(SnapshotOpenError::Open)?;
        self.load_snapshot_from_held_read(&held, chain_id)
            .map_err(SnapshotOpenError::Load)?;
        Ok(held)
    }

    /// Connect the session — the `block_on` wrapper over
    /// [`EngineDriver::connect`] the `PyO3` shells (`PyBot`, `PyArbEngine`)
    /// drive detached from the GIL. Blocks (sync, via the shared tokio runtime)
    /// until the first complete block is observed, then reports it as the link
    /// block (the backfill target).
    ///
    /// # Errors
    /// [`ConnectRefusal`] when the pose does not admit the move (including a
    /// concurrent one in flight) or the WS transport refuses the handshake.
    pub fn connect(driver: &EngineDriver, rpc_url: &str) -> Result<Connected, ConnectRefusal> {
        degenbot_core::runtime::get_runtime().block_on(driver.connect(rpc_url))
    }

    /// Arm the live loop — begin normal WS processing, including the driver's
    /// synchronous `S+1..W` auto-backfill. The `block_on` wrapper over
    /// [`EngineDriver::run`], which CONSUMES the session's consumer claim: the
    /// caller must already hold the hand-off's stream, so "a consumer is
    /// attached before production starts" is a type fact.
    ///
    /// # Errors
    /// [`DriverError`] when the pose does not admit the move, or the backfill
    /// fails (the gap is then unapplied).
    pub fn run(driver: &EngineDriver, claim: ConsumerClaim) -> Result<(), DriverError> {
        degenbot_core::runtime::get_runtime().block_on(driver.run(claim))
    }

    /// Close the session — the driver's total, asynchronous, idempotent
    /// teardown, blocked at this adapter boundary (never inside the core
    /// runtime).
    pub fn close(driver: &EngineDriver) -> TeardownReport {
        degenbot_core::runtime::get_runtime().block_on(driver.close())
    }
}

#[expect(clippy::expect_used, clippy::print_stderr)]
#[cfg(test)]
mod tests {
    use crate::bot_core::bot::Bot;

    // The PyO3 shell keeps only arg parsing + error mapping for this surface;
    // the held-read snapshot open, the once-only block-stream hand-off, and the
    // driver lifecycle wrappers live on `Bot`.

    /// A writable copy of the parity fixture DB (sibling crate; skipped when
    /// absent, like `snapshot_load_tests`). A held read takes the database's
    /// shared maintenance participation, which creates a lock file beside the
    /// file, so the frozen fixture itself is never opened.
    fn parity_fixture() -> Option<std::path::PathBuf> {
        let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../foundation/degenbot-db/tests/fixtures/parity.db");
        if !source.exists() {
            return None;
        }
        let copy =
            std::env::temp_dir().join(format!("degenbot-held-read-seed-{}.db", std::process::id()));
        std::fs::copy(&source, &copy).expect("copy the parity fixture");
        Some(copy)
    }

    /// `load_snapshot_from_db_path` opens the held read (one read-only
    /// connection + open deferred read tx + shared participation), reads `S`
    /// INSIDE the held tx through the typed seed door, and hands the still-open
    /// handle back — the per-pool `build_paths` reads must share the same frozen
    /// WAL cut, so the returned handle is the one the shell retains.
    #[test]
    fn load_snapshot_from_db_path_seeds_block_and_returns_the_held_handle() {
        let Some(fixture) = parity_fixture() else {
            eprintln!("skipping: parity fixture not present");
            return;
        };
        let bot = Bot::new(8453);
        let held = bot
            .load_snapshot_from_db_path(fixture.to_str().expect("test fixture: utf8 path"), 8453)
            .expect("snapshot load");

        let expected_s = held.snapshot_seed_block(8453).expect("held tx readable");
        assert_eq!(
            bot.snapshot_seed_block(),
            expected_s,
            "S must be the frozen cut's derived per-pool family seed"
        );
        assert_eq!(
            expected_s, None,
            "the parity fixture's cursors are Discovered, so the truthful derived seed is None rather than the legacy marker"
        );
        held.close().expect("the sole holder releases the cut");
        std::fs::remove_file(&fixture).expect("the temp copy is removable");
    }

    /// A nonexistent DB path is the typed `Open` arm (the shell maps it to its
    /// DB `ValueError` convention) — distinguishable from a load failure.
    #[test]
    fn load_snapshot_from_db_path_refuses_a_bad_path_as_open() {
        let bot = Bot::new(1);
        // `HeldRead` is not `Debug`, so the Ok arm is matched away rather than
        // `unwrap_err`ed.
        assert!(
            matches!(
                bot.load_snapshot_from_db_path("/nonexistent/degenbot-snapshot.db", 1),
                Err(super::SnapshotOpenError::Open(_))
            ),
            "a nonexistent DB path must be refused"
        );
    }

    /// `Bot::close` drives the driver's total, idempotent close (the shell keeps
    /// only the error map), and concurrent callers observe one report.
    #[test]
    fn close_drives_the_driver_close() {
        let bot = std::sync::Arc::new(Bot::new(8453));
        let driver =
            crate::arb_engine::EngineDriver::new(bot, degenbot_config::holder::config_arc());
        let first = Bot::close(&driver);
        assert_eq!(first.from, crate::arb_engine::PumpPhase::Detached);
        assert_eq!(Bot::close(&driver), first, "close is idempotent");
    }
}
