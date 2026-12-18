//! The Aave side of the position seam: a [`PositionObserver`] that reads one
//! account's position in one market out of the state this crate's updater
//! maintains.
//!
//! # The source is the updater's own state
//!
//! The rows are the ones [`crate::updater`] applies transactionally at chunk
//! boundaries, so a reading is only as fresh as the market's `last_update_block`
//! — which is exactly what the reading reports, and exactly what the caller's
//! [`Freshness`] requirement is checked against. A market the updater has never
//! advanced has no observation at all, so the read is refused as stale rather
//! than reported with a block it does not have.
//!
//! # Every fault is a refusal, never a value
//!
//! An unserved market, an account with no position, a contended read, and a row
//! that cannot be decoded are four different refusals: the first two are facts
//! about the request, the third is worth retrying, and the fourth reproduces
//! unchanged. None of them produces a reading, because a caller about to act on
//! a position cannot tell a fabricated one from a real one.

use std::collections::HashMap;
use std::sync::Arc;

use alloy::primitives::{Address, U256};
use degenbot_core::address_utils::address_to_checksum_string;
use degenbot_core::session_positions::{
    Freshness, HealthFactor, PositionIdentity, PositionObserver, PositionReading, PositionRefusal,
};
use degenbot_db::read_session::{
    AaveAccountSnapshot, AavePositionRead, AavePositionReader, Observation, ObservationProvider,
    Policy, ReadError,
};
use degenbot_db::{DbError, DegenbotDb};
use degenbot_price::{AavePriceOracle, PriceError};
use degenbot_rpc::provider::AlloyProvider;
use thiserror::Error;

use crate::analysis;

/// The price source a position read values its market against.
///
/// A price is not a position fact: it belongs to the oracle the market names, at
/// a block, and the read of it happens outside the read transaction — the same
/// shape the chain observation takes. WHICH oracle that is, though, is part of
/// the position's own cut: the address arrives here from the transaction that
/// read the position, so a `PriceOracleUpdated` committing after it can never
/// price a position it never reached. A reader holding no source answers no
/// prices, and the analysis refuses the first valuable leg it cannot price,
/// naming the asset: an unpriceable position is a refusal, never a ratio built
/// on a made-up unit price.
pub trait AavePriceSource: Send + Sync {
    /// Prices for `assets` in the market's own base currency, keyed by the
    /// stored address strings the analysis keys on, read from `oracle_address`
    /// at `block`.
    ///
    /// `oracle_address` is the market's registered oracle as the position's own
    /// read resolved it, never a lookup of the source's own.
    ///
    /// # Errors
    ///
    /// [`PriceSourceRefusal`] when the oracle prices no such asset, or when the
    /// read itself failed.
    fn prices(
        &self,
        oracle_address: &str,
        assets: &[String],
        block: u64,
    ) -> Result<HashMap<String, U256>, PriceSourceRefusal>;
}

/// Why a price source could not value a position.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PriceSourceRefusal {
    /// The market registers no price oracle, so nothing can price its assets.
    ///
    /// The reader answers this from the position's own cut, before any source is
    /// asked: an address is what a source prices against, and this market gives
    /// it none.
    #[error("the market names no price oracle")]
    NoOracle,
    /// The oracle answered no price for these assets.
    #[error("no oracle price for {assets:?}")]
    Unpriced {
        /// The assets the oracle left unpriceable.
        assets: Vec<Address>,
    },
    /// The read failed: a retry may clear it.
    #[error("the price source failed: {reason}")]
    Fault {
        /// The fault, in the source's own words.
        reason: String,
    },
    /// A stored asset address is not an address: the row reproduces unchanged.
    #[error("the stored asset address {asset} is not an address: {reason}")]
    CorruptAsset {
        /// The stored value.
        asset: String,
        /// The parse refusal.
        reason: String,
    },
    /// The oracle answered a price for an address that was never requested.
    #[error("the oracle answered an unexpected asset {address}")]
    UnexpectedPrice {
        /// The unexpected address.
        address: Address,
    },
}

impl PriceSourceRefusal {
    /// The refusal a caller acts on: an unpriced asset reproduces unchanged,
    /// while a failed read is the one a retry can clear.
    fn refuse(self, identity: PositionIdentity) -> PositionRefusal {
        match self {
            Self::Fault { reason } => PositionRefusal::TransientRead { identity, reason },
            other => PositionRefusal::UnreadablePosition {
                identity,
                reason: other.to_string(),
            },
        }
    }
}

