//! The fixture-only typed Aave seed capability: build the synthetic market a
//! recorded Aave capture replays against, without a raw connection in the
//! fixture tool.
//!
//! A recorded Aave capture is a run over a harness database that holds the
//! market row, the warm-boot contract rows, the `Forward` resume claim the run
//! proves before it reads any target, and the reserve set the run resolves
//! against. The generators that seed that database are fixture tooling, so this
//! capability compiles ONLY under the `sql-ledger` feature (default OFF): a
//! production build carries no synthetic-market door at all.
//!
//! [`AaveSeedWriter`] is the capability. It holds one write-capable
//! [`DegenbotDb`] plus one shared [`ParticipantGuard`] for its lifetime and
//! hands out neither: [`AaveSeedWriter::seed`] is ONE transaction over typed
//! seed values, so no partial synthetic state is ever visible — a seed that
//! fails part-way leaves the database exactly as it found it. No
//! `&Connection`, `&mut Connection`, `lock()`, transaction, SQL text, or
//! generic execute closure crosses this API.
//!
//! # What one seed states
//!
//! - [`AaveMarketSeed`] — the ACTIVE market row and its bootstrap stamp landing
//!   in one statement, so activation and the stamp cannot be observed apart.
//! - [`AaveContractSeed`] — one `aave_v3_contracts` row per warm-boot contract.
//! - [`AaveForwardCursor`] — the exact resume claim: a
//!   [`ChainAnchor`]'s block, claimed under the `forward` origin. The claim must
//!   anchor the market's own chain, and the stored
//!   `(last_update_block, last_update_block_hash, cursor_origin)` triple is
//!   read back and compared to the claim, so a seed cannot state a different
//!   position than the one it wrote.
//! - [`AaveReserveSeed`] — a reserve's three token rows, its aToken/vToken
//!   revisions, the optional GHO-vToken link, and the underlying's metadata.
//!
//! # The replay-seed codec's doors
//!
//! A committed seed is restored and re-dumped through the same codec that wrote
//! it: [`AaveSeedWriter::restore`] and [`AaveSeedWriter::dump`] are the
//! transactional doors over
//! [`crate::sql_ledger::restore_aave_seed_json`] /
//! [`crate::sql_ledger::dump_aave_seed_json`], and
//! [`AaveSeedWriter::claim_forward`] states the exact `Forward` position a
//! restored market's replay resumes from — validated against the chain the
//! restored row itself carries, then proved by reading the stored triple back.
//! A seed dumped after activation alone records a `cold_boot` stamp, so the
//! claim is the replay's own write, never a value the codec infers.
//!
//! # Not this capability's work
//!
//! A genuine run advances through the typed runners — [`CatchUpWriter`]
//! ([`crate::sync::continuous::catch_up`]) and the `run_aave_sync` driver above
//! it — and the fixture seed only builds the state a recorded run starts from.
//!
//! [`CatchUpWriter`]: crate::sync::continuous::CatchUpWriter

use std::path::{Path, PathBuf};

use alloy::primitives::Address;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection, OptionalExtension};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::{MaintenanceGuard, ParticipantGuard};
use crate::ops::canonical_database_path;

/// The one `aave_v3_markets` row a synthetic seed creates: an ACTIVE market
/// carrying its bootstrap stamp, so activation and the stamp land together.
const SYNTHETIC_MARKET_INSERT: &str =
    "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block) \
     VALUES (?1, ?2, 1, ?3)";

/// State a market's `Forward` resume claim — the numeric range end, its terminal
/// hash, and the origin — in one statement, the triple shape the catch-up
/// writer's own cursor write names.
const FORWARD_CURSOR_CLAIM: &str =
    "UPDATE aave_v3_markets SET last_update_block = ?1, last_update_block_hash = ?2, \
     cursor_origin = 'forward' WHERE id = ?3";

/// The triple a claim wrote, read back so the seed proves what it stated.
const FORWARD_CURSOR_READ: &str =
    "SELECT last_update_block, last_update_block_hash, cursor_origin \
     FROM aave_v3_markets WHERE id = ?1";

/// The chain a claim must belong to: a restored market's own row decides it, so
/// a claim can never anchor a block from another chain.
const MARKET_CHAIN_READ: &str = "SELECT chain_id FROM aave_v3_markets WHERE id = ?1";

