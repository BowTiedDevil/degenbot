//! The fixture-only Aave cassette seed capability: build the harness market a
//! recorded Aave capture replays against, in ONE transaction, with no raw
//! connection in the fixture tool.
//!
//! A recorded Aave capture is a run over a database that holds an ACTIVE market
//! row with its metadata-bearing GHO token, the warm-boot contract rows, the
//! reserve set the run resolves against (aToken/vToken revisions included), the
//! GHO discount facts a refresh needs, and the exact `Forward` progress claim the
//! run proves before it reads any target. The generator that builds that
//! database is fixture tooling, so this capability compiles ONLY under the
//! `fixture-seed` feature (default OFF) and the package's test targets: a
//! production build carries no synthetic-market door at all.
//!
//! [`AaveCassetteSeedWriter`] is the capability. It holds one write-capable
//! [`FixtureDb`] plus one shared [`ParticipantGuard`] for its lifetime and hands
//! out neither: [`AaveCassetteSeedWriter::seed`] is ONE transaction over typed
//! seed values — the production activation substrate
//! ([`FixtureDb::seed_market_activation_on_conn`], the same body
//! [`AaveLifecycleWriter::activate`][degenbot_db::aave_lifecycle::AaveLifecycleWriter::activate]
//! owns) plus the fixture warm boot — so no partial synthetic state is ever visible and
//! a seed that fails part-way leaves the database exactly as it found it. No
//! `&Connection`, `&mut Connection`, `lock()`, transaction, SQL text, or generic
//! execute closure crosses this API.
//!
//! # What one seed states
//!
//! - [`AaveCassetteMarket`] — the market's identity: its name, its pool address
//!   provider, the GHO token with the metadata the chain answered, and the
//!   deployment block activation stamps.
//! - [`AaveContractSeed`] — one `aave_v3_contracts` row per warm-boot contract
//!   (`POOL`, `POOL_CONFIGURATOR`, `PRICE_ORACLE`, …) with its resolved revision.
//! - [`AaveReserveSeed`] — a reserve's three token rows, its aToken/vToken
//!   revisions, the GHO-vToken link, and the underlying's metadata.
//! - [`AaveDiscountSeed`] — the discount token and rate strategy a GHO refresh
//!   resolves against, or `None` for the retired era whose implementations no
//!   longer expose the getters (the rows then stay `NULL`, which is the market
//!   production reads from that parent).
//! - [`AaveForwardCursor`] — the exact resume claim: a chain anchor's block
//!   claimed under the `forward` origin, validated against the market it belongs
//!   to and proved by reading the stored triple back.
//!
//! Activation writes the deployment stamp first and the claim then supersedes it,
//! which is what makes the seeded market resumable at the recorded span instead of
//! at genesis: the recording and the replay prove the SAME position.
//!
//! # Not this capability's work
//!
//! A genuine run runs on the typed runner
//! ([`run_aave_sync`](crate::updater::run_aave_sync)) and the
//! fixture seed only builds the state a recorded run starts from. The synthetic
//! market shape the upgrade/config generators seed is
//! [`degenbot_db::aave_seed::AaveSeedWriter`]'s, not this one's: that capability
//! creates a market row directly, while this one activates through production's
//! substrate so a recording cannot activate a market production would not.

use std::path::{Path, PathBuf};

use alloy::primitives::Address;
use degenbot_db::aave_lifecycle::AaveActivationSeed;
use degenbot_db::aave_seed::steps::{claim_forward_cursor, seed_contracts, seed_reserve};
use degenbot_db::aave_seed::{AaveContractSeed, AaveForwardCursor, AaveReserveSeed};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::maintenance::{MaintenanceGuard, ParticipantGuard};
use degenbot_db::DbError;

