//! Rust-owned forward-only schema migrations — the ADR-052 verdict
//! mechanism.
//!
//! The schema is Rust-owned (ADR-052). A [`RUST_SCHEMA_VERSION`] bump is
//! advanced by the explicit, maintenance-fenced
//! [`crate::ops::upgrade_database`] (ADR-112 D11): the pending embedded steps
//! apply strictly in order under the D2 forward version-lock: each step in its
//! own transaction, a failed step rolls back to the last-good stamp and
//! refuses loudly, a stamp NEWER than the binary refuses with the exact text
//! below, and nothing is ever written ahead of the running binary. An ordinary
//! open of a stamp behind the binary refuses `MigrationRequired` instead of
//! applying them.
//!
//! The mechanical bump ritual (bump [`crate::schema::RUST_SCHEMA_VERSION`],
//! append a [`MigrationStep`] to [`RUST_MIGRATIONS`], extend the
//! release fixture matrix) is documented on
//! [`crate::schema::RUST_SCHEMA_VERSION`].
//!
//! # Verdict (ADR-052 D3)
//!
//! The default candidate was `rusqlite_migration` 2.6.0 (Apache-2.0, MSRV 1.95
//! < workspace 1.97, `PRAGMA user_version` stamping). It is **rejected** in
//! favor of the hand-rolled forward-only loop below. The blockers are recorded
//! here so nobody re-litigates without an upstream API change:
//!
//! 1. **`to_latest` cannot express D2's per-step transaction.** Its `goto_up`
//!    runs every pending step inside one transaction and sets `user_version`
//!    once at the end, so a poisoned step rolls the whole run back — a failed
//!    step 2 also discards the committed-good step 1's table, contradicting
//!    "each step its own transaction; a failed step rolls back to the last-good
//!    stamp". Satisfying D2 means bypassing `to_latest` and looping
//!    `to_version(v)` per step, i.e. not using the library's headline API.
//! 2. **The ahead refusal carries no versions.** `to_latest` returns
//!    `MigrationDefinitionError::DatabaseTooFarAhead`, whose `Display` is a
//!    generic sentence with neither the DB's nor the binary's schema number.
//!    D2 requires the exact "the binary is older than the database
//!    (schema N > binary M)", so the version-lock must read the stamp and
//!    render the refusal itself regardless.
//! 3. **The reconciliation burden is pure transitional churn.** Choosing it
//!    would require a one-shot map of the existing `_degenbot_db_schema_version`
//!    table into `user_version`, plus dual-writing both surfaces through this
//!    release — and the dual-write forces `up_with_hook` per step, which is not
//!    `const`, so the registry could not be a `const &[M]`. The existing table
//!    is already stamped by heal/cutover; keeping it as the single surface is
//!    simpler and needs no reconciliation at all.
//!
//! What remained useful in `rusqlite_migration` was `M::up` (a `&str` wrapper)
//! and ~5-line `PRAGMA user_version` accessors — not worth a new dependency and
//! its lockfile entry. This loop is D2's policy-as-code directly: it reads and
//! writes the existing stamp, applies each step in its own transaction, and
//! renders the exact refusal with both versions.
//!
//! (The rejection of `sqlx::migrate!` / `refinery` in [`crate::migrate`] — own
//! tracking table + DDL replay against unknown DBs — was never the blocker for
//! `rusqlite_migration`, which uses `user_version`; the blockers above are.
//! The single-surface argument stands.)
//!
//! # Precondition
//!
//! The step-application functions are crate-private on purpose: the ONLY
//! public way to apply schema steps is [`crate::ops::upgrade_database`], which
//! holds the exclusive maintenance fence (ADR-112 D5/D9). A public
//! `apply_*` would let any consumer migrate a live file and bypass the fence.
//! They assume the caller has already classified the DB as Rust-owned
//! (post-heal / post-cutover) and is authorized to write — they never set
//! `query_only`. Version `0` means "no stamp row" (a fresh Rust-owned file);
//! the baseline step (version 1) applies [`SCHEMA_HEAD`].

use rusqlite::{Connection, OptionalExtension};

use crate::error::DbError;
use crate::schema::{RUST_SCHEMA_VERSION, SCHEMA_HEAD, SCHEMA_VERSION_TABLE};

/// What one migration step actually does, inside its own transaction.
///
/// Most steps are DDL text. A step whose work is a classification of stored
/// evidence cannot be expressed as SQL, so it names a typed executor instead of
/// smuggling the work through a special-cased version comparison in
/// [`apply_forward_migrations`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationBody {
    /// Plain DDL/DML text, executed as one batch.
    Sql(&'static str),
    /// The cursor-state migration (ADR-111 D3/D7): classify the stored Aave and
    /// exchange evidence, add the cursor columns when they are absent, and write
    /// each classification. It preserves every registry and relational row and
    /// keeps the legacy projection tables — their retirement is a later step.
    CursorState,
    /// The cursor cutover (ADR-111 D3/D7): the same classification and column
    /// writes as [`Self::CursorState`], followed by the drop of every retired
    /// projection table inside the same transaction.
    CursorCutover,
    /// The identity-evidence cut-over (card LPRXIO, ADR-111 D12): the durable
    /// identity sequence and the identity-creation journal, the sequence floor
    /// every stored id already occupies, and the typed
    /// `continuous_reset_required` outcome for the markets whose retained
    /// evidence predates the identity fix.
    IdentityEvidence,
    /// The pool continuous evidence (ADR-111 D3/D7, Q12): the exchange's
    /// hash-bearing anchor, the widened cursor-origin and stop-reason CHECKs, and
    /// the pool family's frames, deltas, and checkpoints.
    PoolContinuous,
    /// The family-neutral managed-pool sync store (ADR-119): per-pool
    /// snapshot/synced-through coordinates and sync states, backfilled
    /// `Discovered` for every pool the registry already holds.
    PoolSync,
    /// The V4 pool identity record (card IN5VQV): the `(manager, pool_hash) ->
    /// managed pool` mapping a pre-v18 file gains, backfilled from its existing
    /// V4 rows. A legacy file carrying ONE identity on TWO managed pools is
    /// REFUSED by name — see
    /// [`crate::discovery::apply_managed_pool_identities_step`].
    ManagedPoolIdentities,
    /// The strict-hash rebuild of that record (IN5VQV review B5-S2): the same
    /// identities, but the hash CHECK now demands canonical lowercase hex — a
    /// `0x` + 64-character string that is not hex is refused instead of stored —
    /// and the backfill canonicalises every legacy hash before writing it, so an
    /// UPPERCASE legacy spelling cannot hide from the naming lookup.
    ManagedPoolIdentitiesStrictHash,
    /// The exchange's durable discovery-coverage record (ADR-120 P2): the
    /// nullable `exchanges.discovered_from_genesis` flag a discovery scan
    /// starting at block 0 writes and a resumed run reads. The body is code, not
    /// a DDL batch, because `SQLite` has no `ADD COLUMN IF NOT EXISTS` and a file
    /// whose baseline step replayed the current head already carries the column
    /// — see [`crate::discovery_coverage`].
    DiscoveryCoverage,
    /// The v22 repair of that record: the v21 step shipped matching by column
    /// name, so a file it stamped with a plain unconstrained `BOOLEAN` column
    /// never replays v21. This step re-runs the definition-aware guard, rebuilding
    /// such a table to the head's checked shape while leaving a valid checked v21
    /// file untouched.
    DiscoveryCoverageRepair,
}