/// A seed the capability cannot state: refused before any row is written.
fn unstatable_seed(message: String) -> DbError {
    DbError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

/// The exact `Forward` resume claim a synthetic market starts from: the anchor
/// of the block the recorded run resumes after, claimed as the `forward` origin.
///
/// The claim carries the anchor's whole identity — chain, height, hash, and the
/// parent link — so the seed can refuse an anchor from another chain, and the
/// writer proves the stored `(height, hash, forward)` triple is the one claimed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AaveForwardCursor {
    anchor: ChainAnchor,
}

impl AaveForwardCursor {
    /// The claim naming `anchor`'s block as the position a recorded run resumes
    /// after.
    #[must_use]
    pub const fn at(anchor: ChainAnchor) -> Self {
        Self { anchor }
    }

    /// The anchor the claim states.
    #[must_use]
    pub const fn anchor(&self) -> ChainAnchor {
        self.anchor
    }

    /// The claim `self` states for a market on `chain_id`: the storable height
    /// and the terminal hash at that height.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`] when the anchor belongs to another chain or its height is
    /// not a storable block number; a refused claim writes nothing.
    pub fn claim_for_chain(self, chain_id: i64) -> Result<AaveForwardClaim, DbError> {
        let anchor = self.anchor;
        if u64::try_from(chain_id).ok() != Some(anchor.chain_id()) {
            return Err(unstatable_seed(format!(
                "a forward claim anchors chain {}, not the market's chain {chain_id}",
                anchor.chain_id()
            )));
        }
        let height = i64::try_from(anchor.number()).map_err(|_| {
            unstatable_seed(format!(
                "the forward claim's height {} is not a storable block number",
                anchor.number()
            ))
        })?;
        Ok(AaveForwardClaim {
            height,
            hash: anchor.hash(),
        })
    }
}

/// The stored form of a fixture `Forward` claim: the numeric height, the terminal
/// hash at that height, and the `forward` origin every claim states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AaveForwardClaim {
    height: i64,
    hash: alloy::primitives::B256,
}

impl AaveForwardClaim {
    /// The storable height the claim states.
    #[must_use]
    pub const fn height(self) -> i64 {
        self.height
    }

    /// The terminal hash the claim states, in the row's own `0x…` form.
    #[must_use]
    pub fn hash_hex(self) -> String {
        alloy::hex::encode_prefixed(self.hash)
    }
}

/// The underlying token row's metadata a reserve seed states: the GHO reserve
/// carries its name/symbol/decimals, and every other reserve leaves them NULL.
#[derive(Clone, Copy, Debug)]
pub struct Erc20SeedMetadata<'a> {
    /// The token name (the chain's `name()` answer).
    pub name: &'a str,
    /// The token symbol (the chain's `symbol()` answer).
    pub symbol: &'a str,
    /// The token decimals (the chain's `decimals()` answer).
    pub decimals: i64,
}

/// One warm-boot contract row a synthetic seed states.
#[derive(Clone, Copy, Debug)]
pub struct AaveContractSeed<'a> {
    /// The contract's row name (`POOL`, `POOL_CONFIGURATOR`, `PRICE_ORACLE`,
    /// `POOL_DATA_PROVIDER`, `POOL_ADDRESS_PROVIDER`, …).
    pub name: &'a str,
    /// The contract address; stored EIP-55 checksummed.
    pub address: Address,
    /// The contract revision resolved on chain, absent for a revision-less row.
    pub revision: Option<u32>,
}

/// One reserve's seed rows: its three tokens, their revisions, the GHO-vToken
/// link, and the underlying token's metadata.
#[derive(Clone, Copy, Debug)]
pub struct AaveReserveSeed<'a> {
    /// The reserve's underlying token.
    pub underlying: Address,
    /// The reserve's aToken.
    pub a_token: Address,
    /// The reserve's vToken.
    pub v_token: Address,
    /// The aToken revision the reserve starts at.
    pub a_token_revision: u32,
    /// The vToken revision the reserve starts at.
    pub v_token_revision: u32,
    /// Whether this reserve is the GHO reserve, whose `aave_gho_tokens` row links
    /// its vToken.
    pub gho_link: bool,
    /// The underlying token's metadata, or `None` for a metadata-less row.
    pub underlying_metadata: Option<Erc20SeedMetadata<'a>>,
}