/// The market identity a recorded Aave capture activates: the facts production
/// activation fetches at the capture parent, stated by the fixture author.
#[derive(Clone, Copy, Debug)]
pub struct AaveCassetteMarket<'a> {
    /// The market name (the chain's `getMarketId()` answer).
    pub name: &'a str,
    /// The deployment's pool address provider.
    pub address_provider: Address,
    /// The GHO token the market links as its discount asset.
    pub gho: Address,
    /// The GHO token's `name()` answer, absent when the chain served none.
    pub gho_name: Option<&'a str>,
    /// The GHO token's `symbol()` answer, absent when the chain served none.
    pub gho_symbol: Option<&'a str>,
    /// The GHO token's `decimals()` answer, absent when the chain served none.
    pub gho_decimals: Option<i64>,
    /// The block activation stamps as the market's deployment position.
    pub bootstrap_block: i64,
}

/// The GHO discount facts a refresh resolves against: the discount token and the
/// rate strategy the vToken names.
#[derive(Clone, Copy, Debug)]
pub struct AaveDiscountSeed {
    /// The discount token (`getDiscountToken()`).
    pub token: Address,
    /// The discount rate strategy (`getDiscountRateStrategy()`).
    pub rate_strategy: Address,
}

/// One recorded Aave capture's complete harness substrate: the activated market,
/// its warm-boot contracts, the exact `Forward` claim the run resumes from, its
/// reserves, and the discount facts (absent for the retired era).
///
/// Every field is stated by the fixture author; the writer reads nothing from a
/// chain and infers no value, so the same seed always builds the same state.
#[derive(Clone, Debug)]
pub struct AaveCassetteSeed<'a> {
    /// The chain the market belongs to.
    pub chain_id: i64,
    /// The market activation's identity facts.
    pub market: AaveCassetteMarket<'a>,
    /// The warm-boot contract rows, in seed order.
    pub contracts: Vec<AaveContractSeed<'a>>,
    /// The `Forward` claim the recorded run resumes from.
    pub cursor: AaveForwardCursor,
    /// The reserve set the run resolves against, in seed order.
    pub reserves: Vec<AaveReserveSeed<'a>>,
    /// The discount facts a GHO refresh resolves against, or `None` for the
    /// retired era whose rows stay absent.
    pub discount: Option<AaveDiscountSeed>,
}

/// The cassette-seed capability: one write-capable handle plus the database's
/// shared maintenance participation for the capability's lifetime.
///
/// See this module's documentation for what one seed states; the type is the
/// boundary, not a convention.
pub struct AaveCassetteSeedWriter {
    handle: FixtureDb,
    database: PathBuf,
    _participation: ParticipantGuard,
}

