//! Schema constants and the embedded DDL for the fresh-standalone open path.
//!
//! The schema is the consolidated DDL the Alembic head produces, captured as
//! `CREATE TABLE IF NOT EXISTS` (idempotent — safe to re-assert on the
//! fresh-standalone path). The DDL here and in the `schema_*.sql` files is the
//! canonical shape: big-int columns are `VARCHAR(78)` (the decimal string of
//! an EVM value), addresses are `VARCHAR(42)` checksum strings, V4
//! `pool_hash` is `VARCHAR(66)` 0x-hex.

/// The embedded full-schema DDL, applied ONLY on the fresh-standalone open path
/// (a `cargo add degenbot-db` consumer's own empty file). A legacy DB carrying
/// the `alembic_version` marker table is never touched by this — see
/// [`crate::migrate::ensure_schema`].
///
/// The v25 target carries the v24 exchange-sync read model (the
/// `exchange_sync_status` view in `schema_v25.sql` over the subject union,
/// using the benchmark-selected covering
/// `ix_pool_sync_cursors_exchange_summary (exchange_id, state, snapshot_block,
/// synced_through_block)` index (replacing the redundant coverage index) and
/// the subject-table exchange attribution indexes `pools.exchange_id` /
/// `pool_managers.exchange_id`, with managed pools keeping
/// `managed_pools.manager_id`) plus the v25 legacy adoption
/// baseline/provenance/resolution surface. The selection is recorded against
/// the immutable `v24-mandatory` arm in
/// `benches/v24_sync_status_benchmark.json`. v26 adds the
/// `contention_lost` stop-reason discriminator.
///
/// The continuous-evidence relations live in their own DDL file so the head and
/// the v12 migration step (`MigrationStep` 12) share one source: a fresh file
/// and an upgraded v11 file cannot state different tables.
pub const SCHEMA_HEAD: &str = concat!(
    include_str!("schema_head.sql"),
    include_str!("schema_v25.sql"),
    include_str!("continuous_evidence.sql")
);

/// The private Rust-owned schema-version stamp, written to
/// `_degenbot_db_schema_version` on the fresh-standalone, cutover, and heal
/// paths so Rust-owned schema bumps are tracked independently of Alembic.
///
/// # Bump ritual (mechanical — three steps, in this order)
///
/// 1. **Bump this constant** (`RUST_SCHEMA_VERSION = N + 1`).
/// 2. **Append the step** to [`crate::migrations::RUST_MIGRATIONS`]: a
///    [`crate::migrations::MigrationStep`] with `version = N + 1` and the
///    typed body that upgrades schema `N` to `N + 1` — plain `ALTER`/DDL
///    SQL, or a step whose work is code (v10's cursor-state classification,
///    v11's cursor cutover).
///    The registry must stay contiguous from `1` —
///    `apply_forward_migrations` refuses a gap with
///    [`crate::error::DbError::MissingMigrationStep`].
/// 3. **Extend the release matrix** (ADR-052 D5): add the `N`-stamped fixture
///    so the explicit upgrade → current chain is proven for the prior release.
///
/// Only [`crate::ops::upgrade_database`] applies pending steps (ADR-112 D11),
/// under its exclusive maintenance fence; an ordinary open of a file behind
/// this constant refuses [`crate::error::DbError::MigrationRequired`], and a
/// binary older than the DB refuses
/// [`crate::error::DbError::SchemaAhead`], each writing nothing.
pub const RUST_SCHEMA_VERSION: u32 = 26;

/// Name of the private Rust-owned schema stamp table.
pub const SCHEMA_VERSION_TABLE: &str = "_degenbot_db_schema_version";

/// Which position table a `ScaledToken` event applies to (mirrors the
/// `CollateralMintEvent`/`DebtMintEvent` dispatch in the Python `_process_
/// scaled_token_operation`).
///
/// The vocabulary lives here, not in the write substrate, because it names a
/// schema fact — which of the two position relations a balance belongs to — and
/// a read-only projection reader must be able to name that relation without
/// compiling the writer (ADR-070).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ScaledTokenPosition {
    /// `aave_v3_collateral_positions` (aToken Mint/Burn/BalanceTransfer).
    Collateral,
    /// `aave_v3_debt_positions` (vToken Mint/Burn).
    Debt,
}

impl ScaledTokenPosition {
    /// Every position relation, in the schema's table order.
    pub const ALL: &'static [Self] = &[Self::Collateral, Self::Debt];

