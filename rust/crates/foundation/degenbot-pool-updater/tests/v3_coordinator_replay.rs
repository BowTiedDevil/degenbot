//! Real V3 coordinator-discovery replay proof over the retained committed
//! cassette: the coordinator's `V3PoolAdapter::scan_events` issues the
//! PoolCreated + Mint + Burn + Swap topic0 OR-group request and must discover
//! the recorded pool through `CassetteReplayTransport` without a fixture gap.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{PoolSyncAdapter, V3AdapterSpec, V3EventPayload, V3PoolAdapter};
use degenbot_rpc::cassette::Cassette;
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use rusqlite::Connection;
use tempfile::TempDir;

const CHAIN: i64 = 1;

fn factory() -> Address {
    "0x1F98431c8aD98523631AE4a59f267346ea31F984"
        .parse()
        .unwrap()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
}

fn seeded_exchange() -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v3-replay.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        db.upsert_exchange(CHAIN, "uniswap_v3", factory(), None)
            .unwrap()
            .id
    };
    (dir, path, exchange_id)
}

/// The retained V3 cassette now serves the LIVE coordinator V3 scan request
/// (the four-topic OR group, canonicalized with sorted topic options), and
/// driving the real V3 adapter over it discovers the recorded pool instead of
/// returning a fixture gap.
#[test]
fn v3_adapter_discovers_recorded_pool_from_coordinator_multi_topic_cassette() {
    let cassette_path =
        repo_root().join("tests/fixtures/cassettes/pool_v3_created_26102622-26102626.json.zst");
    let cassette = Cassette::from_artifact(&cassette_path).expect("retained cassette decodes");
    let transport = CassetteReplayTransport::new(cassette);
    let (_dir, db_path, exchange_id) = seeded_exchange();

    let served = {
        let (fixture, _state) = FixtureDb::open_for_writes(&db_path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut adapter = V3PoolAdapter::new(
            &updater,
            Arc::new(transport.as_alloy_provider()),
            V3AdapterSpec {
                exchange_id,
                chain_id: CHAIN,
                factory: factory(),
                kind: String::from("uniswap_v3"),
                fee_denominator: 1_000_000,
            },
            &[],
        )
        .unwrap();
        let through = BlockCoordinate::new(26_102_626, B256::repeat_byte(0xaa));
        let receipt = adapter
            .scan_events(26_102_621, through)
            .expect("coordinator V3 discovery scan serves from the cassette without a fixture gap");
        assert_eq!(receipt.scanned_from(), Some(26_102_621));
        let events = receipt.into_events();
        assert_eq!(events.len(), 1, "the cassette records one discovery event");
        let event = &events[0];
        assert_eq!(event.block_number(), 26_102_624);
        assert_eq!(event.log_index(), 7);
        assert_eq!(event.subject(), PoolSubject::Pool { id: 1 });
        assert_eq!(event.discovers(), Some(PoolSubject::Pool { id: 1 }));
        let V3EventPayload::Creation(creation) = event.payload() else {
            panic!("expected a PoolCreated discovery event");
        };
        assert_eq!(
            creation.address(),
            "0x1cd938df5700d97b393dd9ad3bd5ff2dd7fa8e13"
                .parse::<Address>()
                .unwrap()
        );
        assert!(!creation.row_exists());
        assert_eq!(creation.tick_spacing(), 60);
        transport.served_snapshot()
    };

    assert_eq!(
        served.requests, served.served,
        "every coordinator scan request must be a served ledger entry: {served:?}"
    );
    assert_eq!(served.requests, 1, "one V3 discovery scan round trip");
    assert_eq!(
        served
            .per_method
            .get("eth_getLogs")
            .map_or(0, |method| method.served),
        1,
        "the scan serves the coordinator's eth_getLogs OR-group request: {served:?}"
    );

    let conn = Connection::open(&db_path).unwrap();
    let (address, kind, stored_exchange): (String, String, i64) = conn
        .query_row(
            "SELECT address, kind, exchange_id FROM pools WHERE chain = ?1",
            [CHAIN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        address.parse::<Address>().unwrap(),
        "0x1cd938df5700d97b393dd9ad3bd5ff2dd7fa8e13"
            .parse::<Address>()
            .unwrap()
    );
    assert_eq!(kind, "uniswap_v3");
    assert_eq!(stored_exchange, exchange_id);
}