/// One synthetic Aave market: the row, its warm-boot contracts, the exact
/// `Forward` claim a recorded run proves, and its reserves.
///
/// Every field is stated by the fixture author; the writer reads nothing from a
/// chain and infers no value, so the same seed always builds the same state.
#[derive(Clone, Debug)]
pub struct AaveMarketSeed<'a> {
    /// The chain the market belongs to.
    pub chain_id: i64,
    /// The market's name (the chain's `getMarketId()` answer).
    pub name: &'a str,
    /// The Aave V3 deployment's bootstrap block: the market row's activation
    /// stamp.
    pub bootstrap_block: i64,
    /// The warm-boot contract rows, in seed order.
    pub contracts: Vec<AaveContractSeed<'a>>,
    /// The `Forward` claim the recorded run resumes from.
    pub cursor: AaveForwardCursor,
    /// The reserve set the run resolves against, in seed order.
    pub reserves: Vec<AaveReserveSeed<'a>>,
}

/// The synthetic-market seed capability: one write-capable handle plus the
/// database's shared maintenance participation for the capability's lifetime.
///
/// See this module's documentation for what one seed states; the type is the
/// boundary, not a convention.
pub struct AaveSeedWriter {
    handle: DegenbotDb,
    database: PathBuf,
    _participation: ParticipantGuard,
}

impl AaveSeedWriter {
    /// Open the seed capability over `path`, creating the database when the path
    /// does not exist yet.
    ///
    /// The shared participation hold is taken BEFORE the connection is opened, so
    /// a database maintenance is reshaping is never opened for a write, and the
    /// hold lives exactly as long as the capability does.
    ///
    /// The capability is file-backed by definition: a recorded run's harness
    /// database is a file the run is handed by path, so an in-memory target is
    /// refused rather than given a private database no run could reach.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when exclusive maintenance holds the
    /// database's fence, [`DbError::Io`] when the fence or the file cannot be
    /// opened (including the in-memory refusal), [`DbError::Sqlite`] on a
    /// PRAGMA/DDL failure, and [`DbError::UnrecognizedSchema`] /
    /// [`DbError::MigrationRequired`] / [`DbError::SchemaAhead`] for a file this
    /// binary will not write.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if path == Path::new(MaintenanceGuard::IN_MEMORY) {
            return Err(unstatable_seed(
                "a synthetic Aave seed needs a file-backed database: the recorded run reads \
                 the seeded harness database by path"
                    .to_string(),
            ));
        }
        let participation = ParticipantGuard::acquire(path)?;
        let database = canonical_database_path(path)?;
        let (handle, _state) = DegenbotDb::open_for_writes(&database)?;
        Ok(Self {
            handle,
            database,
            _participation: participation,
        })
    }

    /// The canonical database this capability seeds: a seed through it reaches
    /// that file and no other.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// Seed `market` in one transaction and return the created `aave_v3_markets`
    /// id.
    ///
    /// Nothing the seed writes is visible until every part of it has been
    /// written, so a fixture author never debugs a half-built harness database.
    /// The market row, its contracts, its `Forward` claim (validated against the
    /// row it just wrote), and its reserves are one unit.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`] when the seed cannot be stated at all (the claim anchors a
    /// block on another chain, or its height is not a storable block number;
    /// nothing is written), [`DbError::Sqlite`] when a row cannot be written (the
    /// whole seed rolls back), [`DbError::MissingRow`] when the cursor claim
    /// matched no market row, and [`DbError::Decode`] when the stored cursor
    /// triple is not the one the seed claimed.
    pub fn seed(&self, market: &AaveMarketSeed<'_>) -> Result<i64, DbError> {
        let claim = market.cursor.claim_for_chain(market.chain_id)?;
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let market_id = create_synthetic_market(&transaction, market)?;
        seed_contracts(&transaction, market_id, &market.contracts)?;
        claim_forward_cursor(&transaction, market_id, claim)?;
        for reserve in &market.reserves {
            seed_reserve(&transaction, market.chain_id, market_id, reserve)?;
        }
        transaction.commit()?;
        Ok(market_id)
    }

    /// Restore a committed replay seed through the case-preserving codec, in ONE
    /// transaction.
    ///
    /// Nothing a restore inserts is visible until every table has been written,
    /// so a document the codec refuses part-way leaves the database as it found
    /// it instead of a half-restored row graph.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] for a document that is not a well-formed seed of the
    /// codec's schema, and [`DbError::Sqlite`] when an insert fails (the whole
    /// restore rolls back).
    pub fn restore(&self, seed_json: &str) -> Result<(), DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        crate::sql_ledger::restore_aave_seed_json(&transaction, seed_json)?;
        transaction.commit()?;
        Ok(())
    }

    /// Dump the seeded rows through the same codec [`Self::restore`] reads, so a
    /// restore's re-export can be compared byte-for-byte with the committed file.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a seed table cannot be read, or
    /// [`DbError::Decode`] when a text cell is not UTF-8.
    pub fn dump(&self) -> Result<String, DbError> {
        let connection = self.handle.lock();
        crate::sql_ledger::dump_aave_seed_json(&connection)
    }

    /// State `market_id`'s exact `Forward` resume claim in ONE transaction.
    ///
    /// The claim is validated against the chain the market's own row carries —
    /// not against a chain the caller asserts — and the stored
    /// `(height, hash, forward)` triple is read back and compared, so a claim
    /// that landed differently than stated is an error rather than a silent
    /// resume from the wrong block.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no market row matches `market_id`,
    /// [`DbError::Io`] when the claim anchors another chain or an unstorable
    /// height (nothing is written), [`DbError::Sqlite`] when the claim cannot be
    /// written, and [`DbError::Decode`] when the stored triple is not the one
    /// claimed.
    pub fn claim_forward(&self, market_id: i64, cursor: AaveForwardCursor) -> Result<(), DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let chain_id = stored_market_chain(&transaction, market_id)?;
        let claim = cursor.claim_for_chain(chain_id)?;
        claim_forward_cursor(&transaction, market_id, claim)?;
        transaction.commit()?;
        Ok(())
    }
}

