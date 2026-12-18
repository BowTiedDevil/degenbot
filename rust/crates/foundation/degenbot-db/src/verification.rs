//! Durable liquidity-verification pass records (ADR-111 D13/D14).
//!
//! A verification gate's GREEN is evidence only if it outlives the run that
//! produced it: a pass states which pass ran, at which block, over which scope,
//! and when. The first-run pass over inherited data is that record — it marks a
//! previously backfilled database trustworthy — and its absence is what makes
//! the next run take the pass again.
//!
//! A DIVERGENT record is written by the same door before a suspect map stops a
//! run, so the difference a pass found survives the process that found it.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;

/// The verification-pass relation.
pub use crate::schema::table::LIQUIDITY_VERIFICATION_PASSES as TABLE;

/// The relation's DDL: the head schema's copy and the v15 migration step's copy
/// are one source, so a fresh file and an upgraded file cannot state different
/// tables.
pub const VERIFICATION_PASSES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS liquidity_verification_passes (\n\
\tid INTEGER NOT NULL,\n\
\tchain_id INTEGER NOT NULL,\n\
\tkind VARCHAR(32) NOT NULL,\n\
\tscope VARCHAR(128) NOT NULL,\n\
\tblock_number INTEGER NOT NULL,\n\
\tverified_at_ms INTEGER NOT NULL,\n\
\toutcome VARCHAR(16) NOT NULL,\n\
\tdivergence_count INTEGER NOT NULL,\n\
\treport TEXT,\n\
\tPRIMARY KEY (id),\n\
\tCHECK (kind IN ('first_run_inherited', 'periodic_full')),\n\
\tCHECK (outcome IN ('green', 'divergent')),\n\
\tCHECK (divergence_count >= 0)\n\
);\n\
CREATE INDEX IF NOT EXISTS ix_liquidity_verification_passes_scope ON liquidity_verification_passes (chain_id, kind, id);\n\
";

/// Which pass a record states (ADR-111 D13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationPassKind {
    /// The ONE full pass a run takes over the map it inherited, before its first
    /// commit, because the deltas that built that map were never gated.
    FirstRunInherited,
    /// A full pass a run's cadence (or its completion) asked for.
    PeriodicFull,
}

impl VerificationPassKind {
    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FirstRunInherited => "first_run_inherited",
            Self::PeriodicFull => "periodic_full",
        }
    }

    /// The inverse of [`Self::as_str`]; `None` for a spelling the schema refuses.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "first_run_inherited" => Some(Self::FirstRunInherited),
            "periodic_full" => Some(Self::PeriodicFull),
            _ => None,
        }
    }
}

/// What a pass's comparison found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationPassOutcome {
    /// Every compared map equalled chain truth.
    Green,
    /// At least one compared map differed; the row's `report` states the exact
    /// differences.
    Divergent,
}

impl VerificationPassOutcome {
    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Divergent => "divergent",
        }
    }

    /// The inverse of [`Self::as_str`]; `None` for a spelling the schema refuses.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "green" => Some(Self::Green),
            "divergent" => Some(Self::Divergent),
            _ => None,
        }
    }
}

/// One recorded verification pass: which pass, at which block, over which scope,
/// and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationPass {
    /// The chain the compared maps belong to.
    pub chain_id: i64,
    /// Which pass this record states.
    pub kind: VerificationPassKind,
    /// The compared scope (`chain:1` for the whole chain's committed map).
    pub scope: String,
    /// The block every compared map was read against.
    pub block_number: u64,
    /// When the pass finished, in Unix milliseconds.
    pub verified_at_ms: i64,
    /// Whether the comparison found a difference.
    pub outcome: VerificationPassOutcome,
    /// How many named differences the comparison stated (`0` on GREEN).
    pub divergence_count: u32,
    /// The exact differences, rendered for the operator who decides next.
    pub report: Option<String>,
}

impl VerificationPass {
    /// The whole-chain scope a pool family's pass covers.
    #[must_use]
    pub fn chain_scope(chain_id: i64) -> String {
        format!("chain:{chain_id}")
    }

    /// Whether this record is the trust mark a backfilled database earns.
    #[must_use]
    pub fn is_trust_mark(&self) -> bool {
        self.kind == VerificationPassKind::FirstRunInherited
            && self.outcome == VerificationPassOutcome::Green
    }
}

