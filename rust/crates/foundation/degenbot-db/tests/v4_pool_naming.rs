//! The V4 creation carve-out's naming door (ADR-119 D6, card IN5VQV): the
//! family must be able to NAME the `managed_pools` row its own application
//! writes, instead of probing `MAX(managed_pools.id) + 1` and verifying after the
//! fact.
//!
//! What these tests pin, in order:
//! - the door returns the id BEFORE any detail row exists, and that id is the one
//!   the coordinator can key a cursor and a receipt by (naming, not guessing);
//! - a second call for the same identity is idempotent (a duplicate `Initialize`
//!   never mints a second row);
//! - two pools created in one transaction keep their own identities, so nothing is
//!   cross-wired between a base row and another pool's detail row;
//! - a chunk that fails AFTER the door still rolls back completely — no base row,
//!   no detail row, no cursor.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use alloy::primitives::Address;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::{pool_sync_family, EventPosition, PoolSubject, PoolSyncError};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;

fn manager_address() -> String {
    Address::repeat_byte(0xcc).to_checksum(None)
}

fn pool_hash(seed: u8) -> String {
    format!("0x{}", format!("{seed:02x}").repeat(32))
}

/// A temp DB with one exchange, one `PoolManager`, and two tokens — no pools yet.
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("naming.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![manager_address(), CHAIN, exchange.id],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

/// The two token rows a V4 detail row references (currency ids 1 and 2).
fn seed_tokens(conn: &Connection) {
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
        params![
            CHAIN,
            Address::repeat_byte(0x01).to_checksum(None),
            Address::repeat_byte(0x02).to_checksum(None)
        ],
    )
    .unwrap();
}

fn managed_pool_rows(path: &std::path::Path) -> Vec<i64> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT id FROM managed_pools ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The v18 backfill is LOUD (B5-C2/B5-C3): a legacy file carrying one identity on
/// two managed pools is refused BY NAME, the step rolls back, and no partial
/// identity record survives — because `OR IGNORE` would silently leave one of
/// those pools un-nameable and mint a third row on its next `Initialize`.
#[test]
fn a_legacy_identity_collision_is_refused_by_name_and_rolls_back() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("collision.db");
    {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![manager_address(), CHAIN, exchange.id],
        )
        .unwrap();
        seed_tokens(&conn);
        // Two managed pools, ONE identity: legal before v18, which is the point.
        conn.execute_batch(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1), \
             (2, 'uniswap_v4', 1);",
        )
        .unwrap();
        for id in [1, 2] {
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
                 currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
                 VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1000000, 60)",
                params![
                    id,
                    pool_hash(0x77),
                    Address::repeat_byte(0xdd).to_checksum(None)
                ],
            )
            .unwrap();
        }
        // Rewind to the pre-v18 shape: no identity record, stamp 17.
        conn.execute_batch(
            "DROP TABLE managed_pool_identities; \
             UPDATE _degenbot_db_schema_version SET schema_version = 17;",
        )
        .unwrap();
    }

    let maintenance = degenbot_db::maintenance::MaintenanceGuard::acquire(&path).unwrap();
    let outcome = degenbot_db::ops::upgrade_database(&maintenance);
    drop(maintenance);
    let error = outcome.expect_err("a colliding legacy identity must refuse the step");
    // The step error carries the SQLite failure as its `source`; that is where
    // the named collision lives.
    let rendered = std::error::Error::source(&error)
        .map_or_else(|| error.to_string(), std::string::ToString::to_string);
    assert!(
        rendered.contains("identity collision") && rendered.contains(&pool_hash(0x77)),
        "the refusal names the colliding identity, got: {rendered}"
    );

    // Rolled back, not partial: the stamp is still 17 and no identity row exists.
    let conn = Connection::open(&path).unwrap();
    let stamp: i64 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stamp, 17,
        "the failed step rolled back to the last-good stamp"
    );
    let table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
             AND name = 'managed_pool_identities'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table, 0, "no identity record survives a refused step");
}