    /// The literal table name (compile-time-dispatched; no injection surface).
    #[must_use]
    pub const fn table(self) -> &'static str {
        match self {
            Self::Collateral => table::AAVE_V3_COLLATERAL_POSITIONS,
            Self::Debt => table::AAVE_V3_DEBT_POSITIONS,
        }
    }

    /// The literal `balance`/`last_index` column pair (identical across both
    /// tables — `(balance VARCHAR(78) NOT NULL, last_index VARCHAR(78))`).
    #[must_use]
    pub const fn balance_col(self) -> &'static str {
        "balance"
    }

    #[must_use]
    pub const fn last_index_col(self) -> &'static str {
        "last_index"
    }

    /// The stable text a checkpoint row states for this relation.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Collateral => "collateral",
            Self::Debt => "debt",
        }
    }

    /// The relation a checkpoint row's `position` column names.
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|position| position.code() == code)
    }
}

// ---------------------------------------------------------------------------
// Table-name constants used by SQL strings in this crate. Not every SQL
// literal uses them (`identity::SEQUENCED_TABLES`, `digest::MARKET_DIGEST_TABLES`,
// `snapshot.rs`, `migrations.rs` re-spell names), so a rename must sweep those
// literals too.
// ---------------------------------------------------------------------------

pub mod table {
    //! Canonical table names.

    use degenbot_pathfinding::PoolKind;

    pub const EXCHANGES: &str = "exchanges";
    pub const ERC20_TOKENS: &str = "erc20_tokens";
    pub const POOLS: &str = "pools";
    pub const LIQUIDITY_POSITIONS: &str = "liquidity_positions";
    pub const POOL_MANAGERS: &str = "pool_managers";
    pub const MANAGED_POOLS: &str = "managed_pools";

    /// The V4 pool identity record: one `(manager, pool_hash) -> managed pool`
    /// mapping per managed pool, written with its base row so the identity is
    /// resolvable BEFORE any detail row exists (ADR-119 D6).
    pub const MANAGED_POOL_IDENTITIES: &str = "managed_pool_identities";
    pub const UNISWAP_V4_POOLS: &str = "uniswap_v4_pools";
    pub const MANAGED_POOL_LIQUIDITY_POSITIONS: &str = "managed_pool_liquidity_positions";
    pub const UNISWAP_V3_POOLS: &str = "uniswap_v3_pools";

    /// The collateral leg of a market's scaled-token positions.
    pub const AAVE_V3_COLLATERAL_POSITIONS: &str = "aave_v3_collateral_positions";
    /// The debt leg of a market's scaled-token positions.
    pub const AAVE_V3_DEBT_POSITIONS: &str = "aave_v3_debt_positions";

    /// The LFJ (Trader Joe Liquidity Book) binned-pair subclass table. LFJ is
    /// the declared-but-unsupported `lfj_binned` family (ADR-059 D8): the table
    /// gives the persisted identity a home before any tier reads it.
    pub const LFJ_POOLS: &str = "lfj_pools";

    /// One current run record per projection scope (ADR-112 D6).
    pub const UPDATER_RUN_REGISTRY: &str = "updater_run_registry";

    /// The durable verification passes: which pass ran, at which block, over
    /// which scope, and when (ADR-111 D13/D14).
    pub const LIQUIDITY_VERIFICATION_PASSES: &str = "liquidity_verification_passes";

    /// The legacy-migration progress marker: how far the last apply pass got for
    /// one exchange. Telemetry only — resume is derived from the cursor rows, so a
    /// marker that outran its writes cannot skip a pool (card B8-SC1).
    pub const POOL_SYNC_MIGRATION_CHECKPOINTS: &str = "pool_sync_migration_checkpoints";

    /// The durable legacy sync preservation staging relation (schema v25,
    /// amended into the v24 target contract empty on fresh v24 files).
    pub const LEGACY_EXCHANGE_SYNC_EVIDENCE: &str = "legacy_exchange_sync_evidence";

    /// The per-subject legacy baseline adoption provenance membership.
    pub const LEGACY_BASELINE_SUBJECTS: &str = "legacy_baseline_subjects";

    /// The family-neutral managed-pool sync cursors: one snapshot +
    /// synced-through coordinate pair and sync state per managed pool
    /// (ADR-119).
    pub const POOL_SYNC_CURSORS: &str = "pool_sync_cursors";

    /// The Aave market projection rows: one per registered market, carrying the
    /// cursor triple and the continuous-eligibility columns the status read
    /// reports (ADR-111 D3, ADR-112 D8).
    pub const AAVE_V3_MARKETS: &str = "aave_v3_markets";

    /// The continuous sync branch cursor: one exact terminal (height, hash)
    /// pair per Aave market (ADR-111 D5/D7).
    pub const AAVE_V3_CONTINUOUS_CURSOR: &str = "aave_v3_continuous_cursor";