/// Record one pass on `conn`, returning the rowid it was written at.
///
/// # Errors
///
/// [`DbError::Sqlite`] when the insert fails, and [`DbError::Decode`] when a
/// block number does not fit the stored integer column.
pub(crate) fn record_on(conn: &Connection, pass: &VerificationPass) -> Result<i64, DbError> {
    let block = crate::integer_column::integer_column(pass.block_number).map_err(|_| {
        DbError::Decode(format!(
            "verify block {} does not fit i64",
            pass.block_number
        ))
    })?;
    conn.execute(
        "INSERT INTO liquidity_verification_passes \
         (chain_id, kind, scope, block_number, verified_at_ms, outcome, divergence_count, report) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            pass.chain_id,
            pass.kind.as_str(),
            pass.scope,
            block,
            pass.verified_at_ms,
            pass.outcome.as_str(),
            i64::from(pass.divergence_count),
            pass.report,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

#[expect(clippy::needless_pass_by_value)]
fn conversion_failure(
    index: usize,
    column: &str,
    kind: rusqlite::types::Type,
    detail: String,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        kind,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{column}: {detail}"),
        )),
    )
}

fn decode(row: &rusqlite::Row<'_>) -> Result<VerificationPass, rusqlite::Error> {
    let kind_text: String = row.get("kind")?;
    let kind = VerificationPassKind::parse(&kind_text).ok_or_else(|| {
        conversion_failure(
            1,
            "kind",
            rusqlite::types::Type::Text,
            format!("unknown verification pass kind {kind_text:?}"),
        )
    })?;
    let block_raw: i64 = row.get("block_number")?;
    let block_number = u64::try_from(block_raw).map_err(|_| {
        conversion_failure(
            3,
            "block_number",
            rusqlite::types::Type::Integer,
            format!("negative block_number {block_raw}"),
        )
    })?;
    let outcome_text: String = row.get("outcome")?;
    let outcome = VerificationPassOutcome::parse(&outcome_text).ok_or_else(|| {
        conversion_failure(
            5,
            "outcome",
            rusqlite::types::Type::Text,
            format!("unknown verification pass outcome {outcome_text:?}"),
        )
    })?;
    let divergence_raw: i64 = row.get("divergence_count")?;
    let divergence_count = u32::try_from(divergence_raw).map_err(|_| {
        conversion_failure(
            6,
            "divergence_count",
            rusqlite::types::Type::Integer,
            format!("divergence_count {divergence_raw} is outside u32"),
        )
    })?;
    Ok(VerificationPass {
        chain_id: row.get("chain_id")?,
        kind,
        scope: row.get("scope")?,
        block_number,
        verified_at_ms: row.get("verified_at_ms")?,
        outcome,
        divergence_count,
        report: row.get("report")?,
    })
}

const SELECT_ROW: &str = "SELECT chain_id, kind, scope, block_number, verified_at_ms, outcome, \
                          divergence_count, report FROM liquidity_verification_passes";

/// The latest pass of `kind` recorded for `chain_id`, or `None` when the chain
/// has none.
///
/// # Errors
///
/// [`DbError::Sqlite`] when the query fails.
pub(crate) fn latest_on(
    conn: &Connection,
    chain_id: i64,
    kind: VerificationPassKind,
) -> Result<Option<VerificationPass>, DbError> {
    let sql = format!("{SELECT_ROW} WHERE chain_id = ?1 AND kind = ?2 ORDER BY id DESC LIMIT 1");
    Ok(conn
        .query_row(&sql, params![chain_id, kind.as_str()], decode)
        .optional()?)
}