/// The positive twin: a legacy file whose identities are distinct migrates with
/// ONE identity record per managed pool — no row is silently dropped.
#[test]
fn a_legacy_file_with_distinct_identities_migrates_one_record_per_pool() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("distinct.db");
    {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![manager_address(), CHAIN, exchange.id],
        )
        .unwrap();
        seed_tokens(&conn);
        conn.execute_batch(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1), \
             (2, 'uniswap_v4', 1);",
        )
        .unwrap();
        for (id, seed) in [(1, 0x88), (2, 0x99)] {
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
                 currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
                 VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1000000, 60)",
                params![
                    id,
                    pool_hash(seed),
                    Address::repeat_byte(0xdd).to_checksum(None)
                ],
            )
            .unwrap();
        }
        conn.execute_batch(
            "DROP TABLE managed_pool_identities; \
             UPDATE _degenbot_db_schema_version SET schema_version = 17;",
        )
        .unwrap();
    }

    let maintenance = degenbot_db::maintenance::MaintenanceGuard::acquire(&path).unwrap();
    degenbot_db::ops::upgrade_database(&maintenance).unwrap();
    drop(maintenance);

    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    // Both pools are nameable: each identity resolves to its own existing row.
    for (id, seed) in [(1_i64, 0x88_u8), (2_i64, 0x99_u8)] {
        let resolved = db
            .pool_sync_transaction::<(i64, bool), PoolSyncError>(1, |tx| {
                Ok(pool_sync_family::find_or_create_v4_managed_pool(
                    tx.connection(),
                    CHAIN,
                    &manager_address(),
                    &pool_hash(seed),
                )?)
            })
            .unwrap();
        assert_eq!(
            resolved,
            (id, false),
            "every migrated pool keeps a nameable identity"
        );
    }
}

/// B5-C2: the DIRECT `&self` wrapper is atomic on its own — a failure on the
/// identity insert must not leave an already-committed base row (the half-named
/// state the door exists to prevent).
///
/// The failure is injected at the identity insert with a trigger, because the two
/// real constraint failures are UNREACHABLE through this door by construction:
/// the lookup key IS the UNIQUE key (an existing identity is found, never
/// re-inserted), and the hash is parsed as a `PoolId` and canonicalised before the
/// base insert (so the CHECK cannot fire). The trigger isolates exactly the window
/// the finding named — statement two failing after statement one succeeded.
#[test]
fn the_direct_naming_wrapper_rolls_the_base_row_back_when_the_identity_insert_fails() {
    let (_dir, path, exchange_id) = seeded();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER inject_identity_failure BEFORE INSERT ON managed_pool_identities \
             BEGIN SELECT RAISE(ABORT, 'injected identity failure'); END;",
        )
        .unwrap();
    }
    let (handle, _state) = degenbot_db::DegenbotDb::open_for_writes(&path).unwrap();
    let refused = handle
        .find_or_create_v4_managed_pool(CHAIN, &manager_address(), &pool_hash(0xab))
        .unwrap_err();
    assert!(
        refused.to_string().contains("injected identity failure"),
        "the identity insert's failure is surfaced, got {refused:?}"
    );
    {
        let conn = Connection::open(&path).unwrap();
        let managed: i64 = conn
            .query_row("SELECT COUNT(*) FROM managed_pools", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            managed, 0,
            "the failed call committed no base row — the wrapper is atomic"
        );
        conn.execute_batch("DROP TRIGGER inject_identity_failure;")
            .unwrap();
    }
    // With the injected failure gone the same call succeeds, so the refusal was
    // the injection and not the door.
    let (handle, _state) = degenbot_db::DegenbotDb::open_for_writes(&path).unwrap();
    let (id, created) = handle
        .find_or_create_v4_managed_pool(CHAIN, &manager_address(), &pool_hash(0xab))
        .unwrap();
    assert!(created);
    let conn = Connection::open(&path).unwrap();
    let identity: i64 = conn
        .query_row(
            "SELECT managed_pool_id FROM managed_pool_identities WHERE manager_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(identity, id, "base row and identity landed together");
    let _ = exchange_id;
}

/// B5-S2(b): the identity CHECK enforces canonical lowercase HEX, not merely a
/// `0x` prefix and a length — a 66-character non-hex string is refused at the
/// table boundary.
#[test]
fn the_identity_check_refuses_a_non_hex_pool_hash() {
    let (_dir, path, _exchange_id) = seeded();
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
        [],
    )
    .unwrap();
    let non_hex = format!("0x{}", "z".repeat(64));
    let refused = conn
        .execute(
            "INSERT INTO managed_pool_identities (managed_pool_id, manager_id, pool_hash) \
             VALUES (1, 1, ?1)",
            params![non_hex],
        )
        .unwrap_err();
    assert!(
        refused.to_string().contains("CHECK"),
        "a non-hex hash is refused by the CHECK, got {refused:?}"
    );
    // And an UPPERCASE spelling of a valid hash is refused too: the record states
    // canonical text only, so the naming lookup can never miss a stored identity.
    let mixed = format!("0x{}", "AB".repeat(32));
    let refused = conn
        .execute(
            "INSERT INTO managed_pool_identities (managed_pool_id, manager_id, pool_hash) \
             VALUES (1, 1, ?1)",
            params![mixed],
        )
        .unwrap_err();
    assert!(
        refused.to_string().contains("CHECK"),
        "a non-canonical spelling is refused, got {refused:?}"
    );
}