impl AaveCassetteSeedWriter {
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
    /// [`DbError::MaintenanceHeld`] when exclusive maintenance holds the database's
    /// fence, [`DbError::Io`] when the fence or the file cannot be opened,
    /// [`DbError::Decode`] when the seed cannot be stated at all (including the
    /// in-memory refusal), [`DbError::Sqlite`] on a PRAGMA/DDL failure, and
    /// [`DbError::UnrecognizedSchema`] / [`DbError::MigrationRequired`] /
    /// [`DbError::SchemaAhead`] for a file this binary will not write.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if path == Path::new(MaintenanceGuard::IN_MEMORY) {
            return Err(DbError::Decode(
                "an Aave cassette seed needs a file-backed database: the recorded run reads \
                 the seeded harness database by path"
                    .to_string(),
            ));
        }
        let participation = ParticipantGuard::acquire(path)?;
        let (handle, _state) = FixtureDb::open_for_writes(path)?;
        Ok(Self {
            handle,
            database: path.to_path_buf(),
            _participation: participation,
        })
    }

    /// The database file this capability seeds: a seed through it reaches that
    /// file and no other.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// Activate `seed`'s market and seed its warm-boot substrate in one
    /// transaction, returning the market id the recorded run is handed.
    ///
    /// The market row (ACTIVE, carrying the GHO token's metadata), its contract
    /// rows, its `Forward` claim (validated against the market's own chain and
    /// proved by reading the stored triple back), its reserves with their
    /// revisions and GHO link, and its discount facts are ONE unit: nothing is
    /// visible until every part has been written.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when the seed cannot be stated at all (a reserve
    /// states a GHO link that contradicts the market's GHO token; nothing is
    /// written), [`DbError::Io`] when the cursor claim anchors another chain or
    /// its height is not a storable block number, [`DbError::Sqlite`] when a row
    /// cannot be written (the whole seed rolls back), [`DbError::MissingRow`]
    /// when the claim matched no market row, and [`DbError::Decode`] when the
    /// stored cursor triple is not the one the seed claimed.
    pub fn seed(&self, seed: &AaveCassetteSeed<'_>) -> Result<i64, DbError> {
        let claim = seed.cursor.claim_for_chain(seed.chain_id)?;
        for reserve in &seed.reserves {
            validate_gho_link(seed.market.gho, reserve)?;
        }
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let market_id = FixtureDb::seed_market_activation_on_conn(
            &transaction,
            &AaveActivationSeed {
                chain_id: seed.chain_id,
                market_name: seed.market.name,
                pool_address_provider: &seed.market.address_provider.to_checksum(None),
                gho_token_address: &seed.market.gho.to_checksum(None),
                gho_name: seed.market.gho_name,
                gho_symbol: seed.market.gho_symbol,
                gho_decimals: seed.market.gho_decimals,
                bootstrap_block: seed.market.bootstrap_block,
            },
        )?;
        seed_contracts(&transaction, market_id, &seed.contracts)?;
        claim_forward_cursor(&transaction, market_id, claim)?;
        for reserve in &seed.reserves {
            seed_reserve(
                &transaction,
                seed.chain_id,
                market_id,
                seed.market.gho,
                reserve,
            )?;
        }
        let gho_token_id = FixtureDb::get_or_create_gho_token_on_conn(
            &transaction,
            seed.chain_id,
            &seed.market.gho.to_checksum(None),
        )?;
        if let Some(discount) = seed.discount {
            FixtureDb::apply_gho_discount_rate_strategy_updated_on_conn(
                &transaction,
                gho_token_id,
                Some(&discount.rate_strategy.to_checksum(None)),
            )?;
            FixtureDb::apply_gho_discount_token_updated_on_conn(
                &transaction,
                gho_token_id,
                Some(&discount.token.to_checksum(None)),
            )?;
        }
        transaction.commit()?;
        Ok(market_id)
    }
}