/// The market's own price oracle, read at the block the position's reading
/// reports.
///
/// Prices are taken at the reading's own block rather than at the head, so a
/// valuation cannot value a position at one instant against prices from another.
/// An endpoint that cannot answer for that block refuses the read instead of
/// substituting a fresher price.
pub struct OraclePriceSource {
    provider: Arc<AlloyProvider>,
}

impl OraclePriceSource {
    /// The source reading `provider`'s chain: it prices whichever oracle address
    /// a position's own read hands it, and holds no database to consult for a
    /// second opinion that read never saw.
    #[must_use]
    pub const fn new(provider: Arc<AlloyProvider>) -> Self {
        Self { provider }
    }
}

impl AavePriceSource for OraclePriceSource {
    fn prices(
        &self,
        oracle_address: &str,
        assets: &[String],
        block: u64,
    ) -> Result<HashMap<String, U256>, PriceSourceRefusal> {
        let oracle =
            AavePriceOracle::new(oracle_address, Arc::clone(&self.provider)).map_err(|error| {
                PriceSourceRefusal::Fault {
                    reason: format!(
                        "the market's price oracle {oracle_address} is unusable: {error}"
                    ),
                }
            })?;
        let mut by_address: HashMap<Address, String> = HashMap::with_capacity(assets.len());
        for asset in assets {
            let address =
                asset
                    .parse::<Address>()
                    .map_err(|error| PriceSourceRefusal::CorruptAsset {
                        asset: asset.clone(),
                        reason: error.to_string(),
                    })?;
            by_address.insert(address, asset.clone());
        }
        let requested: Vec<Address> = by_address.keys().copied().collect();
        let batch = degenbot_core::runtime::get_runtime()
            .block_on(oracle.fetch_prices(&requested, Some(block)));
        let prices = match batch.complete() {
            Ok(prices) => prices,
            Err(PriceError::Unpriced { assets }) => {
                return Err(PriceSourceRefusal::Unpriced { assets })
            }
            Err(other) => {
                return Err(PriceSourceRefusal::Fault {
                    reason: other.to_string(),
                })
            }
        };
        let mut valued: HashMap<String, U256> = HashMap::with_capacity(prices.len());
        for (address, price) in prices {
            let Some(stored) = by_address.get(&address) else {
                return Err(PriceSourceRefusal::UnexpectedPrice { address });
            };
            valued.insert(stored.clone(), price);
        }
        let missing: Vec<Address> = requested
            .into_iter()
            .filter(|address| {
                by_address
                    .get(address)
                    .is_none_or(|stored| !valued.contains_key(stored))
            })
            .collect();
        if !missing.is_empty() {
            return Err(PriceSourceRefusal::Unpriced { assets: missing });
        }
        Ok(valued)
    }
}

/// The decision-facing position reader a position-acting consumer admits
/// through: every read is a `RequireCurrent` read of the market's Aave state
/// (ADR-112 D7 activation), judged against a FRESH chain observation this
/// observer acquires at the read — outside the transaction, like every
/// acquisition. The observation is the read's own: a work admission's pin states
/// the anchor and status that admission judged, and never stands in for it.
///
/// This is the composition the strategy session's boot installs. Exploratory
/// position show and offline analysis keep the `Observe` reader beside it
/// ([`AavePositionReader::read`] / [`AavePositionObserver`]): only work that
/// acts on a position pays the updater requirement, and only work that acts on
/// a position is refused when no healthy continuous updater exists.
pub struct AaveCurrentPositionObserver<P> {
    observer: AavePositionObserver,
    provider: P,
}

impl<P> AaveCurrentPositionObserver<P> {
    /// The current-state observer over `db`'s Aave V3 state, acquiring its
    /// chain evidence from `provider` at every read and valuing each market
    /// against the oracle `prices` reads.
    ///
    /// The source is part of the composition rather than an option on it: work
    /// that acts on a position needs the ratio, so a decision-facing reader
    /// that cannot price could only ever refuse. [`AavePositionObserver`] is
    /// the exploratory door for a reader holding none.
    #[must_use]
    pub fn with_price_source(
        db: Arc<DegenbotDb>,
        provider: P,
        prices: Arc<dyn AavePriceSource>,
    ) -> Self {
        Self {
            observer: AavePositionObserver::with_price_source(db, prices),
            provider,
        }
    }
}