/// B5-S2: naming refuses a hash that is not a `PoolId` BEFORE any row is written,
/// so a bad identity cannot leave a base row behind.
#[test]
fn naming_refuses_a_non_pool_id_hash_before_writing_anything() {
    let (_dir, path, exchange_id) = seeded();
    let (_db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let (handle, _state) = degenbot_db::DegenbotDb::open_for_writes(&path).unwrap();
    let refused = handle
        .find_or_create_v4_managed_pool(CHAIN, &manager_address(), "0xnot-a-pool-id")
        .unwrap_err();
    assert!(
        refused.to_string().contains("not a PoolId"),
        "the refusal names the shape, got {refused:?}"
    );
    let conn = Connection::open(&path).unwrap();
    let managed: i64 = conn
        .query_row("SELECT COUNT(*) FROM managed_pools", [], |row| row.get(0))
        .unwrap();
    assert_eq!(managed, 0, "no base row was minted by the refused name");
    let _ = exchange_id;
}

/// B5-S2(a): a legacy file whose V4 hash is stored in UPPERCASE migrates to the
/// CANONICAL spelling, so the naming lookup finds it instead of minting a second
/// managed pool for the same identity.
#[test]
fn a_mixed_case_legacy_hash_migrates_to_the_canonical_spelling() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mixed-case.db");
    let canonical = pool_hash(0xcd);
    let uppercase = format!("0x{}", canonical.strip_prefix("0x").unwrap().to_uppercase());
    {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![manager_address(), CHAIN, exchange.id],
        )
        .unwrap();
        seed_tokens(&conn);
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (1, ?1, ?2, 1, 2, 0, 0, 1000000, 60)",
            params![uppercase, Address::repeat_byte(0xdd).to_checksum(None)],
        )
        .unwrap();
        conn.execute_batch(
            "DROP TABLE managed_pool_identities; \
             UPDATE _degenbot_db_schema_version SET schema_version = 17;",
        )
        .unwrap();
    }

    let maintenance = degenbot_db::maintenance::MaintenanceGuard::acquire(&path).unwrap();
    degenbot_db::ops::upgrade_database(&maintenance).unwrap();
    drop(maintenance);

    let conn = Connection::open(&path).unwrap();
    let stored: String = conn
        .query_row(
            "SELECT pool_hash FROM managed_pool_identities WHERE managed_pool_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, canonical, "the legacy spelling is canonicalised");
    let stamp: i64 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamp, i64::from(degenbot_db::schema::RUST_SCHEMA_VERSION));
    drop(conn);

    // The naming lookup finds the migrated identity instead of minting a second.
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let resolved = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(1, |tx| {
            Ok(pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &canonical,
            )?)
        })
        .unwrap();
    assert_eq!(resolved, (1, false), "the canonical identity is nameable");
}

/// Naming, not guessing: the door states the id before the detail row exists, and
/// the family can key the coordinator's cursor and receipt by it immediately.
#[test]
fn find_or_create_names_the_row_before_its_detail_write() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let created = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            let (id, created) = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x11),
            )?;
            assert!(created, "the pool is new");
            // The id is known BEFORE the detail row exists...
            let details: i64 = tx.connection().query_row(
                "SELECT COUNT(*) FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
                params![id],
                |row| row.get(0),
            )?;
            assert_eq!(details, 0, "the door names the row it has not detailed yet");
            // ...so the cursor and the receipt are keyed by an id the family
            // already holds, never by an id discovered after the write.
            tx.register(&[PoolSubject::ManagedPool { id }])?;
            tx.record_receipts(
                PoolSubject::ManagedPool { id },
                &[EventPosition::new(90, 1)],
            )?;
            Ok((id, created))
        })
        .unwrap();
    let (id, created) = created;
    assert!(created);
    assert_eq!(managed_pool_rows(&path), vec![id]);
    assert_eq!(
        db.pool_sync_subjects(exchange_id).unwrap(),
        vec![PoolSubject::ManagedPool { id }],
        "the cursor is keyed by the door's own id"
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(
            exchange_id,
            PoolSubject::ManagedPool { id },
            EventPosition::new(90, 1),
            degenbot_db::sync::BlockCoordinate::new(
                100,
                alloy::primitives::B256::repeat_byte(0xaa)
            ),
        )
        .unwrap(),
        degenbot_db::sync::ReceiptVerdict::Present,
        "the receipt is keyed by the door's own id"
    );
}

/// A duplicate `Initialize` for an identity the catalogue already holds returns
/// the SAME row: the carve-out never mints a second pool for one identity.
#[test]
fn a_duplicate_initialize_names_the_existing_row() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let first = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            Ok(pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x22),
            )?)
        })
        .unwrap();
    // Detail the row, as the family's snapshot write would.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1000000, 60)",
            params![
                first.0,
                pool_hash(0x22),
                Address::repeat_byte(0xdd).to_checksum(None)
            ],
        )
        .unwrap();
    }
    let second = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            Ok(pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x22),
            )?)
        })
        .unwrap();
    assert_eq!(
        second,
        (first.0, false),
        "the identity resolves to the existing row, created=false"
    );
    assert_eq!(managed_pool_rows(&path), vec![first.0]);
}