impl MigrationBody {
    /// Run this step's body on `conn`, the step's own transaction.
    ///
    /// # Errors
    ///
    /// The step's `SQLite` failure, or the cursor-state executor's typed
    /// refusal carried inside the `SQLite` payload — either way the caller
    /// states it in the step's failure context.
    fn apply(&self, conn: &Connection) -> Result<(), rusqlite::Error> {
        match self {
            Self::Sql(sql) => conn.execute_batch(sql),
            Self::CursorState => crate::sync::cursor_migration::apply_cursor_state(conn)
                .map(|_plan| ())
                .map_err(rusqlite::Error::from),
            Self::CursorCutover => crate::sync::cursor_migration::apply_cursor_cutover(conn)
                .map(|_plan| ())
                .map_err(rusqlite::Error::from),
            Self::IdentityEvidence => crate::identity::apply_identity_evidence_step(conn),
            Self::PoolContinuous => crate::sync::pool_continuous::apply_pool_continuous_step(conn),
            Self::PoolSync => crate::sync::pool_sync::apply_pool_sync_step(conn),
            Self::ManagedPoolIdentities => {
                crate::connection::DegenbotDb::apply_managed_pool_identities_step(conn)
            }
            Self::ManagedPoolIdentitiesStrictHash => {
                crate::connection::DegenbotDb::apply_managed_pool_identities_strict_hash_step(conn)
            }
            Self::DiscoveryCoverage | Self::DiscoveryCoverageRepair => {
                crate::discovery_coverage::apply_step(conn)
            }
        }
    }
}

/// One forward-only Rust-owned schema step.
///
/// Step `version` is the schema version the step *produces* (the version stamped
/// after it commits). The production registry is strictly ascending and
/// contiguous from `1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationStep {
    /// The schema version this step produces.
    pub version: u32,
    /// Stable label for logs and the failure error.
    pub name: &'static str,
    /// The step's body, executed inside its own transaction.
    pub body: MigrationBody,
}

/// The production forward-only registry.
///
/// Step 1 is the consolidated baseline ([`SCHEMA_HEAD`], the same DDL the
/// fresh-standalone path applies); a future [`RUST_SCHEMA_VERSION`] bump appends
/// the next step here. `RUST_MIGRATIONS.last().version == RUST_SCHEMA_VERSION`
/// is asserted in this module's tests. The mechanical bump ritual lives on
/// [`crate::schema::RUST_SCHEMA_VERSION`].
pub const RUST_MIGRATIONS: &[MigrationStep] = &[
    MigrationStep {
        version: 1,
        name: "baseline",
        body: MigrationBody::Sql(SCHEMA_HEAD),
    },
    MigrationStep {
        version: 2,
        name: "lfj_pools",
        body: MigrationBody::Sql(
            "CREATE TABLE IF NOT EXISTS lfj_pools (\n\tpool_id INTEGER NOT NULL, \n\tbin_step INTEGER NOT NULL, \n\tPRIMARY KEY (pool_id), \n\tFOREIGN KEY(pool_id) REFERENCES pools (id)\n);",
        ),
    },
    MigrationStep {
        version: 3,
        name: "drop_word_bitmap_tables",
        body: MigrationBody::Sql(
            "DROP TABLE IF EXISTS initialization_maps;\nDROP TABLE IF EXISTS managed_pool_initialization_maps;",
        ),
    },
    MigrationStep {
        version: 4,
        name: "projection_cursors_and_delta_journal",
        body: MigrationBody::Sql(PROJECTION_PERSISTENCE_DDL),
    },
    MigrationStep {
        version: 5,
        name: "projection_checkpoints",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINTS_DDL),
    },
    MigrationStep {
        version: 6,
        name: "projection_checkpoint_resume_state",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINT_RESUME_DDL),
    },
    MigrationStep {
        version: 7,
        name: "projection_checkpoint_restore_fidelity",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINT_FIDELITY_DDL),
    },
    MigrationStep {
        version: 8,
        name: "projection_checkpoint_collateral_and_emode_state",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINT_COLLATERAL_EMODE_DDL),
    },
    MigrationStep {
        version: 9,
        name: "updater_run_registry",
        body: MigrationBody::Sql(RUN_REGISTRY_DDL),
    },
    MigrationStep {
        version: 10,
        name: "updater_cursor_state",
        body: MigrationBody::CursorState,
    },
    MigrationStep {
        version: 11,
        name: "retire_projection_persistence",
        body: MigrationBody::CursorCutover,
    },
    MigrationStep {
        version: 12,
        name: "continuous_evidence",
        body: MigrationBody::Sql(include_str!("continuous_evidence.sql")),
    },
    MigrationStep {
        version: 13,
        name: "identity_evidence",
        body: MigrationBody::IdentityEvidence,
    },
    MigrationStep {
        version: 14,
        name: "pool_continuous_evidence",
        body: MigrationBody::PoolContinuous,
    },
    MigrationStep {
        version: 15,
        name: "liquidity_verification_passes",
        body: MigrationBody::Sql(crate::verification::VERIFICATION_PASSES_DDL),
    },
    MigrationStep {
        version: 16,
        name: "cancelled_stop_reason",
        body: MigrationBody::Sql(CANCELLED_STOP_REASON_DDL),
    },
    MigrationStep {
        version: 17,
        name: "pool_sync_cursors",
        body: MigrationBody::PoolSync,
    },
    MigrationStep {
        version: 18,
        name: "managed_pool_identities",
        body: MigrationBody::ManagedPoolIdentities,
    },
    MigrationStep {
        version: 19,
        name: "managed_pool_identities_strict_hash",
        body: MigrationBody::ManagedPoolIdentitiesStrictHash,
    },
    MigrationStep {
        version: 20,
        name: "pool_sync_migration_checkpoints",
        body: MigrationBody::Sql(crate::sync::pool_sync_migration::MIGRATION_CHECKPOINTS_DDL),
    },
    MigrationStep {
        version: 21,
        name: "exchange_discovery_coverage",
        body: MigrationBody::DiscoveryCoverage,
    },
    MigrationStep {
        version: 22,
        name: "exchange_discovery_coverage_repair",
        body: MigrationBody::DiscoveryCoverageRepair,
    },
    MigrationStep {
        version: 23,
        name: "exchange_scan_frontiers",
        body: MigrationBody::Sql(crate::sync::pool_sync::EXCHANGE_SCAN_FRONTIERS_DDL),
    },
];

/// The v18 step's table DDL — the same text the schema head states, so a fresh
/// file and an upgraded one cannot disagree.
///
/// The BACKFILL lives in code, not here:
/// [`crate::discovery::apply_managed_pool_identities_step`] pre-checks for one
/// identity carried by two managed pools and refuses by name, then inserts
/// without `OR IGNORE`, because suppressing the UNIQUE violation would silently
/// drop a managed pool's identity record — leaving that pool un-nameable and
/// re-introducing exactly the cross-wiring this record exists to remove.
pub const MANAGED_POOL_IDENTITIES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS managed_pool_identities (\n\
\tmanaged_pool_id INTEGER NOT NULL,\n\
\tmanager_id INTEGER NOT NULL,\n\
\tpool_hash VARCHAR(66) NOT NULL,\n\
\tPRIMARY KEY (managed_pool_id),\n\
\tUNIQUE (manager_id, pool_hash),\n\
\tFOREIGN KEY(managed_pool_id) REFERENCES managed_pools (id),\n\
\tFOREIGN KEY(manager_id) REFERENCES pool_managers (id),\n\
\tCHECK (substr(pool_hash, 1, 2) = '0x' AND length(pool_hash) = 66)\n\
);\n\
";

