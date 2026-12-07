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
/// a block, and it is acquired outside the read transaction — the same shape the
/// chain observation takes. A reader holding no source answers no prices, and
/// the analysis refuses the first valuable leg it cannot price, naming the
/// asset: an unpriceable position is a refusal, never a ratio built on a
/// made-up unit price.
pub trait AavePriceSource: Send + Sync {
    /// Prices for `assets` in the market's own base currency, keyed by the
    /// stored address strings the analysis keys on, read from the oracle
    /// `market_id` names at `block`.
    ///
    /// # Errors
    ///
    /// [`PriceSourceRefusal`] when the market names no oracle, when the oracle
    /// prices no such asset, or when the read itself failed.
    fn prices(
        &self,
        market_id: i64,
        assets: &[String],
        block: u64,
    ) -> Result<HashMap<String, U256>, PriceSourceRefusal>;
}

/// Why a price source could not value a position.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PriceSourceRefusal {
    /// The market registers no price oracle, so nothing can price its assets.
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
    db: Arc<DegenbotDb>,
    provider: Arc<AlloyProvider>,
}

impl OraclePriceSource {
    /// The source over `db`'s registered oracle address, reading through
    /// `provider`.
    #[must_use]
    pub const fn new(db: Arc<DegenbotDb>, provider: Arc<AlloyProvider>) -> Self {
        Self { db, provider }
    }
}

