//! Real V3 coordinator-discovery replay proof over the retained committed
//! cassette: the coordinator's `V3PoolAdapter::scan_events` issues the
//! PoolCreated-only discovery request and must discover the recorded pool
//! through `CassetteReplayTransport` without a fixture gap.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::coordinator::FoldOutcome;
use degenbot_pool_updater::{
    AdapterError, DbPoolSyncStore, PoolSyncAdapter, PoolSyncStore, ScanSpool, SpoolSubjectKey,
    V3AdapterSpec, V3EventPayload, V3PoolAdapter,
};
use degenbot_rpc::cassette::{entry_digest, entry_key, Cassette, CassetteEntry, CassetteResponse};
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

#[expect(clippy::doc_markdown)]
/// The retained V3 cassette's recorded getLogs answer is re-keyed under the
/// LIVE coordinator V3 discovery request (PoolCreated only; the capture
/// predates the narrower topic filter and holds the four-topic OR group's
/// answer), and driving the real V3 adapter over it discovers the recorded
/// pool instead of returning a fixture gap.
#[test]
#[expect(clippy::too_many_lines)]
fn v3_adapter_discovers_recorded_pool_from_coordinator_multi_topic_cassette() {
    let cassette_path =
        repo_root().join("tests/fixtures/cassettes/pool_v3_created_26102622-26102626.json.zst");
    let mut cassette = Cassette::from_artifact(&cassette_path).expect("retained cassette decodes");
    // The retained capture recorded the old four-topic OR-group request;
    // re-key its answer under the current PoolCreated-only discovery request.
    let recorded_key = cassette
        .entries
        .keys()
        .find(|key| key.starts_with("[\"eth_getLogs\"") && key.contains("26102622"))
        .cloned()
        .expect("the retained cassette holds the range's getLogs answer");
    let recorded = cassette.entries[&recorded_key].clone();
    let discovery_key = entry_key(
        "eth_getLogs",
        &serde_json::json!([{
            "address": "0x1f98431c8ad98523631ae4a59f267346ea31f984",
            "fromBlock": "26102622",
            "toBlock": "26102626",
            "topics": [degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC.to_string()],
        }]),
    );
    cassette.entries.insert(discovery_key, recorded);
    // The streaming log API verifies chunk boundary headers; the retained
    // capture predates those boundary reads, so the replay fixture supplies
    // the two canonical boundary headers for its single 26102622..=26102626
    // chunk. The captured eth_getLogs answer is untouched.
    for number in [26_102_622_u64, 26_102_626] {
        let result = serde_json::json!({
            "number": number.to_string(),
            "hash": format!("0x{:064x}", number),
            "parentHash": format!("0x{:064x}", number.saturating_sub(1)),
        });
        let response = CassetteResponse::Success { result };
        let key = entry_key(
            "eth_getBlockByNumber",
            &serde_json::json!([format!("0x{number:x}"), false]),
        );
        cassette.entries.insert(
            key,
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    }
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
        let mut spool = ScanSpool::acquire(exchange_id);
        let scanned = adapter
            .scan_window(26_102_621, through, None, &mut spool)
            .expect("coordinator V3 discovery scan serves from the cassette without a fixture gap")
            .expect("the production V3 adapter selects the spooled streaming path");
        assert_eq!(scanned, 26_102_621);
        assert_eq!(spool.subject_count(), 1, "one discovery candidate spooled");
        let keys = spool.subjects_ordered();
        let SpoolSubjectKey::V2V3Candidate { identity } = &keys[0] else {
            panic!("expected a V2/V3 creation candidate key");
        };
        assert_eq!(
            identity.parse::<Address>().unwrap(),
            "0x1cd938df5700d97b393dd9ad3bd5ff2dd7fa8e13"
                .parse::<Address>()
                .unwrap()
        );
        let records = spool.take_subject_records(&keys[0]).unwrap();
        assert_eq!(records.len(), 1, "the cassette records one discovery event");
        let record = &records[0];
        assert!(record.is_discovery);
        assert_eq!(record.block_number, 26_102_624);
        assert_eq!(record.log_index, 7);
        let V3EventPayload::Creation(creation) = &record.payload else {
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
        let conn = Connection::open(&db_path).unwrap();
        let named_before_fold: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pools WHERE chain = ?1",
                [CHAIN],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            named_before_fold, 0,
            "the scan writes no main-DB pool identity before the fold"
        );
        let payload = record.payload.clone();
        let block = record.block_number;
        let log_index = record.log_index;
        let key = keys[0].clone();
        let mut store = DbPoolSyncStore::new(&updater, exchange_id);
        let outcome = store
            .fold_atomically(&mut |tx| {
                let subject = adapter.fold_discovery(&key, &payload, tx)?;
                let event = degenbot_pool_updater::PoolSyncEvent::new(
                    subject,
                    block,
                    log_index,
                    payload.clone(),
                )
                .with_discovery(subject);
                adapter.fold_subject_events(subject, &[event], None, tx)?;
                tx.register(&[subject])
                    .map_err(|error| AdapterError::Other(format!("register failed: {error}")))?;
                Ok(FoldOutcome {
                    traces: Vec::new(),
                    discoveries: vec![subject],
                    advancing: Vec::new(),
                    late: Vec::new(),
                    applied: 1,
                })
            })
            .expect("the commit-time fold names the discovery inside one transaction");
        assert_eq!(outcome.discoveries, vec![PoolSubject::Pool { id: 1 }]);
        drop(conn);
        transport.served_snapshot()
    };

    assert_eq!(
        served.requests, served.served,
        "every coordinator scan request must be a served ledger entry: {served:?}"
    );
    assert_eq!(
        served
            .per_method
            .get("eth_getLogs")
            .map_or(0, |method| method.served),
        1,
        "the scan serves the coordinator's eth_getLogs OR-group request: {served:?}"
    );
    assert_eq!(
        served
            .per_method
            .get("eth_getBlockByNumber")
            .map_or(0, |method| method.served),
        2,
        "the streaming API reads the two chunk boundary headers: {served:?}"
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