    /// The continuous sync block frames: one market-scoped terminal and parent
    /// identity per committed unfinalized block (ADR-111 D5).
    pub const AAVE_V3_CONTINUOUS_FRAMES: &str = "aave_v3_continuous_frames";

    /// The canonical deltas a frame owns, keyed by their per-frame sequence
    /// (ADR-111 D5).
    pub const AAVE_V3_CONTINUOUS_DELTAS: &str = "aave_v3_continuous_deltas";

    /// The baseline checkpoints the recovery base and the reaper select from
    /// (ADR-111 D5/D6).
    pub const AAVE_V3_CONTINUOUS_CHECKPOINTS: &str = "aave_v3_continuous_checkpoints";

    /// The subclass table names the schema admits: every V2/V3 species plus
    /// the declared-but-unsupported LFJ binned family (`lfj_pools`). The
    /// species manifest ([`crate::species`]) validates every non-V4 `table`
    /// against this set, so a manifest entry cannot name a table the DDL does
    /// not create.
    pub const V2_V3_SUBCLASS_TABLES: &[&str] = &[
        "uniswap_v2_pools",
        "sushiswap_v2_pools",
        "pancakeswap_v2_pools",
        "camelot_v2_pools",
        "swapbased_v2_pools",
        "aerodrome_v2_pools",
        "uniswap_v3_pools",
        "sushiswap_v3_pools",
        "pancakeswap_v3_pools",
        "aerodrome_v3_pools",
        "lfj_pools",
    ];

    /// The per-DEX subclass table for a V2/V3 `kind` discriminator.
    ///
    /// Returns `None` for `base`/non-subclass kinds (no subclass row).
    /// V4 has no V2/V3-style subclass table — it joins `uniswap_v4_pools`
    /// via the `managed_pools` polymorphic base, handled separately.
    ///
    /// Projects [`crate::species`] (ADR-059 D3) so the kind-to-table mapping
    /// has one home instead of a second hand-listed `match`.
    #[must_use]
    pub fn v2_v3_subclass_table(kind: &str) -> Option<&'static str> {
        crate::species::subclass_table_for_kind(kind)
    }

    /// `true` if `kind` is a V3 family discriminator
    /// (a `UniswapV3PoolTableBase` subclass polymorphic identity).
    ///
    /// Projects through the graph vocabulary's single kind table
    /// ([`PoolKind::try_from`]) — ADR-059 D1: the schema helper is a
    /// view of the taxonomy projection, not a second enumeration.
    #[must_use]
    pub fn is_v3_kind(kind: &str) -> bool {
        matches!(PoolKind::try_from(kind), Ok(PoolKind::V3))
    }

    /// `true` if `kind` is a V2 family discriminator.
    #[must_use]
    pub fn is_v2_kind(kind: &str) -> bool {
        matches!(PoolKind::try_from(kind), Ok(PoolKind::V2))
    }

    /// `true` if `kind` is a V4 discriminator (only `uniswap_v4` today — the
    /// `managed_pools` polymorphic base's `uniswap_v4` identity used by
    /// `uniswap_v4_pools`).
    #[must_use]
    pub fn is_v4_kind(kind: &str) -> bool {
        matches!(PoolKind::try_from(kind), Ok(PoolKind::V4))
    }

    /// `true` if `kind` is a declared-but-unsupported family discriminator
    /// (ADR-059 D8) — projected through the graph vocabulary's declared table,
    /// so the LFJ kind classifies loudly instead of vanishing. Every
    /// `is_v*_kind` helper is false for it by construction.
    #[must_use]
    pub fn is_lfj_kind(kind: &str) -> bool {
        PoolKind::is_declared_unsupported(kind)
    }
}

#[cfg(test)]
mod table_tests {
    //! ADR-059 D1 golden table: the graph vocabulary's kind table is the
    //! single source the schema helpers project through, and it covers exactly
    //! the species the schema admits. A taxonomy species added without a graph
    //! tag fails here instead of vanishing from every consumer's graph.
    use super::table::{is_lfj_kind, is_v2_kind, is_v3_kind, is_v4_kind, v2_v3_subclass_table};
    use degenbot_pathfinding::PoolKind;

    /// The golden projection, independent of the implementation: every
    /// `pools.kind` / `managed_pools.kind` string and its graph tag.
    const GOLDEN: &[(&str, PoolKind)] = &[
        ("uniswap_v2", PoolKind::V2),
        ("sushiswap_v2", PoolKind::V2),
        ("pancakeswap_v2", PoolKind::V2),
        ("aerodrome_v2", PoolKind::V2),
        ("camelot_v2", PoolKind::V2),
        ("swapbased_v2", PoolKind::V2),
        ("uniswap_v3", PoolKind::V3),
        ("sushiswap_v3", PoolKind::V3),
        ("pancakeswap_v3", PoolKind::V3),
        ("aerodrome_v3", PoolKind::V3),
        ("uniswap_v4", PoolKind::V4),
    ];