impl<P: ObservationProvider + Send + Sync> PositionObserver for AaveCurrentPositionObserver<P> {
    fn read_position(
        &self,
        identity: &PositionIdentity,
        freshness: &Freshness,
    ) -> Result<PositionReading, PositionRefusal> {
        let observation = degenbot_core::runtime::get_runtime()
            .block_on(Observation::acquire(&self.provider))
            .map_err(|error| PositionRefusal::TransientRead {
                identity: *identity,
                reason: format!(
                    "the current-state chain observation could not be acquired: {error}"
                ),
            })?;
        self.observer
            .read_position_current(identity, freshness, observation)
    }
}

/// The Aave V3 position reader.
///
/// Holds the typed read-session factory and nothing else: no cache, no default,
/// and no market table of its own — the market a position names is resolved
/// from the database on every read, so a market the updater activates
/// mid-session is served without this observer learning anything about it.
#[derive(Clone)]
pub struct AavePositionObserver {
    reads: AavePositionReader,
    prices: Option<Arc<dyn AavePriceSource>>,
}

impl AavePositionObserver {
    /// The observer over `db`'s Aave V3 state, holding no price source: a
    /// position carrying value refuses for want of a price.
    /// [`Self::with_price_source`] is the wiring that can answer one.
    #[must_use]
    pub fn new(db: Arc<DegenbotDb>) -> Self {
        Self {
            reads: AavePositionReader::new(db),
            prices: None,
        }
    }

    /// The same observer, valuing each market against the oracle `prices`
    /// reads.
    #[must_use]
    pub fn with_price_source(db: Arc<DegenbotDb>, prices: Arc<dyn AavePriceSource>) -> Self {
        Self {
            reads: AavePositionReader::new(db),
            prices: Some(prices),
        }
    }
}

impl PositionObserver for AavePositionObserver {
    fn read_position(
        &self,
        identity: &PositionIdentity,
        freshness: &Freshness,
    ) -> Result<PositionReading, PositionRefusal> {
        // The chain is part of the key and the row's own chain is part of the
        // lookup, so a position cannot be answered for by another chain's rows.
        let chain_id = stored_chain_id(identity)?;
        // One transaction covers the market resolution, the freshness decision,
        // and the account's rows: the reading is one cut of the updater's
        // state, and a read that refuses on freshness never touches an account
        // row. The prices follow the cut, outside it.
        self.finish(
            self.reads.read(
                chain_id,
                &address_to_checksum_string(&identity.market()),
                |position| cut_in(position, identity, freshness),
            ),
            identity,
            classify_read,
        )
    }
}

impl AavePositionObserver {
    /// The strategy-facing current-state read (ADR-112 D7 activation): the
    /// same one-transaction position read, admitted as a `RequireCurrent` read
    /// of the market's Aave state before any row is read.
    ///
    /// `observation` is the caller-acquired chain evidence — no RPC runs inside
    /// the transaction. When no healthy continuous updater admits the market,
    /// the read refuses before touching an account row instead of downgrading
    /// to an observe read.
    ///
    /// # Errors
    ///
    /// The refusals [`PositionObserver::read_position`] answers with, plus a
    /// retryable [`PositionRefusal::TransientRead`] carrying the current-state
    /// refusal verbatim when the market's status does not admit a current read
    /// or the evidence is stale: restoring the updater is what makes the retry
    /// answer.
    pub fn read_position_current(
        &self,
        identity: &PositionIdentity,
        freshness: &Freshness,
        observation: Observation,
    ) -> Result<PositionReading, PositionRefusal> {
        let chain_id = stored_chain_id(identity)?;
        self.finish(
            self.reads.read_current(
                chain_id,
                &address_to_checksum_string(&identity.market()),
                observation,
                |position| cut_in(position, identity, freshness),
            ),
            identity,
            classify_current,
        )
    }

    /// Value one position cut — classify the read refusal, then price and
    /// value the cut — so both read doors share the valuation order.
    fn finish(
        &self,
        cut: Result<Result<PositionCut, PositionRefusal>, ReadError>,
        identity: &PositionIdentity,
        classify_error: fn(&ReadError, PositionIdentity) -> PositionRefusal,
    ) -> Result<PositionReading, PositionRefusal> {
        let cut = cut.map_err(|error| classify_error(&error, *identity))??;
        let prices = price_map(self.prices.as_deref(), &cut, *identity)?;
        value_position(&cut, &prices, identity)
    }
}

