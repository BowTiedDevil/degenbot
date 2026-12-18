//! Positive v24 public Rust consumer probe for the configuration-only
//! `exchanges` surface: the public configuration writer, typed exchange reads,
//! per-family pool writes, discovery-state doors, and the pool-reset lifecycle
//! all operate on one configuration-only database.
#![cfg(feature = "sql-ledger")]
#![expect(clippy::unwrap_used)]

use alloy::primitives::{address, Address, B256};
use degenbot_db::discovery::V3PoolRowInput;
use degenbot_db::exchange_config::{ExchangeActivationSeed, ExchangeConfigWriter};
use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync::{ScanFrontierAdvance, ScanFrontierOrigin};
use degenbot_db::sync::BlockCoordinate;
use degenbot_db::{create_new_database, DegenbotDb};
use tempfile::TempDir;

const CHAIN: i64 = 8453;
const FACTORY: Address = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
const MANAGER: Address = address!("0x00000000000444F6DC9C6A6Fc78Fa31c6a7C8e1d");
const STATE_VIEW: Address = address!("0x49aab6879414105c7D7C09d2Cb01414e2e9dE828");

#[test]
#[expect(clippy::too_many_lines)]
fn v24_public_configuration_write_read_discovery_and_reset_probe() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("consumer-v24.db");
    create_new_database(&path).unwrap();

    // Public configuration writer: pre-register, activate with V4 manager, and
    // deactivate/reactivate move only configuration rows.
    let exchange_id = {
        let writer = ExchangeConfigWriter::open(&path).unwrap();
        let row = writer
            .upsert_exchange(CHAIN, "uniswap_v3", FACTORY, None)
            .unwrap();
        assert!(!row.active);
        assert_eq!(row.chain_id, CHAIN);
        assert_eq!(row.name, "uniswap_v3");
        assert_eq!(row.factory, FACTORY);
        assert_eq!(row.deployer, None);

        let activation = writer
            .activate(&ExchangeActivationSeed {
                chain_id: CHAIN,
                name: "uniswap_v3",
                factory: FACTORY,
                deployer: None,
                pool_manager: Some(degenbot_db::exchange_config::PoolManagerRegistration {
                    address: MANAGER,
                    state_view: STATE_VIEW,
                }),
            })
            .unwrap();
        assert_eq!(activation.exchange_id, row.id);
        assert!(!activation.already_active);
        assert!(
            writer
                .activate(&ExchangeActivationSeed {
                    chain_id: CHAIN,
                    name: "uniswap_v3",
                    factory: FACTORY,
                    deployer: None,
                    pool_manager: None,
                })
                .unwrap()
                .already_active
        );
        row.id
    };

    // Public typed reads expose the configuration row and active list.
    {
        let (reader, _state) = DegenbotDb::open(&path).unwrap();
        let row = reader.fetch_exchange(exchange_id).unwrap().unwrap();
        assert!(row.active);
        assert_eq!(row.factory, FACTORY);
        let active = reader.fetch_active_exchanges_by_chain(CHAIN).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, exchange_id);
    }

    // Public pool write path stores one V3 pool under the configuration row.
    let pool_address = address!("0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640");
    {
        let (writer, _state) = DegenbotDb::open_for_writes(&path).unwrap();
        writer
            .upsert_v3_pools(
                CHAIN,
                "uniswap_v3",
                exchange_id,
                1_000_000,
                &[V3PoolRowInput {
                    address: pool_address,
                    token0_address: address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    token1_address: address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                    fee: 500,
                    tick_spacing: 10,
                }],
            )
            .unwrap();
    }

    // Public discovery-state doors read/write the chain-qualified discovery row.
    {
        let (updater, _state) = PoolUpdaterDb::open(&path).unwrap();
        updater
            .mark_exchange_discovered_from_genesis(CHAIN, exchange_id)
            .unwrap();
        let frontier = updater
            .advance_exchange_scan_frontier(
                exchange_id,
                &ScanFrontierAdvance::advance(
                    BlockCoordinate::new(100, B256::repeat_byte(0x11)),
                    ScanFrontierOrigin::Genesis,
                ),
            )
            .unwrap();
        assert_eq!(frontier.coordinate().block_number(), 100);
        assert_eq!(
            updater.exchange_scan_frontier(exchange_id).unwrap(),
            Some(frontier)
        );
        assert!(updater
            .exchange_discovered_from_genesis(CHAIN, exchange_id)
            .unwrap());
        assert!(
            updater.pool_sync_subjects(exchange_id).unwrap().is_empty(),
            "the seeded pool has no cursor row yet"
        );
    }

    // Public reset purges pools, discovery state, cursors, and receipts while
    // keeping the exchange configuration active.
    let reset = PoolLifecycleWriter::open(&path)
        .unwrap()
        .reset_exchange(exchange_id, "consumer probe reset", 1_000)
        .unwrap();
    assert!(reset.facts.exchange_activated);
    assert!(!reset.facts.discovery_state_present);
    assert!(!reset.facts.discovery_covered_from_genesis);
    assert_eq!(reset.facts.pool_cursors_remaining, 0);
    assert_eq!(reset.facts.receipts_remaining, 0);
    assert!(reset
        .removed
        .iter()
        .any(|count| count.table == "pools" && count.rows == 1));
    assert!(reset
        .removed
        .iter()
        .any(|count| count.table == "exchange_discovery_state" && count.rows == 1));

    {
        let (updater, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        assert_eq!(updater.exchange_scan_frontier(exchange_id).unwrap(), None);
        assert!(!updater
            .exchange_discovered_from_genesis(CHAIN, exchange_id)
            .unwrap());
        assert_eq!(
            updater.pool_sync_subjects(exchange_id).unwrap(),
            [] as [degenbot_db::sync::PoolSubject; 0]
        );
        assert_eq!(
            updater.active_exchanges(CHAIN).unwrap().len(),
            1,
            "the active configuration row survives the reset"
        );
    }

    // Deactivation names what it found and leaves the configuration row intact.
    let outcome = ExchangeConfigWriter::open(&path)
        .unwrap()
        .deactivate_named(CHAIN, "uniswap_v3")
        .unwrap();
    assert_eq!(
        outcome,
        degenbot_db::exchange_config::ExchangeDeactivation::Deactivated { exchange_id }
    );
    let (reader, _state) = DegenbotDb::open(&path).unwrap();
    assert_eq!(
        reader.fetch_active_exchanges_by_chain(CHAIN).unwrap(),
        [] as [degenbot_db::rows::ExchangeRow; 0]
    );
    assert_eq!(
        reader.fetch_exchange(exchange_id).unwrap().unwrap().name,
        "uniswap_v3"
    );
}