/// Refuse a reserve whose GHO link contradicts the market's own GHO token: the
/// link names the market's discount asset, so a seed can never attach it to
/// another asset (or omit it on the GHO reserve itself).
fn validate_gho_link(gho: Address, reserve: &AaveReserveSeed<'_>) -> Result<(), DbError> {
    if reserve.gho_link == (reserve.underlying == gho) {
        return Ok(());
    }
    Err(DbError::Decode(format!(
        "unstatable seed: reserve {} states gho_link={} but the market's GHO token is {}",
        reserve.underlying.to_checksum(None),
        reserve.gho_link,
        gho.to_checksum(None)
    )))
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use alloy::primitives::{address, b256, B256};
    use degenbot_core::canonical_head::ChainAnchor;
    use degenbot_db::aave_seed::{AaveMarketSeed, AaveSeedWriter, Erc20SeedMetadata};
    use rusqlite::{params, Connection};

    const CHAIN: i64 = 1;
    const MARKET: &str = "Aave Ethereum Market";
    const BOOTSTRAP: i64 = 16_291_070;
    const CURSOR_HEIGHT: u64 = 17_699_252;

    const ADDRESS_PROVIDER: Address = address!("0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e");
    const POOL: Address = address!("0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
    const CONFIGURATOR: Address = address!("0x64b761D848206f447Fe2dd461b0c635E180aF38a");
    const PRICE_ORACLE: Address = address!("0x54586bE62E3c3580375aE3723C145253060Ca0C2");
    const GHO: Address = address!("0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f");
    const A_GHO: Address = address!("0x5a443704dd4B594B382c22a083e2BD3090A6feF3");
    const GHO_VTOKEN: Address = address!("0x1a88Df1cFe15Af5FcCb4c29762ee6aAD90Fa3986");
    const DISCOUNT_TOKEN: Address = address!("0x4da27a545c0c5B758a6BA100e3a049001de870f5");
    const RATE_STRATEGY: Address = address!("0x4c38EC4D1D2068540DfC11DFa4de41F733DDF812");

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

    fn discount() -> AaveDiscountSeed {
        AaveDiscountSeed {
            token: DISCOUNT_TOKEN,
            rate_strategy: RATE_STRATEGY,
        }
    }

    fn seed(gho_link: bool, discount: Option<AaveDiscountSeed>) -> AaveCassetteSeed<'static> {
        AaveCassetteSeed {
            chain_id: CHAIN,
            market: AaveCassetteMarket {
                name: MARKET,
                address_provider: ADDRESS_PROVIDER,
                gho: GHO,
                gho_name: Some("Gho Token"),
                gho_symbol: Some("GHO"),
                gho_decimals: Some(18),
                bootstrap_block: BOOTSTRAP,
            },
            contracts: vec![
                AaveContractSeed {
                    name: "POOL",
                    address: POOL,
                    revision: Some(9),
                },
                AaveContractSeed {
                    name: "POOL_CONFIGURATOR",
                    address: CONFIGURATOR,
                    revision: Some(3),
                },
                AaveContractSeed {
                    name: "PRICE_ORACLE",
                    address: PRICE_ORACLE,
                    revision: None,
                },
            ],
            cursor: cursor(),
            reserves: vec![AaveReserveSeed {
                underlying: GHO,
                a_token: A_GHO,
                v_token: GHO_VTOKEN,
                a_token_revision: 1,
                v_token_revision: 2,
                gho_link,
                underlying_metadata: None,
            }],
            discount,
        }
    }

    fn open_writer() -> (tempfile::TempDir, AaveCassetteSeedWriter) {
        let directory = tempfile::tempdir().unwrap();
        let writer = AaveCassetteSeedWriter::open(&directory.path().join("cassette.db")).unwrap();
        (directory, writer)
    }

    fn stored_market(
        writer: &AaveCassetteSeedWriter,
        market_id: i64,
    ) -> (i64, String, bool, Option<i64>, Option<String>, String) {
        writer
            .handle
            .lock()
            .query_row(
                "SELECT chain_id, name, active, last_update_block, last_update_block_hash, \
                 cursor_origin FROM aave_v3_markets WHERE id = ?1",
                params![market_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap()
    }

    #[test]
    fn a_cassette_seed_activates_the_market_at_the_claimed_forward_position() {
        let (_directory, writer) = open_writer();
        let market_id = writer.seed(&seed(true, Some(discount()))).unwrap();

        assert_eq!(
            stored_market(&writer, market_id),
            (
                CHAIN,
                MARKET.to_string(),
                true,
                Some(i64::try_from(CURSOR_HEIGHT).unwrap()),
                Some(alloy::hex::encode_prefixed(cursor().anchor().hash())),
                "forward".to_string(),
            ),
            "activation's bootstrap stamp is superseded by the seed's exact claim"
        );
    }

    #[test]
    fn a_cassette_seed_writes_the_metadata_bearing_gho_row_and_the_warm_boot_contracts() {
        let (_directory, writer) = open_writer();
        let market_id = writer.seed(&seed(true, Some(discount()))).unwrap();
        let connection = writer.handle.lock();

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
                    ADDRESS_PROVIDER.to_checksum(None),
                    None
                ),
                ("POOL".to_string(), POOL.to_checksum(None), Some(9)),
                (
                    "POOL_CONFIGURATOR".to_string(),
                    CONFIGURATOR.to_checksum(None),
                    Some(3)
                ),
                (
                    "PRICE_ORACLE".to_string(),
                    PRICE_ORACLE.to_checksum(None),
                    None
                ),
            ],
            "the activation's own provider row precedes the warm-boot contracts"
        );

        let gho: (String, Option<String>, Option<String>, Option<i64>) = connection
            .query_row(
                "SELECT address, name, symbol, decimals FROM erc20_tokens WHERE id = ?1",
                params![1],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            gho,
            (
                GHO.to_checksum(None),
                Some("Gho Token".to_string()),
                Some("GHO".to_string()),
                Some(18),
            ),
            "the GHO row keeps the metadata the chain answered"
        );

        let asset: (i64, i64, i64) = connection
            .query_row(
                "SELECT a_token_revision, v_token_revision, market_id FROM aave_v3_assets",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(asset, (1, 2, market_id), "the reserve keeps its revisions");
        drop(connection);
    }

    #[test]
    fn a_cassette_seed_links_the_gho_reserve_and_states_the_discount_facts() {
        let (_directory, writer) = open_writer();
        writer.seed(&seed(true, Some(discount()))).unwrap();

        let linked: (String, Option<String>, Option<String>) = writer
            .handle
            .lock()
            .query_row(
                "SELECT v.address, g.v_gho_discount_token, g.v_gho_discount_rate_strategy \
                 FROM aave_gho_tokens g JOIN erc20_tokens v ON v.id = g.v_token_id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            linked,
            (
                GHO_VTOKEN.to_checksum(None),
                Some(DISCOUNT_TOKEN.to_checksum(None)),
                Some(RATE_STRATEGY.to_checksum(None)),
            ),
            "the vToken link and both discount facts are the seeded ones"
        );
    }

    #[test]
    fn a_retired_discount_era_seeds_no_discount_facts() {
        let (_directory, writer) = open_writer();
        writer.seed(&seed(true, None)).unwrap();

        let facts: (Option<String>, Option<String>) = writer
            .handle
            .lock()
            .query_row(
                "SELECT v_gho_discount_token, v_gho_discount_rate_strategy FROM aave_gho_tokens",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            facts,
            (None, None),
            "a retired era records no discount facts rather than invented ones"
        );
    }

    #[test]
    fn a_gho_link_that_contradicts_the_market_is_refused_without_writing() {
        let (_directory, writer) = open_writer();
        let error = writer.seed(&seed(false, Some(discount()))).unwrap_err();
        assert!(
            matches!(error, DbError::Decode(_)),
            "the GHO reserve must state its link as a semantic refusal, got {error:?}"
        );
        let markets: i64 = writer
            .handle
            .lock()
            .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(markets, 0, "a refused seed activates no market");
    }

    #[test]
    fn a_claim_anchored_on_another_chain_is_refused_without_writing() {
        let (_directory, writer) = open_writer();
        let mut elsewhere = seed(true, Some(discount()));
        elsewhere.cursor = AaveForwardCursor::at(anchor(
            u64::try_from(CHAIN + 1).unwrap(),
            CURSOR_HEIGHT,
            b256!("0x3333333333333333333333333333333333333333333333333333333333333333"),
        ));

        let error = writer.seed(&elsewhere).unwrap_err();
        assert!(
            matches!(error, DbError::Io(_)),
            "a claim from another chain is unstatable, got {error:?}"
        );
        let markets: i64 = writer
            .handle
            .lock()
            .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(markets, 0, "a refused seed activates no market");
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

        let error = writer.seed(&seed(true, Some(discount()))).unwrap_err();
        assert!(
            matches!(error, DbError::Sqlite(_)),
            "the asset row's refusal surfaces as the seed's failure, got {error:?}"
        );

        let connection = writer.handle.lock();
        for table in [
            "aave_v3_markets",
            "aave_v3_contracts",
            "erc20_tokens",
            "aave_gho_tokens",
        ] {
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
        let error = AaveCassetteSeedWriter::open(Path::new(MaintenanceGuard::IN_MEMORY))
            .err()
            .unwrap();
        assert!(
            matches!(error, DbError::Decode(_)),
            "a cassette seed needs the file a recorded run is handed, got {error:?}"
        );
    }

    /// A discount asset that is NOT the market's GHO token: the reserve the two
    /// seed schemas read differently.
    const NOT_GHO: Address = address!("0x6B175474E89094C44Da98b954EedeAC495271d0F");

    fn gho_metadata() -> Erc20SeedMetadata<'static> {
        Erc20SeedMetadata {
            name: "Gho Token",
            symbol: "GHO",
            decimals: 18,
        }
    }

    fn paired_reserve(
        underlying: Address,
        gho_link: bool,
        metadata: Option<Erc20SeedMetadata<'static>>,
    ) -> AaveReserveSeed<'static> {
        AaveReserveSeed {
            underlying,
            a_token: A_GHO,
            v_token: GHO_VTOKEN,
            a_token_revision: 1,
            v_token_revision: 2,
            gho_link,
            underlying_metadata: metadata,
        }
    }

    fn cassette_seed_with(reserve: AaveReserveSeed<'static>) -> AaveCassetteSeed<'static> {
        AaveCassetteSeed {
            chain_id: CHAIN,
            market: AaveCassetteMarket {
                name: MARKET,
                address_provider: ADDRESS_PROVIDER,
                gho: GHO,
                gho_name: Some("Gho Token"),
                gho_symbol: Some("GHO"),
                gho_decimals: Some(18),
                bootstrap_block: BOOTSTRAP,
            },
            contracts: vec![AaveContractSeed {
                name: "POOL_ADDRESS_PROVIDER",
                address: ADDRESS_PROVIDER,
                revision: None,
            }],
            cursor: cursor(),
            reserves: vec![reserve],
            discount: None,
        }
    }

    fn synthetic_seed_with(reserve: AaveReserveSeed<'static>) -> AaveMarketSeed<'static> {
        AaveMarketSeed {
            chain_id: CHAIN,
            name: MARKET,
            bootstrap_block: BOOTSTRAP,
            contracts: vec![AaveContractSeed {
                name: "POOL_ADDRESS_PROVIDER",
                address: ADDRESS_PROVIDER,
                revision: None,
            }],
            cursor: cursor(),
            reserves: vec![reserve],
        }
    }

    type TokenRows = Vec<(String, Option<String>, Option<String>, Option<i64>)>;

    fn token_rows(connection: &Connection) -> TokenRows {
        connection
            .prepare("SELECT address, name, symbol, decimals FROM erc20_tokens ORDER BY id")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    type AssetRows = Vec<(String, String, i64, String, i64)>;

    fn asset_rows(connection: &Connection) -> AssetRows {
        connection
            .prepare(
                "SELECT u.address, a_t.address, a.a_token_revision, v_t.address, \
                 a.v_token_revision FROM aave_v3_assets a \
                 JOIN erc20_tokens u ON u.id = a.underlying_asset_id \
                 JOIN erc20_tokens a_t ON a_t.id = a.a_token_id \
                 JOIN erc20_tokens v_t ON v_t.id = a.v_token_id ORDER BY a.id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    type GhoRows = Vec<(String, Option<String>)>;

    fn gho_rows(connection: &Connection) -> GhoRows {
        connection
            .prepare(
                "SELECT t.address, v.address FROM aave_gho_tokens g \
                 JOIN erc20_tokens t ON t.id = g.token_id \
                 LEFT JOIN erc20_tokens v ON v.id = g.v_token_id ORDER BY g.id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    type CursorTriple = (Option<i64>, Option<String>, String);

    fn cursor_triple(connection: &Connection) -> CursorTriple {
        connection
            .query_row(
                "SELECT last_update_block, last_update_block_hash, cursor_origin \
                 FROM aave_v3_markets WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    /// The characterization pair: one reserve shape and one cursor stated
    /// through BOTH seed schemas produce the same rows, because the steps that
    /// write them are one implementation.
    #[test]
    fn the_two_seed_capabilities_write_the_same_reserve_and_cursor_rows() {
        let directory = tempfile::tempdir().unwrap();
        let cassette_path = directory.path().join("cassette.db");
        let synthetic_path = directory.path().join("synthetic.db");
        let reserve = || paired_reserve(GHO, true, Some(gho_metadata()));
        AaveCassetteSeedWriter::open(&cassette_path)
            .unwrap()
            .seed(&cassette_seed_with(reserve()))
            .unwrap();
        AaveSeedWriter::open(&synthetic_path)
            .unwrap()
            .seed(&synthetic_seed_with(reserve()))
            .unwrap();

        let (cassette, _) = FixtureDb::open(&cassette_path).unwrap();
        let (synthetic, _) = FixtureDb::open(&synthetic_path).unwrap();
        let cassette = cassette.lock();
        let synthetic = synthetic.lock();
        assert_eq!(
            token_rows(&cassette),
            token_rows(&synthetic),
            "the same reserve states the same token rows through either seed schema"
        );
        assert_eq!(
            asset_rows(&cassette),
            asset_rows(&synthetic),
            "the same reserve states the same asset row through either seed schema"
        );
        assert_eq!(
            gho_rows(&cassette),
            gho_rows(&synthetic),
            "the same reserve states the same GHO link through either seed schema"
        );
        assert_eq!(
            cursor_triple(&cassette),
            cursor_triple(&synthetic),
            "the same claim states the same cursor triple through either seed schema"
        );
    }

    /// The edge the two copies DISAGREED on, and its resolution: a reserve whose
    /// GHO link names an asset that is not the market's discount token.
    ///
    /// The cassette schema's rule WINS: it states the market's own discount asset,
    /// so a link to any other asset is unstatable and refused before a row is
    /// written, and the link can never name an asset the market does not. The
    /// synthetic schema states no market-level GHO token, so its GHO reserve's own
    /// underlying IS the token the link names, and it seeds. The shared step takes
    /// that token from its caller and states it verbatim, so neither schema's rule
    /// hides inside the step.
    #[test]
    fn the_schemas_differ_only_about_which_token_the_gho_link_names() {
        let directory = tempfile::tempdir().unwrap();
        let cassette_path = directory.path().join("cassette.db");
        let synthetic_path = directory.path().join("synthetic.db");
        let reserve = || paired_reserve(NOT_GHO, true, None);

        let cassette_error = AaveCassetteSeedWriter::open(&cassette_path)
            .unwrap()
            .seed(&cassette_seed_with(reserve()))
            .unwrap_err();
        assert!(
            matches!(cassette_error, DbError::Decode(_)),
            "the cassette schema states its market's discount asset, got {cassette_error:?}"
        );
        AaveSeedWriter::open(&synthetic_path)
            .unwrap()
            .seed(&synthetic_seed_with(reserve()))
            .unwrap();

        let (cassette, _) = FixtureDb::open(&cassette_path).unwrap();
        assert_eq!(
            gho_rows(&cassette.lock()),
            Vec::new(),
            "a refused cassette seed writes no GHO row"
        );
        let (synthetic, _) = FixtureDb::open(&synthetic_path).unwrap();
        assert_eq!(
            gho_rows(&synthetic.lock()),
            vec![(
                NOT_GHO.to_checksum(None),
                Some(GHO_VTOKEN.to_checksum(None))
            )],
            "the synthetic schema's link names its own reserve's underlying"
        );
    }
}