    #[test]
    fn kind_table_matches_the_golden_projection() {
        let actual: Vec<(&str, PoolKind)> = PoolKind::KNOWN_KINDS
            .iter()
            .map(|(name, kind)| (*name, *kind))
            .collect();
        assert_eq!(actual, GOLDEN);
    }

    #[test]
    fn schema_helpers_agree_with_the_projection() {
        for (kind, expected) in GOLDEN {
            assert_eq!(PoolKind::try_from(*kind), Ok(*expected));
            assert_eq!(is_v2_kind(kind), *expected == PoolKind::V2);
            assert_eq!(is_v3_kind(kind), *expected == PoolKind::V3);
            assert_eq!(is_v4_kind(kind), *expected == PoolKind::V4);
        }
    }

    #[test]
    fn every_kind_has_a_graph_tag_or_is_loudly_refused() {
        assert!(PoolKind::try_from("lfj_binned").is_err());
        assert!(PoolKind::try_from("").is_err());
    }

    #[test]
    fn lfj_kind_is_declared_but_unsupported() {
        // D8: the LFJ kind is declared in the graph vocabulary (so a DB row
        // classifies) without joining the supported graph roster.
        assert!(PoolKind::is_declared_unsupported("lfj_binned"));
        assert!(is_lfj_kind("lfj_binned"));
        assert!(!is_v2_kind("lfj_binned"));
        assert!(!is_v3_kind("lfj_binned"));
        assert!(!is_v4_kind("lfj_binned"));
        assert!(
            !PoolKind::KNOWN_KINDS
                .iter()
                .any(|(k, _)| *k == "lfj_binned"),
            "a declared-but-unsupported kind must not carry a graph tag"
        );
    }

    #[test]
    fn declared_unsupported_is_exactly_the_lfj_binned_pair() {
        // The whole taxonomy = the supported roster + the declared-unsupported
        // set, and nothing else: a kind is either admitted with a graph tag or
        // explicitly declared absent (ADR-059 D8) — never silently dropped.
        assert_eq!(PoolKind::DECLARED_UNSUPPORTED_KINDS, &["lfj_binned"]);
        for kind in PoolKind::DECLARED_UNSUPPORTED_KINDS {
            assert!(
                !PoolKind::KNOWN_KINDS.iter().any(|(k, _)| k == kind),
                "{kind} is declared unsupported but carries a graph tag"
            );
            assert!(PoolKind::try_from(*kind).is_err(), "{kind} parses");
        }
    }

    #[test]
    fn every_graph_family_carries_a_persisted_kind() {
        // The golden tripwire for adding a family: a new `PoolKind` variant
        // (reached through the canonical `ALL`) fails here until the taxonomy
        // gives it at least one persisted `kind` string. Adding a family
        // without touching this vocabulary is therefore a test failure, not a
        // silent gap in the roster every schema helper projects through.
        for family in PoolKind::ALL {
            assert!(
                PoolKind::KNOWN_KINDS
                    .iter()
                    .any(|(_, kind)| *kind == family),
                "family {family:?} has no persisted kind string"
            );
        }
    }

    #[test]
    fn u8_discriminants_are_dense_and_round_trip() {
        // The FFI (PyO3) route converts through these discriminants; the
        // pyclass binding matches on the raw u8, so the numbering must stay
        // dense from zero and round-trip exactly — a renumbered discriminant
        // would mistranslate a stale binding instead of failing loudly.
        for (family, index) in PoolKind::ALL.iter().zip(u8::MIN..) {
            assert_eq!(family.as_u8(), index, "discriminant drift on {family:?}");
            assert_eq!(PoolKind::from_u8(index), Some(*family));
            assert_eq!(PoolKind::from_u8(family.as_u8()), Some(*family));
        }
        assert_eq!(
            u8::try_from(PoolKind::ALL.len()).map(PoolKind::from_u8),
            Ok(None),
            "a discriminant past the taxonomy must refuse, never guess"
        );
    }

    #[test]
    fn every_subclass_species_has_a_graph_tag() {
        for (kind, _) in GOLDEN {
            if *kind == "uniswap_v4" {
                continue;
            }
            assert!(
                v2_v3_subclass_table(kind).is_some(),
                "{kind} lost its subclass table"
            );
            assert!(
                PoolKind::try_from(*kind).is_ok(),
                "{kind} lost its graph tag"
            );
        }
    }
}