impl AavePriceSource for OraclePriceSource {
    fn prices(
        &self,
        market_id: i64,
        assets: &[String],
        block: u64,
    ) -> Result<HashMap<String, U256>, PriceSourceRefusal> {
        let oracle_address = self
            .db
            .fetch_aave_oracle_address(market_id)
            .map_err(|error| PriceSourceRefusal::Fault {
                reason: format!("the market's price oracle could not be read: {error}"),
            })?
            .ok_or(PriceSourceRefusal::NoOracle)?;
        let oracle =
            AavePriceOracle::new(&oracle_address, Arc::clone(&self.provider)).map_err(|error| {
                PriceSourceRefusal::Fault {
                    reason: format!(
                        "the market's price oracle {oracle_address} is unusable: {error}"
                    ),
                }
            })?;
        let mut by_address: HashMap<Address, String> = HashMap::with_capacity(assets.len());
        for asset in assets {
            let address = asset
                .parse::<Address>()
                .map_err(|error| PriceSourceRefusal::Fault {
                    reason: format!("the stored asset address {asset} is not an address: {error}"),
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
        Ok(prices
            .into_iter()
            .filter_map(|(address, price)| {
                by_address
                    .get(&address)
                    .map(|stored| (stored.clone(), price))
            })
            .collect())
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
    reads: AavePositionReader,
    provider: P,
    prices: Option<Arc<dyn AavePriceSource>>,
}

impl<P> AaveCurrentPositionObserver<P> {
    /// The current-state observer over `db`'s Aave V3 state, acquiring its
    /// chain evidence from `provider` at every read.
    ///
    /// It holds no price source, so every position carrying value refuses for
    /// want of a price: a reader that cannot price a market reports no ratio
    /// for it. [`Self::with_price_source`] is the wiring that can.
    #[must_use]
    pub fn new(db: Arc<DegenbotDb>, provider: P) -> Self {
        Self {
            reads: AavePositionReader::new(db),
            provider,
            prices: None,
        }
    }

    /// The same observer, valuing each market against the oracle `prices`
    /// reads.
    #[must_use]
    pub fn with_price_source(
        db: Arc<DegenbotDb>,
        provider: P,
        prices: Arc<dyn AavePriceSource>,
    ) -> Self {
        Self {
            reads: AavePositionReader::new(db),
            provider,
            prices: Some(prices),
        }
    }
}

impl<P: ObservationProvider + Send + Sync> PositionObserver for AaveCurrentPositionObserver<P> {
    fn read_position(
        &self,
        identity: &PositionIdentity,
        freshness: &Freshness,
    ) -> Result<PositionReading, PositionRefusal> {
        let Some(chain_id) = i64::try_from(identity.chain_id()).ok() else {
            return Err(PositionRefusal::MarketNotServed {
                identity: *identity,
            });
        };
        let observation = degenbot_core::runtime::get_runtime()
            .block_on(Observation::acquire(&self.provider))
            .map_err(|error| PositionRefusal::TransientRead {
                identity: *identity,
                reason: format!(
                    "the current-state chain observation could not be acquired: {error}"
                ),
            })?;
        let cut = self
            .reads
            .read_current(
                chain_id,
                &address_to_checksum_string(&identity.market()),
                observation,
                |position| cut_in(position, identity, freshness),
            )
            .map_err(|error| classify_current(&error, *identity))??;
        let prices = price_map(self.prices.as_deref(), &cut, *identity)?;
        value_position(&cut, &prices, identity)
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
        let Some(chain_id) = i64::try_from(identity.chain_id()).ok() else {
            return Err(PositionRefusal::MarketNotServed {
                identity: *identity,
            });
        };
        // One transaction covers the market resolution, the freshness decision,
        // and the account's rows: the reading is one cut of the updater's
        // state, and a read that refuses on freshness never touches an account
        // row. The prices follow the cut, outside it.
        let cut = self
            .reads
            .read(
                chain_id,
                &address_to_checksum_string(&identity.market()),
                |position| cut_in(position, identity, freshness),
            )
            .map_err(|error| classify_read(&error, *identity))??;
        let prices = price_map(self.prices.as_deref(), &cut, *identity)?;
        value_position(&cut, &prices, identity)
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
        let Some(chain_id) = i64::try_from(identity.chain_id()).ok() else {
            return Err(PositionRefusal::MarketNotServed {
                identity: *identity,
            });
        };
        let cut = self
            .reads
            .read_current(
                chain_id,
                &address_to_checksum_string(&identity.market()),
                observation,
                |position| cut_in(position, identity, freshness),
            )
            .map_err(|error| classify_current(&error, *identity))??;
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

    let Some(observed_block) = market
        .last_update_block
        .and_then(|block| u64::try_from(block).ok())
    else {
        return Ok(Err(PositionRefusal::StaleObservation {
            identity: *identity,
            observed_block: None,
            required: *freshness,
        }));
    };
    if !freshness.accepts(Some(observed_block)) {
        return Ok(Err(PositionRefusal::StaleObservation {
            identity: *identity,
            observed_block: Some(observed_block),
            required: *freshness,
        }));
    }

    let market_id = market.id;
    let Some(account) = position.account(&address_to_checksum_string(&identity.account()))? else {
        return Ok(Err(PositionRefusal::UnknownPosition {
            identity: *identity,
        }));
    };
    Ok(Ok(PositionCut {
        observed_block,
        market_id,
        account,
    }))
}

/// What one position cut resolved, minus the prices: the block the reading
/// reports, the market whose oracle must price it, and the account's own rows.
struct PositionCut {
    observed_block: u64,
    market_id: i64,
    account: AaveAccountSnapshot,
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
/// refuses the first valuable leg it cannot price, naming the asset.
fn price_map(
    source: Option<&dyn AavePriceSource>,
    cut: &PositionCut,
    identity: PositionIdentity,
) -> Result<HashMap<String, U256>, PositionRefusal> {
    let Some(source) = source else {
        return Ok(HashMap::new());
    };
    source
        .prices(cut.market_id, &cut.assets(), cut.observed_block)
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
    let health_factor = health_factor(summary.health_factor, *identity)?;
    Ok(PositionReading::new(
        *identity,
        cut.observed_block,
        health_factor,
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
        || code == rusqlite::ffi::SQLITE_INTERRUPT
        || code == rusqlite::ffi::SQLITE_CANTOPEN)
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

/// The typed refusal a substrate failure turns into.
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

/// The fixed-point risk ratio the analysis reports as a float.
///
/// [`HealthFactor::NoDebt`] is its own variant rather than a zero: the analysis
/// reports no health factor for an account with no debt, and a zero ratio means
/// LIQUIDATABLE, so collapsing the two would fabricate a liquidation out of an
/// empty position. A non-finite or negative ratio is refused rather than
/// rounded, because there is no honest fixed-point value to report for it.
fn health_factor(
    health_factor: Option<f64>,
    identity: PositionIdentity,
) -> Result<HealthFactor, PositionRefusal> {
    let Some(health_factor) = health_factor else {
        return Ok(HealthFactor::NoDebt);
    };
    let scaled = health_factor * 1e18;
    if !scaled.is_finite() || scaled < 0.0 {
        return Err(PositionRefusal::UnreadablePosition {
            identity,
            reason: format!("non-finite health factor {health_factor}"),
        });
    }
    U256::from_str_radix(&format!("{scaled:.0}"), 10)
        .map(HealthFactor::Ratio)
        .map_err(|error| PositionRefusal::UnreadablePosition {
            identity,
            reason: format!("health factor {health_factor} is not a representable ratio: {error}"),
        })
}

#[cfg(test)]
mod tests {
    #![expect(clippy::expect_used)]

    use super::is_retryable_sqlite;
    use alloy::primitives::{Address, U256};
    use degenbot_core::session_positions::{HealthFactor, PositionIdentity, PositionRefusal};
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
        assert!(!is_retryable_sqlite(&rusqlite::Error::QueryReturnedNoRows));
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

    /// A risk ratio the analysis could not state as a real number is refused, and
    /// an account with no debt is `NoDebt` rather than a zero ratio that would
    /// read as liquidatable.
    #[test]
    fn a_health_factor_is_scaled_or_refused_and_never_invented() {
        let identity = identity();
        assert_eq!(
            super::health_factor(None, identity).expect("no debt is a position"),
            HealthFactor::NoDebt
        );
        assert_eq!(
            super::health_factor(Some(1.5), identity).expect("a finite ratio scales"),
            HealthFactor::Ratio(U256::from(1_500_000_000_000_000_000u64))
        );
        for unrepresentable in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert!(
                matches!(
                    super::health_factor(Some(unrepresentable), identity),
                    Err(PositionRefusal::UnreadablePosition { .. })
                ),
                "a non-finite or negative health factor has no honest fixed-point value"
            );
        }
    }
}