/// The v4 → v5 step: the per-market relational Projection checkpoint — the exact
/// cursor it captures, the generation relationships the projection read under,
/// and the settled per-position state (ADR-105 D8, D9).
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINTS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_projection_checkpoints (
\tid INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tjournal_sequence INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tlog_index INTEGER NOT NULL,
\trange_end_block INTEGER NOT NULL,
\tencoding_version TEXT NOT NULL,
\tPRIMARY KEY (id),
\tUNIQUE (id, market_id),
\tUNIQUE (market_id, journal_sequence),
\tFOREIGN KEY(market_id) REFERENCES aave_v3_markets (id),
\tFOREIGN KEY(market_id, journal_sequence) REFERENCES aave_v3_delta_journal (market_id, sequence),
\tFOREIGN KEY(chain_id, block_hash, block_number, parent_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash, block_number, parent_hash),
\tFOREIGN KEY(chain_id, tx_hash, block_hash, tx_index) REFERENCES aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index),
\tCHECK (journal_sequence > 0),
\tCHECK (block_number >= 0 AND tx_index >= 0 AND log_index >= 0),
\tCHECK (range_end_block >= block_number),
\tCHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
\tCHECK (substr(parent_hash, 1, 2) = '0x' AND length(parent_hash) = 66),
\tCHECK (substr(tx_hash, 1, 2) = '0x' AND length(tx_hash) = 66),
\tCHECK (length(encoding_version) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_generations (
\tcheckpoint_id INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tgeneration_id INTEGER NOT NULL,
\tPRIMARY KEY (checkpoint_id, generation_id),
\tFOREIGN KEY(checkpoint_id, market_id) REFERENCES aave_v3_projection_checkpoints (id, market_id),
\tFOREIGN KEY(market_id, generation_id) REFERENCES aave_v3_generations (market_id, id)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_positions (
\tcheckpoint_id INTEGER NOT NULL,
\tposition TEXT NOT NULL,
\tposition_id INTEGER NOT NULL,
\tbalance VARCHAR(78) NOT NULL,
\tlast_index VARCHAR(78),
\tPRIMARY KEY (checkpoint_id, position, position_id),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (position IN ('collateral', 'debt')),
\tCHECK (length(balance) > 0 AND (last_index IS NULL OR length(last_index) > 0))
);";

/// The v5 → v6 step: the resolution state a checkpoint must carry beside the
/// position/generation families - the reserve identities, the contract endpoints
/// and revisions, the GHO row's link and discount columns, and the per-user
/// discount state (ADR-105 D8, D9).
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINT_RESUME_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_assets (
\tcheckpoint_id INTEGER NOT NULL,
\tasset_id INTEGER NOT NULL,
\tunderlying_address VARCHAR(42) NOT NULL,
\ta_token_address VARCHAR(42) NOT NULL,
\tv_token_address VARCHAR(42) NOT NULL,
\ta_token_revision INTEGER NOT NULL,
\tv_token_revision INTEGER NOT NULL,
\tPRIMARY KEY (checkpoint_id, asset_id),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(underlying_address) > 0 AND length(a_token_address) > 0 AND length(v_token_address) > 0),
\tCHECK (a_token_revision >= 0 AND v_token_revision >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_contracts (
\tcheckpoint_id INTEGER NOT NULL,
\tname TEXT NOT NULL,
\taddress VARCHAR(42) NOT NULL,
\trevision INTEGER,
\tPRIMARY KEY (checkpoint_id, name),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(name) > 0 AND length(address) > 0),
\tCHECK (revision IS NULL OR revision >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_gho (
\tcheckpoint_id INTEGER NOT NULL,
\tgho_id INTEGER NOT NULL,
\ttoken_id INTEGER NOT NULL,
\tv_token_id INTEGER,
\tgho_token_address VARCHAR(42) NOT NULL,
\tv_token_address VARCHAR(42),
\tdiscount_rate_strategy VARCHAR(42),
\tdiscount_token VARCHAR(42),
\tPRIMARY KEY (checkpoint_id),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(gho_token_address) > 0),
\tCHECK ((v_token_id IS NULL) = (v_token_address IS NULL)),
\tCHECK (discount_rate_strategy IS NULL OR length(discount_rate_strategy) > 0),
\tCHECK (discount_token IS NULL OR length(discount_token) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_users (
\tcheckpoint_id INTEGER NOT NULL,
\tuser_id INTEGER NOT NULL,
\taddress VARCHAR(42) NOT NULL,
\tgho_discount INTEGER NOT NULL,
\tstk_aave_balance VARCHAR(78),
\tPRIMARY KEY (checkpoint_id, user_id),
\tUNIQUE (checkpoint_id, address),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(address) > 0),
\tCHECK (gho_discount >= 0),
\tCHECK (stk_aave_balance IS NULL OR length(stk_aave_balance) > 0)
);";
/// The v6 -> v7 step: the checkpoint payload's restore fidelity (ADR-105 D9).
///
/// A restored checkpoint must state every field an abandoned unit may have
/// written, or the abandoned value survives recovery: the per-user e-mode and
/// isolation state, the reserve's own configuration (price source, indices,
/// rates, last update block, e-mode category), and the collateral configuration
/// the reserve's bitmap decodes into.
///
/// The two payload tables are re-created rather than altered: the payload's
/// version advanced with them, so a v6 checkpoint was already unreadable.
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINT_FIDELITY_DDL: &str = "\
DROP TABLE IF EXISTS aave_v3_checkpoint_assets;
DROP TABLE IF EXISTS aave_v3_checkpoint_users;
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_assets (
	checkpoint_id INTEGER NOT NULL,
	asset_id INTEGER NOT NULL,
	underlying_address VARCHAR(42) NOT NULL,
	a_token_address VARCHAR(42) NOT NULL,
	v_token_address VARCHAR(42) NOT NULL,
	a_token_revision INTEGER NOT NULL,
	v_token_revision INTEGER NOT NULL,
	e_mode_category_id INTEGER,
	price_source VARCHAR(42),
	last_update_block INTEGER,
	liquidity_index VARCHAR(78) NOT NULL DEFAULT '0',
	liquidity_rate VARCHAR(78) NOT NULL DEFAULT '0',
	borrow_index VARCHAR(78) NOT NULL DEFAULT '0',
	borrow_rate VARCHAR(78) NOT NULL DEFAULT '0',
	PRIMARY KEY (checkpoint_id, asset_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
	CHECK (length(underlying_address) > 0 AND length(a_token_address) > 0 AND length(v_token_address) > 0),
	CHECK (a_token_revision >= 0 AND v_token_revision >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_users (
	checkpoint_id INTEGER NOT NULL,
	user_id INTEGER NOT NULL,
	address VARCHAR(42) NOT NULL,
	gho_discount INTEGER NOT NULL,
	stk_aave_balance VARCHAR(78),
	e_mode INTEGER NOT NULL,
	isolation_mode_collateral_asset_id INTEGER,
	isolation_mode_debt VARCHAR(78) NOT NULL,
	PRIMARY KEY (checkpoint_id, user_id),
	UNIQUE (checkpoint_id, address),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
	CHECK (length(address) > 0),
	CHECK (gho_discount >= 0),
	CHECK (stk_aave_balance IS NULL OR length(stk_aave_balance) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_asset_configs (
	checkpoint_id INTEGER NOT NULL,
	asset_id INTEGER NOT NULL,
	ltv INTEGER NOT NULL,
	liquidation_threshold INTEGER NOT NULL,
	liquidation_bonus INTEGER NOT NULL,
	e_mode_category_id INTEGER,
	borrowing_enabled BOOLEAN NOT NULL,
	stable_borrowing_enabled BOOLEAN NOT NULL,
	flash_loan_enabled BOOLEAN NOT NULL,
	isolation_mode BOOLEAN NOT NULL,
	borrowable_in_isolation BOOLEAN NOT NULL,
	debt_ceiling VARCHAR(78),
	PRIMARY KEY (checkpoint_id, asset_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id)
);";

/// The v7 → v8 step: the two resolution families a checkpoint must state beside
/// the per-user and per-reserve fields - the user-to-asset collateral flags
/// (`ReserveUsedAsCollateral`) and the e-mode category definitions
/// (`EModeCategoryAdded`), both of which an abandoned branch rewrites.
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINT_COLLATERAL_EMODE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_user_collaterals (
	checkpoint_id INTEGER NOT NULL,
	user_id INTEGER NOT NULL,
	asset_id INTEGER NOT NULL,
	enabled BOOLEAN NOT NULL,
	PRIMARY KEY (checkpoint_id, user_id, asset_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_emode_categories (
	checkpoint_id INTEGER NOT NULL,
	category_id INTEGER NOT NULL,
	label TEXT,
	ltv INTEGER NOT NULL,
	liquidation_threshold INTEGER NOT NULL,
	liquidation_bonus INTEGER NOT NULL,
	price_source VARCHAR(42),
	PRIMARY KEY (checkpoint_id, category_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
	CHECK (category_id > 0)
);";
/// The v8 → v9 step: one current run record per projection scope — the
/// cross-process updater registry of run identity, fence device+inode,
/// lifecycle and stop reason, mirrored cursor and origin, heartbeat, evidence
/// counters, continuous eligibility, terminal disposition, record origin and
/// predecessor, monotonic `record_version`, clear acknowledgement, and refused
/// request (ADR-112 D6).
///
/// The same DDL is carried by [`SCHEMA_HEAD`], so a fresh standalone file and a
/// migrated v8 file converge on one schema; the mirror is asserted in this
/// module's tests.
pub(crate) const RUN_REGISTRY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS updater_run_registry (
	projection_key TEXT NOT NULL,
	database_identity TEXT NOT NULL,
	run_id INTEGER,
	writer_epoch INTEGER,
	process_id INTEGER,
	mode TEXT,
	fence_device INTEGER,
	fence_inode INTEGER,
	lifecycle TEXT NOT NULL,
	stop_reason TEXT,
	cursor INTEGER,
	cursor_hash TEXT,
	cursor_origin TEXT,
	observed_head INTEGER,
	observed_finalized INTEGER,
	heartbeat_at_ms INTEGER,
	started_at_ms INTEGER,
	stopped_at_ms INTEGER,
	evidence_rows INTEGER,
	evidence_bytes INTEGER,
	checkpoint_identity TEXT,
	continuous_eligibility TEXT,
	continuous_observed_finalized INTEGER,
	continuous_observed_at_ms INTEGER,
	last_error TEXT,
	disposition TEXT NOT NULL,
	record_origin TEXT NOT NULL,
	predecessor_run_id INTEGER,
	superseded_origin TEXT,
	record_version INTEGER NOT NULL,
	clear_ack_at_ms INTEGER,
	clear_ack_reason TEXT,
	clear_ack_record_version INTEGER,
	clear_ack_predecessor_run_id INTEGER,
	clear_ack_record_origin TEXT,
	refused_target_spec TEXT,
	refused_family TEXT,
	PRIMARY KEY (projection_key),
	CHECK (length(projection_key) > 0 AND length(database_identity) > 0),
	CHECK (mode IS NULL OR mode IN ('backfill', 'continuous')),
	CHECK ((run_id IS NULL) = (writer_epoch IS NULL)),
	CHECK (run_id IS NULL OR (process_id IS NOT NULL AND mode IS NOT NULL)),
	CHECK ((fence_device IS NULL) = (fence_inode IS NULL)),
	CHECK (record_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_origin = 'run_owned' OR (run_id IS NULL AND process_id IS NULL AND mode IS NULL)),
	CHECK (lifecycle IN ('starting', 'catching_up', 'following', 'recovering', 'paused', 'stopping', 'stopped', 'failed')),
	CHECK (stop_reason IS NULL OR stop_reason IN ('target_complete', 'already_advanced', 'administrative_stop', 'observation_exhausted', 'finalized_observation_failed', 'anchor_unavailable', 'continuous_reset_required', 'target_above_allowed_ceiling', 'mode_mismatch', 'reset_required', 'cursor_moved', 'finalized_unsupported', 'observation_unavailable', 'fence_compromised', 'internal_failure', 'follow_phase_owed')),
	CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous', 'unknown')),
	CHECK (continuous_eligibility IS NULL OR continuous_eligibility IN ('not_evaluated', 'eligible', 'continuous_reset_required')),
	CHECK (disposition IN ('clean', 'retryable', 'operator_action_required', 'intervention_required')),
	CHECK (superseded_origin IS NULL OR superseded_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_version >= 1),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_reason IS NULL)),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_record_version IS NULL)),
	CHECK (clear_ack_record_origin IS NULL OR clear_ack_record_origin IN ('run_owned', 'diagnostic'))
);";

/// The v15 → v16 step: the operator's cancel gets its own stored discriminator,
/// so a run that stopped on a cancel and a run whose chunk cap landed short state
/// different causes instead of sharing `administrative_stop`.
///
/// SQLite cannot widen a `CHECK`, so the registry is rebuilt under the head's own
/// DDL and the rows are copied across verbatim: the terminal fact of every run a
/// v15 file recorded survives the upgrade untouched.
const CANCELLED_STOP_REASON_DDL: &str = "\
ALTER TABLE updater_run_registry RENAME TO updater_run_registry_v15;
CREATE TABLE IF NOT EXISTS updater_run_registry (
	projection_key TEXT NOT NULL,
	database_identity TEXT NOT NULL,
	run_id INTEGER,
	writer_epoch INTEGER,
	process_id INTEGER,
	mode TEXT,
	fence_device INTEGER,
	fence_inode INTEGER,
	lifecycle TEXT NOT NULL,
	stop_reason TEXT,
	cursor INTEGER,
	cursor_hash TEXT,
	cursor_origin TEXT,
	observed_head INTEGER,
	observed_finalized INTEGER,
	heartbeat_at_ms INTEGER,
	started_at_ms INTEGER,
	stopped_at_ms INTEGER,
	evidence_rows INTEGER,
	evidence_bytes INTEGER,
	checkpoint_identity TEXT,
	continuous_eligibility TEXT,
	continuous_observed_finalized INTEGER,
	continuous_observed_at_ms INTEGER,
	last_error TEXT,
	disposition TEXT NOT NULL,
	record_origin TEXT NOT NULL,
	predecessor_run_id INTEGER,
	superseded_origin TEXT,
	record_version INTEGER NOT NULL,
	clear_ack_at_ms INTEGER,
	clear_ack_reason TEXT,
	clear_ack_record_version INTEGER,
	clear_ack_predecessor_run_id INTEGER,
	clear_ack_record_origin TEXT,
	refused_target_spec TEXT,
	refused_family TEXT,
	PRIMARY KEY (projection_key),
	CHECK (length(projection_key) > 0 AND length(database_identity) > 0),
	CHECK (mode IS NULL OR mode IN ('backfill', 'continuous')),
	CHECK ((run_id IS NULL) = (writer_epoch IS NULL)),
	CHECK (run_id IS NULL OR (process_id IS NOT NULL AND mode IS NOT NULL)),
	CHECK ((fence_device IS NULL) = (fence_inode IS NULL)),
	CHECK (record_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_origin = 'run_owned' OR (run_id IS NULL AND process_id IS NULL AND mode IS NULL)),
	CHECK (lifecycle IN ('starting', 'catching_up', 'following', 'recovering', 'paused', 'stopping', 'stopped', 'failed')),
	CHECK (stop_reason IS NULL OR stop_reason IN ('target_complete', 'already_advanced', 'cancelled', 'administrative_stop', 'observation_exhausted', 'finalized_observation_failed', 'anchor_unavailable', 'continuous_reset_required', 'target_above_allowed_ceiling', 'mode_mismatch', 'reset_required', 'cursor_moved', 'finalized_unsupported', 'observation_unavailable', 'fence_compromised', 'internal_failure', 'follow_phase_owed')),
	CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous', 'unknown')),
	CHECK (continuous_eligibility IS NULL OR continuous_eligibility IN ('not_evaluated', 'eligible', 'continuous_reset_required')),
	CHECK (disposition IN ('clean', 'retryable', 'operator_action_required', 'intervention_required')),
	CHECK (superseded_origin IS NULL OR superseded_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_version >= 1),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_reason IS NULL)),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_record_version IS NULL)),
	CHECK (clear_ack_record_origin IS NULL OR clear_ack_record_origin IN ('run_owned', 'diagnostic'))
);
INSERT INTO updater_run_registry SELECT * FROM updater_run_registry_v15;
DROP TABLE updater_run_registry_v15;";

/// The v3 → v4 step: the per-market Projection cursor, the canonical delta
/// journal, the generation relationships, and the block/transaction identities
/// they reference (ADR-105 D7, D8).
///
/// History only: v11 drops every table this step creates, so a file replaying the
/// registry from scratch converges on the schema head all the same. The DDL is
/// kept verbatim because a v4-stamped database must still reach the head from
/// here.
const PROJECTION_PERSISTENCE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_block_anchors (
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\tPRIMARY KEY (chain_id, block_hash),
\tUNIQUE (chain_id, block_hash, block_number, parent_hash),
\tCHECK (block_number >= 0),
\tCHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
\tCHECK (substr(parent_hash, 1, 2) = '0x' AND length(parent_hash) = 66),
\tCHECK (block_hash <> parent_hash)
);
CREATE TABLE IF NOT EXISTS aave_v3_delta_journal (
\tid INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tsequence INTEGER NOT NULL,
\tposition_ordinal INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tlog_index INTEGER NOT NULL,
\tgeneration_id INTEGER,
\tencoding_version TEXT NOT NULL,
\tdelta_encoding TEXT NOT NULL,
\tPRIMARY KEY (id),
\tUNIQUE (market_id, sequence),
\tUNIQUE (market_id, chain_id, tx_hash, log_index, position_ordinal),
\tFOREIGN KEY (market_id) REFERENCES aave_v3_markets (id),
\tFOREIGN KEY (chain_id, block_hash, block_number, parent_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash, block_number, parent_hash),
\tFOREIGN KEY (chain_id, tx_hash, block_hash, tx_index) REFERENCES aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index),
\tFOREIGN KEY (market_id, generation_id) REFERENCES aave_v3_generations (market_id, id),
\tCHECK (sequence > 0 AND position_ordinal > 0),
\tCHECK (block_number >= 0 AND tx_index >= 0 AND log_index >= 0),
\tCHECK (length(encoding_version) > 0 AND length(delta_encoding) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_generations (
\tid INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tentity TEXT NOT NULL,
\tactivation_kind TEXT NOT NULL,
\trevision INTEGER,
\tchain_id INTEGER,
\tblock_number INTEGER,
\tblock_hash VARCHAR(66),
\tparent_hash VARCHAR(66),
\ttx_hash VARCHAR(66),
\ttx_index INTEGER,
\tlog_index INTEGER,
\tPRIMARY KEY (id),
\tUNIQUE (market_id, id),
\tUNIQUE (market_id, entity, activation_kind, revision, chain_id, block_hash, tx_hash, log_index),
\tFOREIGN KEY (market_id) REFERENCES aave_v3_markets (id),
\tCHECK (activation_kind IN ('seed', 'event')),
\tCHECK (length(entity) > 0),
\tCHECK (revision IS NULL OR revision >= 0),
\tCHECK ((activation_kind = 'seed' AND chain_id IS NULL AND block_number IS NULL AND block_hash IS NULL AND parent_hash IS NULL AND tx_hash IS NULL AND tx_index IS NULL AND log_index IS NULL) OR (activation_kind = 'event' AND chain_id IS NOT NULL AND block_number IS NOT NULL AND block_hash IS NOT NULL AND parent_hash IS NOT NULL AND tx_hash IS NOT NULL AND tx_index IS NOT NULL AND log_index IS NOT NULL))
);
CREATE TABLE IF NOT EXISTS aave_v3_projection_cursors (
\tmarket_id INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tlog_index INTEGER NOT NULL,
\tjournal_sequence INTEGER NOT NULL,
\trange_end_block INTEGER NOT NULL,
\tPRIMARY KEY (market_id),
\tFOREIGN KEY (market_id) REFERENCES aave_v3_markets (id),
\tFOREIGN KEY (chain_id, block_hash, block_number, parent_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash, block_number, parent_hash),
\tFOREIGN KEY (chain_id, tx_hash, block_hash, tx_index) REFERENCES aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index),
\tFOREIGN KEY (market_id, journal_sequence) REFERENCES aave_v3_delta_journal (market_id, sequence),
\tCHECK (journal_sequence > 0),
\tCHECK (block_number >= 0 AND tx_index >= 0 AND log_index >= 0),
\tCHECK (range_end_block >= block_number)
);
CREATE TABLE IF NOT EXISTS aave_v3_transaction_anchors (
\tchain_id INTEGER NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tPRIMARY KEY (chain_id, tx_hash),
\tUNIQUE (chain_id, tx_hash, block_hash, tx_index),
\tUNIQUE (chain_id, block_hash, tx_index),
\tFOREIGN KEY (chain_id, block_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash),
\tCHECK (tx_index >= 0),
\tCHECK (substr(tx_hash, 1, 2) = '0x' AND length(tx_hash) = 66)
);
CREATE INDEX IF NOT EXISTS ix_aave_delta_journal_block ON aave_v3_delta_journal (market_id, block_number);
CREATE UNIQUE INDEX IF NOT EXISTS ix_aave_generations_event ON aave_v3_generations (market_id, entity, chain_id, tx_hash, log_index) WHERE activation_kind = 'event';
CREATE UNIQUE INDEX IF NOT EXISTS ix_aave_generations_seed ON aave_v3_generations (market_id, entity, COALESCE(revision, -1)) WHERE activation_kind = 'seed';
CREATE INDEX IF NOT EXISTS ix_aave_transaction_anchors_block ON aave_v3_transaction_anchors (chain_id, block_hash);
";

/// What the step application did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// The stamp already equaled the target — nothing was applied (idempotent
    /// second open).
    AlreadyCurrent {
        /// The current stamp.
        schema_version: u32,
    },
    /// Pending steps were applied in order, each in its own transaction.
    Applied {
        /// The stamp before the run (`0` for a fresh file).
        from: u32,
        /// The stamp after the run (`== target`).
        to: u32,
    },
}

/// Apply the pending forward-only steps up to `target`, under the ADR-052 D2
/// version-lock (see the module docs for the mechanism verdict).
///
/// Steps are selected by [`MigrationStep::version`] for every version in
/// `(stamp, target]`, applied in ascending order, each inside its own
/// transaction with the stamp advanced before the commit. A step failure rolls
/// back only that step and leaves the stamp at the last-good version.
///
/// # Errors
///
/// - [`DbError::SchemaAhead`] when the stamp is NEWER than `target` (the
///   binary is older than the database) — nothing is written;
/// - [`DbError::MissingMigrationStep`] when the registry has a gap;
/// - [`DbError::MigrationStepFailed`] when a step's SQL fails;
/// - [`DbError::Sqlite`] on a connection/query failure.
pub(crate) fn apply_forward_migrations(
    conn: &Connection,
    steps: &[MigrationStep],
    target: u32,
) -> Result<MigrationOutcome, DbError> {
    let current = read_schema_version(conn)?;

    if current > target {
        // Refuse-newer is a hard halt (ADR-052 D2) — never a warning, and
        // critically never a write-ahead. `read_schema_version` wrote nothing.
        return Err(DbError::SchemaAhead {
            db: current,
            binary: target,
        });
    }
    if current == target {
        return Ok(MigrationOutcome::AlreadyCurrent {
            schema_version: current,
        });
    }

    // A schema step is the documented `SQLite` exception to foreign-key
    // enforcement: `PRAGMA foreign_keys` is a no-op inside a transaction, so the
    // guard is set here — outside every per-step transaction — and restored to the
    // caller's own setting before this function returns on EITHER path. A step that
    // rebuilds a referenced table (a CHECK `SQLite` cannot alter in place) would
    // otherwise fail its own `DROP` against the children that still name the parent;
    // leaving the guard off after a failed step would mask every later foreign-key
    // violation on a connection the caller still owns.
    let enforced = conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))? != 0;
    if enforced {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }
    let applied = apply_steps(conn, steps, current, target);
    if enforced {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    }
    applied
}

/// The step loop [`apply_forward_migrations`] runs under its foreign-key guard.
fn apply_steps(
    conn: &Connection,
    steps: &[MigrationStep],
    current: u32,
    target: u32,
) -> Result<MigrationOutcome, DbError> {
    for version in (current + 1)..=target {
        let step = steps
            .iter()
            .find(|s| s.version == version)
            .ok_or(DbError::MissingMigrationStep { version })?;
        // `unchecked_transaction` borrows `&Connection`; the tx is rolled back
        // if it is dropped without committing (error path below).
        let tx = conn.unchecked_transaction()?;
        step.body
            .apply(&tx)
            .map_err(|cause| DbError::MigrationStepFailed {
                version,
                name: step.name,
                at: version - 1,
                cause,
            })?;
        write_schema_version(&tx, version)?;
        tx.commit()?;
    }

    Ok(MigrationOutcome::Applied {
        from: current,
        to: target,
    })
}

/// Apply the production [`RUST_MIGRATIONS`] registry up to
/// [`RUST_SCHEMA_VERSION`]. The entry point the explicit upgrade
/// ([`crate::ops::upgrade_database`]) calls — its only caller — under the
/// maintenance fence; an ordinary open never applies steps (ADR-112 D11).
///
/// # Errors
///
/// As [`apply_forward_migrations`].
pub(crate) fn apply_rust_migrations(conn: &Connection) -> Result<MigrationOutcome, DbError> {
    apply_forward_migrations(conn, RUST_MIGRATIONS, RUST_SCHEMA_VERSION)
}

/// Read the [`SCHEMA_VERSION_TABLE`] stamp, `0` when the table (or its row) is
/// absent — i.e. a fresh Rust-owned file that has not been stamped yet.
fn read_schema_version(conn: &Connection) -> Result<u32, DbError> {
    if !table_exists(conn, SCHEMA_VERSION_TABLE)? {
        return Ok(0);
    }
    let raw: Option<i64> = conn
        .query_row(
            &format!("SELECT schema_version FROM {SCHEMA_VERSION_TABLE} LIMIT 1"),
            [],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        None => Ok(0),
        Some(v) => u32::try_from(v)
            .map_err(|_| DbError::Decode(format!("schema version out of range: {v}"))),
    }
}

/// Create the stamp table if absent and set it to `version` (single-row
/// `DELETE` + `INSERT`, mirroring [`crate::migrate`]'s private stamper).
fn write_schema_version(conn: &Connection, version: u32) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {SCHEMA_VERSION_TABLE} (schema_version INTEGER NOT NULL);\n\
         DELETE FROM {SCHEMA_VERSION_TABLE};"
    ))?;
    conn.execute(
        &format!("INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (?1)"),
        rusqlite::params![i64::from(version)],
    )?;
    Ok(())
}