/// The chain the market's own row carries: the claim's anchor must belong to it.
fn stored_market_chain(conn: &Connection, market_id: i64) -> Result<i64, DbError> {
    conn.query_row(MARKET_CHAIN_READ, params![market_id], |row| row.get(0))
        .optional()?
        .ok_or_else(|| {
            DbError::MissingRow(format!(
                "aave_v3_markets id={market_id} (forward claim target)"
            ))
        })
}

/// The market row: ACTIVE, stamped with the deployment's bootstrap block.
fn create_synthetic_market(conn: &Connection, market: &AaveMarketSeed<'_>) -> Result<i64, DbError> {
    conn.execute(
        SYNTHETIC_MARKET_INSERT,
        params![market.chain_id, market.name, market.bootstrap_block],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The warm-boot contract rows, each stored EIP-55 checksummed.
fn seed_contracts(
    conn: &Connection,
    market_id: i64,
    contracts: &[AaveContractSeed<'_>],
) -> Result<(), DbError> {
    for contract in contracts {
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            conn,
            market_id,
            contract.name,
            &contract.address.to_checksum(None),
            contract.revision.map(i64::from),
        )?;
    }
    Ok(())
}

/// State the `Forward` claim and prove the stored triple is exactly the one the
/// seed named: the height, the terminal hash at that height, and the `forward`
/// origin.
fn claim_forward_cursor(
    conn: &Connection,
    market_id: i64,
    claim: AaveForwardClaim,
) -> Result<(), DbError> {
    let hash = claim.hash_hex();
    let changed = conn.execute(
        FORWARD_CURSOR_CLAIM,
        params![claim.height(), hash, market_id],
    )?;
    if changed != 1 {
        return Err(DbError::MissingRow(format!(
            "market {market_id} took no Forward claim ({changed} rows)"
        )));
    }
    let stored: Option<(Option<i64>, Option<String>, String)> = conn
        .query_row(FORWARD_CURSOR_READ, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    match stored {
        Some((Some(height), Some(stored_hash), origin))
            if height == claim.height() && stored_hash == hash && origin == "forward" =>
        {
            Ok(())
        }
        other => Err(DbError::Decode(format!(
            "market {market_id} stores {other:?} instead of the claimed Forward triple \
             ({}, {hash}, forward)",
            claim.height()
        ))),
    }
}

/// One reserve: its three token rows, the optional GHO-vToken link, and the
/// `aave_v3_assets` row tying them to the market.
fn seed_reserve(
    conn: &Connection,
    chain_id: i64,
    market_id: i64,
    reserve: &AaveReserveSeed<'_>,
) -> Result<(), DbError> {
    let underlying = reserve.underlying.to_checksum(None);
    let metadata = reserve.underlying_metadata;
    let underlying_id = DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        chain_id,
        &underlying,
        metadata.map(|meta| meta.name),
        metadata.map(|meta| meta.symbol),
        metadata.map(|meta| meta.decimals),
    )?;
    let a_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        chain_id,
        &reserve.a_token.to_checksum(None),
        None,
        None,
        None,
    )?;
    let v_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        chain_id,
        &reserve.v_token.to_checksum(None),
        None,
        None,
        None,
    )?;
    let gho_link = if reserve.gho_link {
        Some(DegenbotDb::get_or_create_gho_token_on_conn(
            conn,
            chain_id,
            &underlying,
        )?)
    } else {
        None
    };
    DegenbotDb::apply_reserve_initialized_on_conn(
        conn,
        market_id,
        underlying_id,
        a_token_id,
        i64::from(reserve.a_token_revision),
        v_token_id,
        i64::from(reserve.v_token_revision),
        None,
        gho_link,
    )?;
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::maintenance::MaintenanceGuard;
    use crate::sync::lifecycle::CursorOrigin;
    use alloy::primitives::{address, b256, B256};

    const CHAIN: i64 = 1;
    const MARKET: &str = "Aave Ethereum Market";
    const BOOTSTRAP: i64 = 16_291_070;
    const CURSOR_HEIGHT: u64 = 20_398_668;

    const GHO: Address = address!("0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f");
    const GHO_VTOKEN: Address = address!("0x1a88Df1cFe15Af5FcCb4c29762ee6aAD90Fa3986");
    const A_GHO: Address = address!("0x5a443704dd4B594B382c22a083e2BD3090A6feF3");
    const POOL: Address = address!("0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
    const AP: Address = address!("0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e");

    fn anchor(chain: u64, number: u64, hash: B256) -> ChainAnchor {
        ChainAnchor::new(
            chain,
            number,
            hash,
            b256!("0x1111111111111111111111111111111111111111111111111111111111111111"),
        )
        .unwrap()
    }

    fn cursor() -> AaveForwardCursor {
        AaveForwardCursor::at(anchor(
            u64::try_from(CHAIN).unwrap(),
            CURSOR_HEIGHT,
            b256!("0x2222222222222222222222222222222222222222222222222222222222222222"),
        ))
    }

    fn seed() -> AaveMarketSeed<'static> {
        AaveMarketSeed {
            chain_id: CHAIN,
            name: MARKET,
            bootstrap_block: BOOTSTRAP,
            contracts: vec![
                AaveContractSeed {
                    name: "POOL_ADDRESS_PROVIDER",
                    address: AP,
                    revision: None,
                },
                AaveContractSeed {
                    name: "POOL",
                    address: POOL,
                    revision: Some(11),
                },
            ],
            cursor: cursor(),
            reserves: vec![AaveReserveSeed {
                underlying: GHO,
                a_token: A_GHO,
                v_token: GHO_VTOKEN,
                a_token_revision: 1,
                v_token_revision: 1,
                gho_link: true,
                underlying_metadata: Some(Erc20SeedMetadata {
                    name: "Gho Token",
                    symbol: "GHO",
                    decimals: 18,
                }),
            }],
        }
    }

    fn open_writer() -> (tempfile::TempDir, AaveSeedWriter) {
        let directory = tempfile::tempdir().unwrap();
        let writer = AaveSeedWriter::open(&directory.path().join("harness.db")).unwrap();
        (directory, writer)
    }

    #[test]
    fn seed_writes_an_active_bootstrapped_market_with_its_forward_claim() {
        let (_directory, writer) = open_writer();
        let market_id = writer.seed(&seed()).unwrap();
        assert_eq!(market_id, 1, "the market row is the first row of a seed");

        let connection = writer.handle.lock();
        let market: (i64, String, bool) = connection
            .query_row(
                "SELECT chain_id, name, active FROM aave_v3_markets WHERE id = ?1",
                params![market_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            market,
            (CHAIN, MARKET.to_string(), true),
            "the seed creates the ACTIVE market row"
        );

        let stored: (i64, String, String) = connection
            .query_row(
                "SELECT last_update_block, last_update_block_hash, cursor_origin \
                 FROM aave_v3_markets WHERE id = ?1",
                params![market_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            (
                i64::try_from(CURSOR_HEIGHT).unwrap(),
                alloy::hex::encode_prefixed(cursor().anchor().hash()),
                CursorOrigin::Forward.as_str().to_string()
            ),
            "the stored triple IS the claimed anchor's block under the forward origin, \
             which supersedes the activation stamp"
        );

        let contracts: Vec<(String, String, Option<i64>)> = connection
            .prepare("SELECT name, address, revision FROM aave_v3_contracts ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            contracts,
            vec![
                (
                    "POOL_ADDRESS_PROVIDER".to_string(),
                    AP.to_checksum(None),
                    None
                ),
                ("POOL".to_string(), POOL.to_checksum(None), Some(11)),
            ]
        );

        let tokens: Vec<(String, Option<String>, Option<i64>)> = connection
            .prepare("SELECT address, symbol, decimals FROM erc20_tokens ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            tokens,
            vec![
                (GHO.to_checksum(None), Some("GHO".to_string()), Some(18)),
                (A_GHO.to_checksum(None), None, None),
                (GHO_VTOKEN.to_checksum(None), None, None),
            ],
            "the reserve's token rows land underlying-first"
        );

        let gho_v_token: String = connection
            .query_row(
                "SELECT t.address FROM aave_gho_tokens g JOIN erc20_tokens t ON t.id = g.v_token_id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gho_v_token, GHO_VTOKEN.to_checksum(None));
        drop(connection);
    }

    #[test]
    fn seed_refuses_a_claim_anchored_on_another_chain_and_writes_nothing() {
        let (_directory, writer) = open_writer();
        let mut other_chain = seed();
        other_chain.cursor = AaveForwardCursor::at(anchor(
            u64::try_from(CHAIN + 1).unwrap(),
            CURSOR_HEIGHT,
            b256!("0x3333333333333333333333333333333333333333333333333333333333333333"),
        ));

        let error = writer.seed(&other_chain).unwrap_err();
        assert!(
            matches!(error, DbError::Io(_)),
            "an anchor from another chain is an unstatable seed, got {error:?}"
        );

        let connection = writer.handle.lock();
        let markets: i64 = connection
            .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(markets, 0, "a refused seed writes no row");
        drop(connection);
    }

    #[test]
    fn a_failure_part_way_through_the_seed_leaves_no_partial_state() {
        let (_directory, writer) = open_writer();
        writer
            .handle
            .lock()
            .execute_batch(
                "CREATE TRIGGER refuse_asset_rows BEFORE INSERT ON aave_v3_assets \
                 BEGIN SELECT RAISE(ABORT, 'seeded asset insert refused'); END;",
            )
            .unwrap();

        let error = writer.seed(&seed()).unwrap_err();
        assert!(
            matches!(error, DbError::Sqlite(_)),
            "the asset row's refusal surfaces as the seed's failure, got {error:?}"
        );

        let connection = writer.handle.lock();
        for table in ["aave_v3_markets", "aave_v3_contracts", "erc20_tokens"] {
            let rows: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(rows, 0, "{table} keeps no row from a failed seed");
        }
        drop(connection);
    }

    #[test]
    fn the_seed_holds_shared_maintenance_participation() {
        let (directory, writer) = open_writer();
        let database = writer.database().to_path_buf();
        assert!(
            matches!(
                MaintenanceGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "exclusive maintenance is refused while the seed capability lives"
        );
        drop(writer);
        drop(MaintenanceGuard::acquire(&database).unwrap());
        drop(directory);
    }

    #[test]
    fn an_in_memory_target_is_refused() {
        let error = AaveSeedWriter::open(Path::new(MaintenanceGuard::IN_MEMORY))
            .err()
            .unwrap();
        assert!(
            matches!(error, DbError::Io(_)),
            "a synthetic seed needs the file a recorded run is handed, got {error:?}"
        );
    }

    /// The stored cursor triple, read through the capability's own handle so an
    /// assertion states what the database holds.
    fn stored_triple(writer: &AaveSeedWriter, market_id: i64) -> (i64, String, String) {
        let connection = writer.handle.lock();
        connection
            .query_row(
                "SELECT last_update_block, last_update_block_hash, cursor_origin \
                 FROM aave_v3_markets WHERE id = ?1",
                params![market_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    fn later_anchor() -> ChainAnchor {
        anchor(
            u64::try_from(CHAIN).unwrap(),
            CURSOR_HEIGHT + 1,
            b256!("0x4444444444444444444444444444444444444444444444444444444444444444"),
        )
    }

    #[test]
    fn a_dumped_seed_restores_and_re_exports_byte_identically() {
        let (directory, writer) = open_writer();
        writer.seed(&seed()).unwrap();
        let dumped = writer.dump().unwrap();
        assert!(
            dumped.contains("degenbot.aave-seed/v1"),
            "the dump is the codec's own document: {dumped}"
        );

        let restored = AaveSeedWriter::open(&directory.path().join("restored.db")).unwrap();
        restored.restore(&dumped).unwrap();
        assert_eq!(
            restored.dump().unwrap(),
            dumped,
            "restore -> re-export reproduces the committed bytes"
        );
    }

    #[test]
    fn a_refused_restore_leaves_no_partial_row_graph() {
        let (_directory, writer) = open_writer();
        let refused = writer
            .restore("{\"schema\": \"degenbot.aave-seed/v1\", \"tables\": []}nope")
            .unwrap_err();
        assert!(
            matches!(refused, DbError::Decode(_)),
            "a malformed document is refused by the codec, got {refused:?}"
        );
        let connection = writer.handle.lock();
        let markets: i64 = connection
            .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(markets, 0, "a refused restore writes no row");
    }

    #[test]
    fn claim_forward_states_the_exact_triple_a_replay_resumes_from() {
        let (_directory, writer) = open_writer();
        let market_id = writer.seed(&seed()).unwrap();

        let cursor = AaveForwardCursor::at(later_anchor());
        writer.claim_forward(market_id, cursor).unwrap();

        assert_eq!(
            stored_triple(&writer, market_id),
            (
                i64::try_from(CURSOR_HEIGHT + 1).unwrap(),
                alloy::hex::encode_prefixed(later_anchor().hash()),
                CursorOrigin::Forward.as_str().to_string(),
            ),
            "the claim's stored triple IS the cursor it stated"
        );
    }

    #[test]
    fn claim_forward_refuses_an_anchor_from_another_chain_and_keeps_the_row() {
        let (_directory, writer) = open_writer();
        let market_id = writer.seed(&seed()).unwrap();
        let before = stored_triple(&writer, market_id);

        let elsewhere = AaveForwardCursor::at(anchor(
            u64::try_from(CHAIN + 1).unwrap(),
            CURSOR_HEIGHT,
            b256!("0x5555555555555555555555555555555555555555555555555555555555555555"),
        ));
        let error = writer.claim_forward(market_id, elsewhere).unwrap_err();

        assert!(
            matches!(error, DbError::Io(_)),
            "a claim anchoring another chain is unstatable, got {error:?}"
        );
        assert_eq!(
            stored_triple(&writer, market_id),
            before,
            "a refused claim leaves the stored cursor exactly as it was"
        );
    }

    #[test]
    fn claim_forward_requires_the_market_row() {
        let (_directory, writer) = open_writer();
        let error = writer
            .claim_forward(9999, AaveForwardCursor::at(later_anchor()))
            .unwrap_err();
        assert!(
            matches!(error, DbError::MissingRow(ref message) if message.contains("9999")),
            "a claim needs the market row it resumes, got {error:?}"
        );
    }

    #[test]
    fn a_claim_resolves_against_the_chain_it_names() {
        let cursor = cursor();
        let claim = cursor.claim_for_chain(CHAIN).unwrap();
        assert_eq!(claim.height(), i64::try_from(CURSOR_HEIGHT).unwrap());
        assert_eq!(
            claim.hash_hex(),
            alloy::hex::encode_prefixed(cursor.anchor().hash())
        );
        assert!(
            matches!(cursor.claim_for_chain(CHAIN + 1), Err(DbError::Io(_))),
            "another chain's market cannot state this claim"
        );
    }
}
