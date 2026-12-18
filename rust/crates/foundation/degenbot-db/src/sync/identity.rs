use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ops::canonical_database_path;
use crate::sync::error::{SyncError, SyncField};

/// Which projection family a scope belongs to, on one canonical database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProjectionFamily {
    /// One Aave v3 market (its `aave_v3_markets.id`).
    AaveMarket(i64),
    /// One exchange's pool family on one chain (`exchanges.id`).
    PoolExchange {
        /// The chain the pools live on.
        chain_id: i64,
        /// The `exchanges.id` the pools belong to.
        exchange_id: i64,
    },
}

impl ProjectionFamily {
    /// The registry key and lock-filename fragment of this family.
    #[must_use]
    pub fn key(self) -> String {
        match self {
            Self::AaveMarket(market_id) => format!("aave-market:{market_id}"),
            Self::PoolExchange {
                chain_id,
                exchange_id,
            } => format!("pool-exchange:{chain_id}:{exchange_id}"),
        }
    }

    /// The sibling-filename suffix of this family's fence, appended to the
    /// database's own file name.
    #[must_use]
    pub fn lock_suffix(self) -> String {
        match self {
            Self::AaveMarket(market_id) => format!(".aave-market-{market_id}.lock"),
            Self::PoolExchange {
                chain_id,
                exchange_id,
            } => format!(".pool-exchange-{chain_id}-{exchange_id}.lock"),
        }
    }

    /// Parse the key this family produces.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when `key` is not a projection-family key.
    pub fn parse(key: &str) -> Result<Self, SyncError> {
        let parts: Vec<&str> = key.split(':').collect();
        let number = |value: &str| {
            value.parse::<i64>().map_err(|_| SyncError::Unknown {
                field: SyncField::ProjectionKey,
                value: key.to_string(),
            })
        };
        match parts.as_slice() {
            ["aave-market", market_id] => Ok(Self::AaveMarket(number(market_id)?)),
            ["pool-exchange", chain_id, exchange_id] => Ok(Self::PoolExchange {
                chain_id: number(chain_id)?,
                exchange_id: number(exchange_id)?,
            }),
            _ => Err(SyncError::Unknown {
                field: SyncField::ProjectionKey,
                value: key.to_string(),
            }),
        }
    }
}

/// One projection scope: a family member on one canonical database identity.
///
/// Every lock path and registry key derives from this identity, so two
/// spellings of one database file (`..` segments, a symlink alias) name one
/// scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProjectionId {
    database: PathBuf,
    family: ProjectionFamily,
}

impl ProjectionId {
    /// The scope of one Aave market.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] when the database's identity cannot be resolved.
    pub fn aave_market(database: &Path, market_id: i64) -> Result<Self, SyncError> {
        Self::new(database, ProjectionFamily::AaveMarket(market_id))
    }

    /// The scope of one exchange's pools on one chain.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] when the database's identity cannot be resolved.
    pub fn pool_exchange(
        database: &Path,
        chain_id: i64,
        exchange_id: i64,
    ) -> Result<Self, SyncError> {
        Self::new(
            database,
            ProjectionFamily::PoolExchange {
                chain_id,
                exchange_id,
            },
        )
    }

    fn new(database: &Path, family: ProjectionFamily) -> Result<Self, SyncError> {
        Ok(Self {
            database: canonical_database_path(database)?,
            family,
        })
    }

    /// The canonical database file this scope belongs to.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// This scope's family and member id.
    #[must_use]
    pub const fn family(&self) -> ProjectionFamily {
        self.family
    }

    /// The registry key of this scope.
    #[must_use]
    pub fn key(&self) -> String {
        self.family.key()
    }

    /// This scope's exclusive fence: a sibling of the database file, so the
    /// fence travels with the file it guards.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        crate::ops::sibling_with_suffix(&self.database, &self.family.lock_suffix())
    }
}

impl fmt::Display for ProjectionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} on {}",
            self.family.key(),
            self.database.display()
        )
    }
}

/// A writer acquisition's identity, minted at acquisition and never derived
/// from a cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId(u64);

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The splitmix64 finalizer: the mixing that keeps two processes' minted ids
/// apart when they start in the same clock tick.
const fn mix(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl RunId {
    /// Mint a run identity that no other acquisition of this process, and no
    /// acquisition of another live process, shares.
    #[must_use]
    pub fn mint() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
            });
        let counter = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        Self(mix(nanos ^ pid.rotate_left(32) ^ counter) >> 1)
    }

    /// A stored identity read back from the registry.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The identity as stored.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "runid-{:016x}", self.0)
    }
}

/// A writer epoch, minted per acquisition and compare-and-swapped with the
/// [`RunId`]: a superseded writer is caught even when its fence was recreated
/// under the same run identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WriterEpoch(u64);

static EPOCH_COUNTER: AtomicU64 = AtomicU64::new(1);

impl WriterEpoch {
    /// The next epoch of this process.
    #[must_use]
    pub fn next() -> Self {
        Self(EPOCH_COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    /// A stored epoch read back from the registry.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The epoch as stored.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for WriterEpoch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "epoch-{}", self.0)
    }
}