/// The one position cut, taken inside the observer's read transaction.
///
/// The market resolves first, and the freshness decision comes straight after
/// it: a caller that cannot use this observation should not cost three more
/// queries to find out. Only the account's own read — user, collateral, debt,
/// and collateral configuration — follows. The body is policy-generic because
/// the exploratory and the current door share it exactly: a file-backed read of
/// either kind joins shared maintenance participation for its whole closure.
fn cut_in<P: Policy>(
    position: &AavePositionRead<'_, P>,
    identity: &PositionIdentity,
    freshness: &Freshness,
) -> Result<Result<PositionCut, PositionRefusal>, ReadError> {
    let Some(market) = position.market() else {
        return Ok(Err(PositionRefusal::MarketNotServed {
            identity: *identity,
        }));
    };

    let observed_block =
        match observed_block_from_column(market.last_update_block, identity, *freshness) {
            Ok(block) => block,
            Err(refusal) => return Ok(Err(refusal)),
        };
    if !freshness.accepts(Some(observed_block)) {
        return Ok(Err(PositionRefusal::StaleObservation {
            identity: *identity,
            observed_block: Some(observed_block),
            required: *freshness,
        }));
    }

    let Some(account) = position.account(&address_to_checksum_string(&identity.account()))? else {
        return Ok(Err(PositionRefusal::UnknownPosition {
            identity: *identity,
        }));
    };
    Ok(Ok(PositionCut {
        observed_block,
        oracle_address: position.oracle_address()?,
        account,
    }))
}

/// What one position cut resolved, minus the prices: the block the reading
/// reports, the oracle address the market registered at that instant, and the
/// account's own rows.
///
/// The oracle address is a fact of the cut, not a lookup a valuation makes
/// afterwards: read inside the same transaction as the rows, it cannot be the
/// oracle a later `PriceOracleUpdated` installed.
struct PositionCut {
    observed_block: u64,
    oracle_address: Option<String>,
    account: AaveAccountSnapshot,
}

/// The stored `aave_v3_markets.chain_id` for an identity: a chain id that
/// does not fit the signed column is a corrupt identity, never a market this
/// session merely does not serve.
fn stored_chain_id(identity: &PositionIdentity) -> Result<i64, PositionRefusal> {
    i64::try_from(identity.chain_id()).map_err(|_| PositionRefusal::UnreadablePosition {
        identity: *identity,
        reason: format!(
            "chain id {} does not fit the stored signed 64-bit column",
            identity.chain_id()
        ),
    })
}

/// The market's stored update block as its observation: `None` is a market
/// never advanced; a negative value is a corrupt row and refuses rather than
/// reading as never-advanced.
fn observed_block_from_column(
    block: Option<i64>,
    identity: &PositionIdentity,
    freshness: Freshness,
) -> Result<u64, PositionRefusal> {
    let Some(block) = block else {
        return Err(PositionRefusal::StaleObservation {
            identity: *identity,
            observed_block: None,
            required: freshness,
        });
    };
    u64::try_from(block).map_err(|_| PositionRefusal::UnreadablePosition {
        identity: *identity,
        reason: format!("market last_update_block {block} is negative"),
    })
}

impl PositionCut {
    /// The distinct underlying addresses the account's legs name — exactly the
    /// assets a valuation has to price, and nothing else.
    fn assets(&self) -> Vec<String> {
        let mut assets: Vec<String> = self
            .account
            .collateral_positions()
            .iter()
            .map(|position| position.underlying_address.clone())
            .chain(
                self.account
                    .debt_positions()
                    .iter()
                    .map(|position| position.underlying_address.clone()),
            )
            .collect();
        assets.sort_unstable();
        assets.dedup();
        assets
    }
}

/// The prices this read values its cut with, from the configured source.
///
/// No source answers an empty map rather than a unit price: the analysis then
/// refuses the first valuable leg it cannot price, naming the asset. A source
/// with no oracle address to price against refuses here, before it is asked.
fn price_map(
    source: Option<&dyn AavePriceSource>,
    cut: &PositionCut,
    identity: PositionIdentity,
) -> Result<HashMap<String, U256>, PositionRefusal> {
    let Some(source) = source else {
        return Ok(HashMap::new());
    };
    let Some(oracle_address) = cut.oracle_address.as_deref() else {
        return Err(PriceSourceRefusal::NoOracle.refuse(identity));
    };
    source
        .prices(oracle_address, &cut.assets(), cut.observed_block)
        .map_err(|refusal| refusal.refuse(identity))
}