/// The trust mark: the latest GREEN first-run pass over `chain_id`'s inherited
/// map, or `None` while the chain's inherited map has never read back.
///
/// # Errors
///
/// [`DbError::Sqlite`] when the query fails.
pub(crate) fn trust_mark_on(
    conn: &Connection,
    chain_id: i64,
) -> Result<Option<VerificationPass>, DbError> {
    let sql = format!(
        "{SELECT_ROW} WHERE chain_id = ?1 AND kind = ?2 AND outcome = ?3 ORDER BY id DESC LIMIT 1"
    );
    Ok(conn
        .query_row(
            &sql,
            params![
                chain_id,
                VerificationPassKind::FirstRunInherited.as_str(),
                VerificationPassOutcome::Green.as_str()
            ],
            decode,
        )
        .optional()?)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn pass(kind: VerificationPassKind, outcome: VerificationPassOutcome) -> VerificationPass {
        VerificationPass {
            chain_id: 1,
            kind,
            scope: VerificationPass::chain_scope(1),
            block_number: 42,
            verified_at_ms: 1_000,
            outcome,
            divergence_count: u32::from(matches!(outcome, VerificationPassOutcome::Divergent)),
            report: None,
        }
    }

    fn empty() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(VERIFICATION_PASSES_DDL).unwrap();
        conn
    }

    #[test]
    fn corrupt_stored_pass_columns_are_refused_not_defaulted() {
        let cases = [
            ("unknown_kind", "ghost", "green", 42_i64, 0_i64),
            ("negative_block", "periodic_full", "green", -1, 0),
            ("unknown_outcome", "periodic_full", "ghost", 42, 0),
            ("negative_divergence", "periodic_full", "green", 42, -1),
        ];
        for (label, kind, outcome, block, divergence) in cases {
            let conn = empty();
            conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
                .unwrap();
            conn.execute(
                "INSERT INTO liquidity_verification_passes \
                 (chain_id, kind, scope, block_number, verified_at_ms, outcome, \
                  divergence_count, report) VALUES (1, ?1, 'chain:1', ?2, 1000, ?3, ?4, NULL)",
                params![kind, block, outcome, divergence],
            )
            .unwrap();
            let result = conn
                .query_row(&format!("{SELECT_ROW} WHERE id = 1"), [], decode)
                .map_err(DbError::Sqlite);
            assert!(
                matches!(result, Err(DbError::Sqlite(_))),
                "{label}: a corrupt stored column must refuse, got {result:?}"
            );
        }
    }

    #[test]
    fn a_recorded_pass_reads_back_as_the_scope_it_states() {
        let conn = empty();
        let recorded = pass(
            VerificationPassKind::FirstRunInherited,
            VerificationPassOutcome::Green,
        );
        let id = record_on(&conn, &recorded).unwrap();
        assert_eq!(id, 1);
        assert_eq!(
            latest_on(&conn, 1, VerificationPassKind::FirstRunInherited).unwrap(),
            Some(recorded.clone())
        );
        assert_eq!(
            trust_mark_on(&conn, 1).unwrap(),
            Some(recorded),
            "a green first-run pass IS the trust mark"
        );
    }

    #[test]
    fn a_divergent_first_run_pass_is_not_a_trust_mark() {
        let conn = empty();
        record_on(
            &conn,
            &pass(
                VerificationPassKind::FirstRunInherited,
                VerificationPassOutcome::Divergent,
            ),
        )
        .unwrap();
        assert_eq!(trust_mark_on(&conn, 1).unwrap(), None);
        assert_eq!(
            latest_on(&conn, 1, VerificationPassKind::FirstRunInherited)
                .unwrap()
                .map(|pass| pass.outcome),
            Some(VerificationPassOutcome::Divergent),
            "the difference a pass found stays readable"
        );
    }

    #[test]
    fn a_periodic_pass_is_not_the_trust_mark() {
        let conn = empty();
        record_on(
            &conn,
            &pass(
                VerificationPassKind::PeriodicFull,
                VerificationPassOutcome::Green,
            ),
        )
        .unwrap();
        assert_eq!(trust_mark_on(&conn, 1).unwrap(), None);
    }

    #[test]
    fn the_latest_pass_of_a_kind_wins() {
        let conn = empty();
        record_on(
            &conn,
            &pass(
                VerificationPassKind::FirstRunInherited,
                VerificationPassOutcome::Divergent,
            ),
        )
        .unwrap();
        let later = VerificationPass {
            block_number: 99,
            ..pass(
                VerificationPassKind::FirstRunInherited,
                VerificationPassOutcome::Green,
            )
        };
        record_on(&conn, &later).unwrap();
        assert_eq!(
            latest_on(&conn, 1, VerificationPassKind::FirstRunInherited)
                .unwrap()
                .map(|pass| pass.block_number),
            Some(99)
        );
        assert_eq!(
            trust_mark_on(&conn, 1)
                .unwrap()
                .map(|pass| pass.block_number),
            Some(99)
        );
    }
}