/// The window the door exists for: TWO names for one identity, both taken BEFORE
/// any detail write (a duplicate `Initialize` inside one batch). The first name
/// creates the base row and its identity record atomically; the second must
/// resolve to that same id instead of minting a second row — otherwise the
/// coordinator would key one pool's `Discovered` cursor and its receipts to two
/// different ids.
#[test]
fn two_names_before_any_detail_write_mint_one_row() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let outcome = db
        .pool_sync_transaction::<(i64, bool, i64, bool), PoolSyncError>(exchange_id, |tx| {
            let (first, first_created) = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x55),
            )?;
            // NO detail write here: the family names the row before it writes it.
            let (second, second_created) = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x55),
            )?;
            Ok((first, first_created, second, second_created))
        })
        .unwrap();
    let (first, first_created, second, second_created) = outcome;
    assert!(first_created, "the pool is new on the first name");
    assert!(
        !second_created,
        "the second name must resolve to the SAME row, not mint another"
    );
    assert_eq!(first, second, "one identity names one row");
    assert_eq!(
        managed_pool_rows(&path),
        vec![first],
        "one identity must not mint two managed_pools rows"
    );
    // Still true once the detail row exists, and after a restart.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1000000, 60)",
            params![
                first,
                pool_hash(0x55),
                Address::repeat_byte(0xdd).to_checksum(None)
            ],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let after = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            Ok(pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x55),
            )?)
        })
        .unwrap();
    assert_eq!(after, (first, false));
}

/// Two pools created in one unit of work keep their own identities: the base row
/// and its detail row are never cross-wired.
#[test]
fn two_creations_in_one_unit_keep_their_own_identities() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let ids = db
        .pool_sync_transaction::<(i64, i64), PoolSyncError>(exchange_id, |tx| {
            let (first, _) = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x33),
            )?;
            let (second, _) = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x44),
            )?;
            for (id, seed) in [(first, 0x33), (second, 0x44)] {
                tx.connection().execute(
                    "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, \
                     currency0_id, currency1_id, fee_currency0, fee_currency1, \
                     fee_denominator, tick_spacing) VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1000000, 60)",
                    params![
                        id,
                        pool_hash(seed),
                        Address::repeat_byte(0xdd).to_checksum(None)
                    ],
                )?;
            }
            Ok((first, second))
        })
        .unwrap();
    assert_ne!(ids.0, ids.1, "two identities, two rows");
    let conn = Connection::open(&path).unwrap();
    for (id, seed) in [(ids.0, 0x33), (ids.1, 0x44)] {
        let stored: String = conn
            .query_row(
                "SELECT pool_hash FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stored,
            pool_hash(seed),
            "row {id} keeps the identity the door named for it"
        );
    }
}

/// A chunk that fails after the door rolls back completely: no base row, no detail
/// row, no cursor — the shape the consumer's verify-then-abort used to assert.
#[test]
fn a_chunk_that_fails_after_the_door_rolls_back_completely() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let refused = db.pool_sync_transaction::<(), PoolSyncError>(exchange_id, |tx| {
        let (id, _) = pool_sync_family::find_or_create_v4_managed_pool(
            tx.connection(),
            CHAIN,
            &manager_address(),
            &pool_hash(0x55),
        )?;
        tx.connection().execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1000000, 60)",
            params![
                id,
                pool_hash(0x55),
                Address::repeat_byte(0xdd).to_checksum(None)
            ],
        )?;
        tx.register(&[PoolSubject::ManagedPool { id }])?;
        // A later step of the same chunk refuses.
        tx.commit_snapshot(
            degenbot_db::sync::BlockCoordinate::new(
                100,
                alloy::primitives::B256::repeat_byte(0xaa),
            ),
            &[PoolSubject::Pool { id: 999 }],
        )?;
        Ok(())
    });
    assert!(
        matches!(
            refused,
            Err(PoolSyncError::UnknownSubject { .. } | PoolSyncError::CursorMissing { .. })
        ),
        "{refused:?}"
    );
    assert_eq!(
        managed_pool_rows(&path),
        Vec::<i64>::new(),
        "the base row the door created rolled back with the chunk"
    );
    let conn = Connection::open(&path).unwrap();
    let details: i64 = conn
        .query_row("SELECT COUNT(*) FROM uniswap_v4_pools", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(details, 0, "the detail row rolled back too");
    assert_eq!(
        db.pool_sync_subjects(exchange_id).unwrap(),
        Vec::new(),
        "and the cursor naming that row never landed"
    );
}