/// The valuation a caller acts on: the account's own rows against the prices its
/// market's oracle answered at the reading's block.
///
/// This is the same pure analysis the market-wide report runs, so a
/// per-position reading and the report cannot disagree about one account, and
/// an unpriced leg refuses here in the same words.
fn value_position(
    cut: &PositionCut,
    prices: &HashMap<String, U256>,
    identity: &PositionIdentity,
) -> Result<PositionReading, PositionRefusal> {
    let summary = analysis::analyze_user_position(
        cut.account.user(),
        cut.account.collateral_positions(),
        cut.account.debt_positions(),
        cut.account.collateral_config(),
        Some(prices),
    )
    .map_err(|error| PositionRefusal::UnreadablePosition {
        identity: *identity,
        reason: error.to_string(),
    })?;
    Ok(PositionReading::new(
        *identity,
        cut.observed_block,
        health_factor(summary.health_factor_ratio),
    ))
}

/// Whether a `SQLite` failure is one a retry may clear.
///
/// A contended, interrupted, or I/O-bound read is transient; a schema or
/// statement fault reproduces unchanged. Reporting the second as retryable
/// would send a caller into a retry loop that can only end the same way.
fn is_retryable_sqlite(error: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(failure, _) = error else {
        return false;
    };
    // A busy handler reports an EXTENDED code; the primary code is the low byte.
    let primary = failure.extended_code & 0xFF;
    matches!(primary, code if code == rusqlite::ffi::SQLITE_BUSY
        || code == rusqlite::ffi::SQLITE_LOCKED
        || code == rusqlite::ffi::SQLITE_IOERR
        || code == rusqlite::ffi::SQLITE_INTERRUPT)
}

/// The typed refusal a read-session failure turns into: the substrate's own
/// classification when the read failed underneath it, and an unreadable
/// position for the session faults that reproduce unchanged.
fn classify_read(error: &ReadError, identity: PositionIdentity) -> PositionRefusal {
    match error {
        ReadError::Db(db) => classify(db, identity),
        other => PositionRefusal::UnreadablePosition {
            identity,
            reason: other.to_string(),
        },
    }
}

/// The typed refusal a failed current-state admission turns into: the policy's
/// own refusal verbatim, in the one arm a caller retries — restoring the
/// continuous updater is what makes the retry answer, so reporting this as a
/// permanent read fault would strand a recoverable state.
fn classify_current(error: &ReadError, identity: PositionIdentity) -> PositionRefusal {
    match error {
        ReadError::Refused { .. } | ReadError::ObservationStale { .. } => {
            PositionRefusal::TransientRead {
                identity,
                reason: error.to_string(),
            }
        }
        other => classify_read(other, identity),
    }
}

/// The typed refusal a substrate failure turns into.
fn classify(error: &DbError, identity: PositionIdentity) -> PositionRefusal {
    let reason = error.to_string();
    match &error {
        DbError::Sqlite(sqlite) if is_retryable_sqlite(sqlite) => {
            PositionRefusal::TransientRead { identity, reason }
        }
        DbError::Io(_) => PositionRefusal::TransientRead { identity, reason },
        _ => PositionRefusal::UnreadablePosition { identity, reason },
    }
}