/// Returns `true` if a table named `name` exists in `conn`'s `sqlite_master`.
fn table_exists(conn: &Connection, name: &str) -> Result<bool, DbError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        rusqlite::params![name],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

/// Materialize the retired projection tables a pre-v11 database carries, exactly
/// as steps 4-8 declared them.
///
/// A schema head past v11 no longer creates them, so a test that needs a
/// v4-to-v10-shaped file states them directly instead of rewinding the head.
#[cfg(test)]
pub(crate) fn install_legacy_projection_schema(conn: &Connection) -> rusqlite::Result<()> {
    for ddl in [
        PROJECTION_PERSISTENCE_DDL,
        PROJECTION_CHECKPOINTS_DDL,
        PROJECTION_CHECKPOINT_RESUME_DDL,
        PROJECTION_CHECKPOINT_FIDELITY_DDL,
        PROJECTION_CHECKPOINT_COLLATERAL_EMODE_DDL,
    ] {
        conn.execute_batch(ddl)?;
    }
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::maintenance::MaintenanceGuard;
    use crate::migrate::{ensure_schema_at_open, SchemaState};
    use crate::ops::{upgrade_database, UpgradeOutcome};
    use crate::schema::table;
    use crate::sync::cursor_migration::RETIRED_PROJECTION_TABLES;
    use std::path::Path;

    /// Synthetic three-step registry. Step 3 inserts into the table step 2
    /// creates, so a correct run proves ordering (step 3 would fail if applied
    /// before step 2).
    const SYNTH: &[MigrationStep] = &[
        MigrationStep {
            version: 1,
            name: "base",
            body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
        },
        MigrationStep {
            version: 2,
            name: "add_b",
            body: MigrationBody::Sql("CREATE TABLE b (x INTEGER);"),
        },
        MigrationStep {
            version: 3,
            name: "seed_b",
            body: MigrationBody::Sql("INSERT INTO b (x) VALUES (42);"),
        },
    ];

    fn stamp(conn: &Connection) -> u32 {
        read_schema_version(conn).unwrap()
    }

    fn seed_at_one(conn: &Connection) {
        conn.execute_batch("CREATE TABLE base (x INTEGER);")
            .unwrap();
        write_schema_version(conn, 1).unwrap();
    }

    #[test]
    fn fresh_applies_all_steps_and_stamps_target() {
        let conn = Connection::open_in_memory().unwrap();
        let out = apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        assert_eq!(out, MigrationOutcome::Applied { from: 0, to: 3 });
        assert_eq!(stamp(&conn), 3);
        for t in ["base", "b"] {
            assert!(table_exists(&conn, t).unwrap(), "{t} should exist");
        }
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1, "step 3 ran after step 2 created b");
    }

    #[test]
    fn behind_applies_pending_steps_in_order() {
        let conn = Connection::open_in_memory().unwrap();
        seed_at_one(&conn);
        let out = apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        assert_eq!(out, MigrationOutcome::Applied { from: 1, to: 3 });
        assert_eq!(stamp(&conn), 3);
        // ordering proof: the seed row exists, so step 2 preceded step 3
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1);
    }

    #[test]
    fn second_open_applies_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        let out = apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        assert_eq!(out, MigrationOutcome::AlreadyCurrent { schema_version: 3 });
        // idempotent: no duplicate seed row
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1);
    }

    #[test]
    fn ahead_stamp_refuses_with_exact_text_and_writes_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        seed_at_one(&conn);
        write_schema_version(&conn, 5).unwrap();

        let err = apply_forward_migrations(&conn, SYNTH, 3).unwrap_err();
        assert_eq!(
            format!("{err}"),
            "the binary is older than the database (schema 5 > binary 3)"
        );
        // no silent write-ahead: the ahead stamp is untouched
        assert_eq!(stamp(&conn), 5);
    }

    fn enforcement(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap()
    }

    const FK_POISON: &[MigrationStep] = &[
        MigrationStep {
            version: 1,
            name: "base",
            body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
        },
        MigrationStep {
            version: 2,
            name: "poison",
            body: MigrationBody::Sql("SYNTAX ERROR;"),
        },
    ];

    #[test]
    fn the_foreign_key_guard_restores_the_callers_setting_on_both_paths() {
        let failed = Connection::open_in_memory().unwrap();
        failed.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        assert_eq!(enforcement(&failed), 1);
        assert!(apply_forward_migrations(&failed, FK_POISON, 2).is_err());
        assert_eq!(
            enforcement(&failed),
            1,
            "a failed step leaves the caller's enforcement exactly as it found it"
        );
        assert_eq!(stamp(&failed), 1, "the last good step's stamp stands");

        let applied = Connection::open_in_memory().unwrap();
        applied.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        apply_forward_migrations(&applied, SYNTH, 3).unwrap();
        assert_eq!(enforcement(&applied), 1, "a successful run restores it too");

        let unenforced = Connection::open_in_memory().unwrap();
        unenforced
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        assert_eq!(enforcement(&unenforced), 0);
        apply_forward_migrations(&unenforced, SYNTH, 3).unwrap();
        assert_eq!(
            enforcement(&unenforced),
            0,
            "a caller that never opted in is never switched on"
        );
    }

    #[test]
    fn failed_step_rolls_back_to_last_good_stamp() {
        const POISON: &[MigrationStep] = &[
            MigrationStep {
                version: 1,
                name: "base",
                body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
            },
            MigrationStep {
                version: 2,
                name: "add_b",
                body: MigrationBody::Sql("CREATE TABLE b (x INTEGER);"),
            },
            MigrationStep {
                version: 3,
                name: "poison",
                body: MigrationBody::Sql("SYNTAX ERROR;"),
            },
        ];
        let conn = Connection::open_in_memory().unwrap();
        seed_at_one(&conn);

        let err = apply_forward_migrations(&conn, POISON, 3).unwrap_err();
        match err {
            DbError::MigrationStepFailed {
                version, name, at, ..
            } => {
                assert_eq!(version, 3);
                assert_eq!(name, "poison");
                assert_eq!(at, 2, "error names the last-good stamp");
            }
            other => panic!("expected MigrationStepFailed, got {other:?}"),
        }
        // step 2 committed (its own transaction), step 3 rolled back, stamp at 2
        assert_eq!(stamp(&conn), 2);
        assert!(table_exists(&conn, "b").unwrap());
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 0, "poisoned step left no row");
    }

    #[test]
    fn missing_registry_step_refuses() {
        // registry skips version 2 → the gap must be refused, not skipped
        const GAPPY: &[MigrationStep] = &[
            MigrationStep {
                version: 1,
                name: "base",
                body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
            },
            MigrationStep {
                version: 3,
                name: "c",
                body: MigrationBody::Sql("CREATE TABLE c (x INTEGER);"),
            },
        ];
        let conn = Connection::open_in_memory().unwrap();
        let err = apply_forward_migrations(&conn, GAPPY, 3).unwrap_err();
        assert!(matches!(err, DbError::MissingMigrationStep { version: 2 }));
        // step 1 committed, stamp at 1 — no silent gap-jump
        assert_eq!(stamp(&conn), 1);
    }

    #[test]
    fn production_registry_is_contiguous_and_matches_const() {
        for (i, step) in RUST_MIGRATIONS.iter().enumerate() {
            assert_eq!(
                step.version,
                u32::try_from(i + 1).unwrap(),
                "registry must be contiguous from 1"
            );
        }
        assert_eq!(
            RUST_MIGRATIONS.last().unwrap().version,
            RUST_SCHEMA_VERSION,
            "production registry tip must equal RUST_SCHEMA_VERSION"
        );
    }

    #[test]
    fn apply_rust_migrations_creates_full_schema_at_current() {
        let conn = Connection::open_in_memory().unwrap();
        let out = apply_rust_migrations(&conn).unwrap();
        assert_eq!(
            out,
            MigrationOutcome::Applied {
                from: 0,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp(&conn), RUST_SCHEMA_VERSION);
        for t in [
            table::EXCHANGES,
            table::ERC20_TOKENS,
            table::POOLS,
            table::LIQUIDITY_POSITIONS,
        ] {
            assert!(table_exists(&conn, t).unwrap(), "{t} should exist");
        }
        // second open is a no-op
        assert_eq!(
            apply_rust_migrations(&conn).unwrap(),
            MigrationOutcome::AlreadyCurrent {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    // ── the open gate refuses an unmigrated file (ADR-112 D11) ──────

    /// The connection factory the open paths pass — mirrors
    /// `pragma::apply_open_pragmas`.
    fn primed(path: &Path) -> Result<Connection, DbError> {
        let conn = Connection::open(path)?;
        crate::pragma::apply_open_pragmas(&conn)?;
        Ok(conn)
    }

    /// A Rust-owned file stamped at `stamp`: a fresh-standalone `ensure_schema`
    /// applies the full DDL + the private stamp, then the stamp is overwritten
    /// to simulate a DB produced by an older (or newer) binary.
    fn rust_owned_file_at(path: &Path, stamp: u32) {
        let conn = Connection::open(path).unwrap();
        crate::migrate::ensure_schema(&conn).unwrap();
        conn.execute_batch(&format!(
            "DELETE FROM {SCHEMA_VERSION_TABLE}; \
             INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES ({stamp});"
        ))
        .unwrap();
    }

    fn stamp_in(path: &Path) -> u32 {
        let conn = Connection::open(path).unwrap();
        read_schema_version(&conn).unwrap()
    }

    #[test]
    fn open_of_a_stale_rust_owned_db_refuses_migration_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION - 1);

        let err = ensure_schema_at_open(&path, false, primed).unwrap_err();
        assert!(
            matches!(
                err,
                DbError::MigrationRequired { current, required }
                    if current == RUST_SCHEMA_VERSION - 1 && required == RUST_SCHEMA_VERSION
            ),
            "an ordinary open must refuse an unmigrated file, got {err:?}"
        );
        assert_eq!(
            stamp_in(&path),
            RUST_SCHEMA_VERSION - 1,
            "the refusing open wrote nothing"
        );
    }

    #[test]
    fn open_ahead_stamp_refuses_with_exact_text_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ahead.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION + 1);

        let err = ensure_schema_at_open(&path, false, primed).unwrap_err();
        assert_eq!(
            format!("{err}"),
            format!(
                "the binary is older than the database (schema {} > binary {RUST_SCHEMA_VERSION})",
                RUST_SCHEMA_VERSION + 1
            )
        );
        assert_eq!(
            stamp_in(&path),
            RUST_SCHEMA_VERSION + 1,
            "no silent write-ahead"
        );
    }

    #[test]
    fn open_at_the_current_stamp_is_the_steady_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION);

        let (_conn, state) = ensure_schema_at_open(&path, false, primed).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    #[test]
    fn explicit_upgrade_migrates_the_stale_file_then_open_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION - 1);

        assert_eq!(
            upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap(),
            UpgradeOutcome::Migrated {
                from: RUST_SCHEMA_VERSION - 1,
                to: RUST_SCHEMA_VERSION,
            }
        );
        assert_eq!(stamp_in(&path), RUST_SCHEMA_VERSION);

        let (_conn, state) = ensure_schema_at_open(&path, false, primed).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    #[test]
    fn public_open_paths_refuse_ahead_and_serve_current() {
        let dir = tempfile::tempdir().unwrap();

        let current = dir.path().join("current.db");
        rust_owned_file_at(&current, RUST_SCHEMA_VERSION);
        let (_db, state) = crate::connection::DegenbotDb::open(&current).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        let (_held, state) = crate::held_read::HeldRead::open(&current).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );

        // ahead → both public open paths refuse with SchemaAhead, never writing.
        let ahead = dir.path().join("ahead.db");
        rust_owned_file_at(&ahead, RUST_SCHEMA_VERSION + 1);
        assert!(matches!(
            crate::connection::DegenbotDb::open(&ahead),
            Err(DbError::SchemaAhead { db, binary })
                if db == RUST_SCHEMA_VERSION + 1 && binary == RUST_SCHEMA_VERSION
        ));
        assert!(matches!(
            crate::held_read::HeldRead::open(&ahead),
            Err(DbError::SchemaAhead { .. })
        ));
        assert_eq!(stamp_in(&ahead), RUST_SCHEMA_VERSION + 1);

        // behind → both public open paths refuse with MigrationRequired.
        let behind = dir.path().join("behind.db");
        rust_owned_file_at(&behind, RUST_SCHEMA_VERSION - 1);
        assert!(matches!(
            crate::connection::DegenbotDb::open(&behind),
            Err(DbError::MigrationRequired { current, required })
                if current == RUST_SCHEMA_VERSION - 1 && required == RUST_SCHEMA_VERSION
        ));
        assert!(matches!(
            crate::held_read::HeldRead::open(&behind),
            Err(DbError::MigrationRequired { .. })
        ));
        assert_eq!(stamp_in(&behind), RUST_SCHEMA_VERSION - 1);
    }

    #[test]
    fn healed_db_open_runs_the_gate_as_already_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heal.db");
        crate::ops::create_new_database(&path).unwrap();

        // Production target: the open entry heals, then the gate runs on the
        // healed DB. The heal stamps RUST_SCHEMA_VERSION, so it is a no-op.
        let (conn, state) = crate::migrate::ensure_schema_at_open(&path, true, primed).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(read_schema_version(&conn).unwrap(), RUST_SCHEMA_VERSION);
        drop(conn);

        // A fresh probe confirms no pending work on the healed file.
        let probe = Connection::open(&path).unwrap();
        assert_eq!(
            apply_rust_migrations(&probe).unwrap(),
            MigrationOutcome::AlreadyCurrent {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    /// The retired projection tables a pre-v11 file could still hold: the
    /// classification evidence the cutover has to read before it drops them.
    fn retired_tables() -> Vec<String> {
        RETIRED_PROJECTION_TABLES.map(str::to_string).to_vec()
    }

    /// An old-version fixture: the current head's live tables plus whatever
    /// retired projection tables that stamp's steps had created, stamped behind
    /// the binary.
    fn old_version_file(path: &Path, stamp: u32, legacy: &[&str]) {
        let conn = Connection::open(path).unwrap();
        crate::migrate::ensure_schema(&conn).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        conn.execute_batch("DROP TABLE IF EXISTS exchange_scan_frontiers;")
            .unwrap();
        for ddl in legacy {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute_batch(&format!(
            "DELETE FROM {SCHEMA_VERSION_TABLE}; \
             INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES ({stamp});"
        ))
        .unwrap();
    }

    fn table_sql(conn: &Connection, name: &str) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            rusqlite::params![name],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// The v15 registry as that release shipped it: `RUN_REGISTRY_DDL`'s
    /// `stop_reason` CHECK carries no `cancelled`, so a fixture that installs it
    /// makes the v16 step prove its rebuild instead of finding a head-shaped table.
    const RUN_REGISTRY_V15_DROP: &str = "DROP TABLE IF EXISTS updater_run_registry;";

    /// The continuous-evidence relations a genuine v11 file does not carry: the
    /// v12 step creates them, so the fixture drops the head's copies.
    const CONTINUOUS_EVIDENCE_DROP: &str = "\
DROP TABLE IF EXISTS aave_v3_continuous_deltas;
DROP TABLE IF EXISTS aave_v3_continuous_frames;
DROP TABLE IF EXISTS aave_v3_continuous_cursor;
DROP TABLE IF EXISTS aave_v3_continuous_checkpoints;";

    fn table_names(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A v15 file stated an operator's cancel and a chunk cap that landed short
    /// identically. The v16 step widens the registry's vocabulary without touching
    /// a row: every terminal fact a v15 file recorded survives, and only then can
    /// the cancel state its own cause.
    #[test]
    fn a_v15_registry_admits_the_cancelled_stop_reason_after_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v15.db");
        crate::ops::create_new_database(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "DROP TABLE updater_run_registry;\n{RUN_REGISTRY_DDL}\n\
                 DELETE FROM {SCHEMA_VERSION_TABLE};\n\
                 INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (15);"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO updater_run_registry (projection_key, database_identity, \
                 lifecycle, stop_reason, disposition, record_origin, record_version, \
                 stopped_at_ms) VALUES ('aave-market:1', '/db/degenbot.db', 'stopped', \
                 'administrative_stop', 'clean', 'run_owned', 3, 2000)",
                [],
            )
            .unwrap();
            assert!(
                conn.execute(
                    "UPDATE updater_run_registry SET stop_reason = 'cancelled'",
                    [],
                )
                .is_err(),
                "a v15 registry cannot store the cancel's own discriminator"
            );
        }

        let maintenance = MaintenanceGuard::acquire(&path).unwrap();
        assert_eq!(
            upgrade_database(&maintenance).unwrap(),
            UpgradeOutcome::Migrated {
                from: 15,
                to: RUST_SCHEMA_VERSION
            }
        );
        drop(maintenance);

        let conn = Connection::open(&path).unwrap();
        let survived: (String, String, i64, i64) = conn
            .query_row(
                "SELECT stop_reason, lifecycle, record_version, stopped_at_ms \
                 FROM updater_run_registry WHERE projection_key = 'aave-market:1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (
                survived.0.as_str(),
                survived.1.as_str(),
                survived.2,
                survived.3
            ),
            ("administrative_stop", "stopped", 3, 2_000),
            "the rebuild copies every recorded terminal fact verbatim"
        );

        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        assert_eq!(
            table_sql(&conn, table::UPDATER_RUN_REGISTRY),
            table_sql(&fresh, table::UPDATER_RUN_REGISTRY),
            "the rebuilt registry states the head's own DDL"
        );

        conn.execute(
            "UPDATE updater_run_registry SET stop_reason = 'cancelled'",
            [],
        )
        .unwrap();
        let stored: String = conn
            .query_row("SELECT stop_reason FROM updater_run_registry", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            stored, "cancelled",
            "the upgraded registry stores the cancel's own cause"
        );
    }

    /// RRR2AK: a v22 release fixture gains the durable scan frontier table
    /// with the head's exact DDL and keeps the historical
    /// `exchanges.discovered_from_genesis` fact untouched.
    #[test]
    fn a_v22_file_gains_the_scan_frontier_and_preserves_discovery_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v22.db");
        old_version_file(&path, 22, &[]);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'exchange_scan_frontiers'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            0,
            "the v22 fixture starts without the v23 relation"
        );
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             last_update_block_hash, cursor_origin, factory, discovered_from_genesis) \
             VALUES (7, 8453, 'uniswap_v4', 1, 100, ?1, 'continuous', '0xf1', 1)",
            rusqlite::params![format!("0x{}", "11".repeat(32))],
        )
        .unwrap();
        drop(conn);

        assert_eq!(
            upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap(),
            UpgradeOutcome::Migrated {
                from: 22,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp_in(&path), RUST_SCHEMA_VERSION);

        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        let upgraded = Connection::open(&path).unwrap();
        assert_eq!(
            table_sql(&upgraded, "exchange_scan_frontiers"),
            table_sql(&fresh, "exchange_scan_frontiers"),
            "the v23 migration DDL equals the fresh head"
        );
        let preserved: (Option<i64>, Option<String>, Option<String>, Option<i64>) = upgraded
            .query_row(
                "SELECT discovered_from_genesis, last_update_block_hash, cursor_origin, \
                 last_update_block FROM exchanges WHERE id = 7",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        let expected_hash = format!("0x{}", "11".repeat(32));
        assert_eq!(preserved.0, Some(1));
        assert_eq!(preserved.1.as_deref(), Some(expected_hash.as_str()));
        assert_eq!(preserved.2.as_deref(), Some("continuous"));
        assert_eq!(preserved.3, Some(100));
    }

    #[test]
    fn every_old_version_fixture_upgrades_to_the_head_schema() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        let head_tables = table_names(&fresh);

        let fixtures: [(u32, &[&str]); 9] = [
            (3, &[]),
            (4, &[PROJECTION_PERSISTENCE_DDL]),
            (5, &[PROJECTION_PERSISTENCE_DDL, PROJECTION_CHECKPOINTS_DDL]),
            (
                7,
                &[
                    PROJECTION_PERSISTENCE_DDL,
                    PROJECTION_CHECKPOINTS_DDL,
                    PROJECTION_CHECKPOINT_RESUME_DDL,
                    PROJECTION_CHECKPOINT_FIDELITY_DDL,
                ],
            ),
            (10, &[]),
            (11, &[]),
            (15, &[RUN_REGISTRY_V15_DROP, RUN_REGISTRY_DDL]),
            (21, &[]),
            (22, &[]),
        ];
        for (stamp, legacy) in fixtures {
            let path = dir.path().join(format!("v{stamp}.db"));
            old_version_file(&path, stamp, legacy);
            let conn = Connection::open(&path).unwrap();
            if stamp == 11 {
                conn.execute_batch(CONTINUOUS_EVIDENCE_DROP).unwrap();
            } else if stamp == 15 {
                conn.execute(
                    "INSERT INTO updater_run_registry (projection_key, database_identity, \
                     lifecycle, stop_reason, disposition, record_origin, record_version, \
                     stopped_at_ms) VALUES ('aave-market:1', '/db/degenbot.db', 'stopped', \
                     'administrative_stop', 'clean', 'run_owned', 3, 2000)",
                    [],
                )
                .unwrap();
            } else if legacy.is_empty() && stamp < 12 {
                install_legacy_projection_schema(&conn).unwrap();
            }
            drop(conn);
            assert_eq!(
                upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap(),
                UpgradeOutcome::Migrated {
                    from: stamp,
                    to: RUST_SCHEMA_VERSION
                },
                "a v{stamp} file reaches the head"
            );
            assert_eq!(stamp_in(&path), RUST_SCHEMA_VERSION);

            let conn = Connection::open(&path).unwrap();
            assert_eq!(
                table_names(&conn),
                head_tables,
                "a v{stamp} file converges on the head's table set"
            );
            for name in &head_tables {
                assert_eq!(
                    table_sql(&conn, name),
                    table_sql(&fresh, name),
                    "a v{stamp} file carries the head's DDL for {name}"
                );
            }
            for retired in retired_tables() {
                assert!(
                    !head_tables.contains(&retired),
                    "{retired} is retired and must not be in the head"
                );
            }
            if stamp == 15 {
                let survived: (String, i64) = conn
                    .query_row(
                        "SELECT stop_reason, record_version FROM updater_run_registry \
                         WHERE projection_key = 'aave-market:1'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(
                    (survived.0.as_str(), survived.1),
                    ("administrative_stop", 3),
                    "the v15 row survives the registry rebuild verbatim"
                );
            }
        }
    }
}