/// The risk ratio the analysis computed, carried exactly as it computed it.
///
/// [`HealthFactor::NoDebt`] is its own variant rather than a zero: the analysis
/// reports no ratio for an account with no debt, and a zero ratio means
/// LIQUIDATABLE, so collapsing the two would fabricate a liquidation out of an
/// empty position. A ratio the analysis did compute is reported verbatim: a
/// reading that re-derived it from a rendered float would report the float's
/// rounding as the position's.
const fn health_factor(ratio: Option<U256>) -> HealthFactor {
    match ratio {
        Some(ratio) => HealthFactor::Ratio(ratio),
        None => HealthFactor::NoDebt,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify, is_retryable_sqlite, observed_block_from_column, stored_chain_id,
        PriceSourceRefusal,
    };
    use alloy::primitives::{Address, U256};
    use degenbot_core::session_positions::{
        Freshness, HealthFactor, PositionIdentity, PositionRefusal,
    };
    use degenbot_db::DbError;

    fn identity() -> PositionIdentity {
        PositionIdentity::new(1, Address::ZERO, Address::ZERO)
    }

    fn sqlite(code: i32) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
    }

    /// A contended read is the fault a retry clears, and it is reported with its
    /// EXTENDED code (a busy handler that timed out on a snapshot reads
    /// `SQLITE_BUSY_SNAPSHOT`), so the classification takes the primary code out
    /// of the low byte rather than comparing the whole number. A statement or
    /// constraint fault reproduces unchanged and must not be reported as
    /// retryable.
    #[test]
    fn a_contended_sqlite_fault_is_retryable_and_a_statement_fault_is_not() {
        assert!(is_retryable_sqlite(&sqlite(rusqlite::ffi::SQLITE_BUSY)));
        assert!(is_retryable_sqlite(&sqlite(
            rusqlite::ffi::SQLITE_BUSY_SNAPSHOT
        )));
        assert!(is_retryable_sqlite(&sqlite(rusqlite::ffi::SQLITE_IOERR)));
        assert!(!is_retryable_sqlite(&sqlite(rusqlite::ffi::SQLITE_ERROR)));
        assert!(!is_retryable_sqlite(&sqlite(
            rusqlite::ffi::SQLITE_CONSTRAINT
        )));
        assert!(!is_retryable_sqlite(&sqlite(
            rusqlite::ffi::SQLITE_CANTOPEN
        )));
        assert!(!is_retryable_sqlite(&rusqlite::Error::QueryReturnedNoRows));
    }

    /// A corrupt stored asset address reproduces unchanged: advertising it as
    /// transient sends a caller into a retry loop that can never clear it.
    #[test]
    fn a_corrupt_stored_asset_address_is_not_retryable() {
        let identity = identity();
        let refusal = PriceSourceRefusal::CorruptAsset {
            asset: "not-an-address".to_string(),
            reason: "bad hex".to_string(),
        }
        .refuse(identity);
        assert!(matches!(
            refusal,
            PositionRefusal::UnreadablePosition { .. }
        ));
        assert!(!refusal.is_retryable());
        let unexpected = PriceSourceRefusal::UnexpectedPrice {
            address: Address::repeat_byte(0x11),
        }
        .refuse(identity);
        assert!(!unexpected.is_retryable());
    }

    /// A chain id past the signed column is a corrupt identity, not an unserved
    /// market; a negative stored update block is unreadable, not never-advanced.
    #[test]
    fn a_lossy_stored_identity_cast_is_unreadable_not_absent() {
        let wide = PositionIdentity::new(u64::MAX, Address::ZERO, Address::ZERO);
        let chain = stored_chain_id(&wide);
        assert!(matches!(
            chain,
            Err(PositionRefusal::UnreadablePosition { .. })
        ));
        let block = observed_block_from_column(Some(-1), &identity(), Freshness::Any);
        assert!(matches!(
            block,
            Err(PositionRefusal::UnreadablePosition { .. })
        ));
        let never = observed_block_from_column(None, &identity(), Freshness::Any);
        assert!(matches!(
            never,
            Err(PositionRefusal::StaleObservation {
                observed_block: None,
                ..
            })
        ));
    }

    #[test]
    fn classify_keeps_cantopen_permanent() {
        let refusal = classify(
            &DbError::Sqlite(sqlite(rusqlite::ffi::SQLITE_CANTOPEN)),
            identity(),
        );
        assert!(!refusal.is_retryable());
    }

    /// The refusal a substrate fault maps into, and the one property a caller
    /// acts on: which of them a retry can fix.
    #[test]
    fn a_substrate_fault_maps_to_a_typed_refusal() {
        let identity = identity();
        let transient = super::classify(
            &DbError::Sqlite(sqlite(rusqlite::ffi::SQLITE_BUSY)),
            identity,
        );
        assert!(transient.is_retryable());
        assert!(matches!(transient, PositionRefusal::TransientRead { .. }));

        let unreadable = super::classify(
            &DbError::Sqlite(sqlite(rusqlite::ffi::SQLITE_ERROR)),
            identity,
        );
        assert!(!unreadable.is_retryable());
        assert!(matches!(
            unreadable,
            PositionRefusal::UnreadablePosition { .. }
        ));
    }

    /// The reading reports the ratio the analysis computed, in the analysis's
    /// own fixed point, and an account with no debt is `NoDebt` rather than a
    /// zero ratio that would read as liquidatable.
    #[test]
    fn a_health_factor_is_carried_and_no_debt_is_never_a_zero() {
        let carried = U256::from(1_500_000_000_000_000_001u64);
        assert_eq!(super::health_factor(None), HealthFactor::NoDebt);
        assert_eq!(
            super::health_factor(Some(carried)),
            HealthFactor::Ratio(carried)
        );
        assert_eq!(
            super::health_factor(Some(U256::ZERO)),
            HealthFactor::Ratio(U256::ZERO)
        );
        assert!(super::health_factor(Some(U256::ZERO)).is_liquidatable());
        assert!(!super::health_factor(None).is_liquidatable());
    }
}
