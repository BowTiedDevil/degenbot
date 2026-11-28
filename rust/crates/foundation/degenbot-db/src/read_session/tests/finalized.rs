//! The typed finalized proof against real temporary `SQLite` and local
//! immediate-future providers: two-phase acquisition, the proof transaction's
//! checks, and its coherence under a writer that commits beside it.

#![expect(clippy::unwrap_used, clippy::panic)]

use std::cell::RefCell;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use alloy::primitives::B256;
use rusqlite::Connection;
use tempfile::TempDir;

use crate::connection::DegenbotDb;
use crate::projection::{
    write_projection_unit_on_conn, CursorAnchor, DeltaJournalEntry, LogCoordinate,
    ProjectionCursor, ProjectionError, ProjectionUnit,
};
use crate::read_session::{
    CursorHashConflict, CursorPeek, FinalityEvidence, FinalityFacts, Observation, ObservationError,
    ObservationFacts, ObservationProvider, Observe, ReadError, ReadSession, Refusal, ScopeStatus,
    OBSERVATION_MAX_AGE_MS,
};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{CursorOrigin, Health, Lifecycle, Mode};
use crate::sync::registry::{RunRegistry, RunStart, StartedRun, StatusUpdate};
use degenbot_core::canonical_head::ChainAnchor;

use super::{database, reader, scope, MARKET, NOW_MS};

/// The prover's cursor sits well inside the finalized window, so a valid proof
/// never depends on the head the provider happened to see.
const HEIGHT: u64 = 100;
const WATERMARK: u64 = HEIGHT + 20;
const HEAD: i64 = 200;
const NUMERIC_CURSOR: i64 = 99;
/// A committed range end past the last journaled event: the trailing empty tail.
const TRAIL_RANGE_END: u64 = HEIGHT + 15;

/// The block hash the projection writer stores at `height`.
fn stored_hash(height: u64) -> B256 {
    B256::repeat_byte(u8::try_from(height % 256).unwrap())
}

/// A canonical hash that is not the stored one at the same height.
fn other_hash() -> B256 {
    B256::repeat_byte(0xee)
}

/// The stored form of a cursor hash.
fn hex(value: B256) -> String {
    format!("{value:#x}")
}

/// A transaction hash unique to one unit's height: two positions must never
/// share one transaction identity.
fn tx_hash(height: u64) -> B256 {
    B256::repeat_byte(u8::try_from(height % 256).unwrap() | 0x80)
}

/// A std-only driver for the immediate futures the test providers return: no
/// new dev dependency, and no assumption that a future resolves on its first
/// poll beyond what the test fakes promise.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

fn observation_facts() -> ObservationFacts {
    ObservationFacts {
        observed_at_ms: NOW_MS,
        chain_head: HEAD,
        finalized: Some(WATERMARK),
    }
}

fn finality_facts(peek: CursorPeek, canonical: B256) -> FinalityFacts {
    FinalityFacts {
        observation: observation_facts(),
        cursor_height: peek.height(),
        canonical_cursor_hash: Some(canonical),
    }
}

/// An injected provider fake: it answers immediately, records what it was
/// asked, and can prove the read layer never called it under a transaction.
struct FakeProvider<'db> {
    observation: ObservationFacts,
    finality: FinalityFacts,
    failure: Option<ObservationError>,
    calls: RefCell<Vec<&'static str>>,
    peeks: RefCell<Vec<CursorPeek>>,
    connection_probe: Option<&'db DegenbotDb>,
}

impl<'db> FakeProvider<'db> {
    fn new(peek: CursorPeek, canonical: B256) -> Self {
        Self {
            observation: observation_facts(),
            finality: finality_facts(peek, canonical),
            failure: None,
            calls: RefCell::new(Vec::new()),
            peeks: RefCell::new(Vec::new()),
            connection_probe: None,
        }
    }

    fn probing(peek: CursorPeek, canonical: B256, db: &'db DegenbotDb) -> Self {
        Self {
            connection_probe: Some(db),
            ..Self::new(peek, canonical)
        }
    }

    fn failing(error: ObservationError, peek: CursorPeek) -> Self {
        Self {
            failure: Some(error),
            ..Self::new(peek, stored_hash(HEIGHT))
        }
    }

    fn outside_a_transaction(&self) {
        if let Some(db) = self.connection_probe {
            assert!(
                db.try_lock().is_some(),
                "acquisition runs before the read transaction, never inside one"
            );
        }
    }
}

type FactFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ObservationError>> + 'a>>;

impl ObservationProvider for FakeProvider<'_> {
    type Observe<'a>
        = FactFuture<'a, ObservationFacts>
    where
        Self: 'a;

    type Finalize<'a>
        = FactFuture<'a, FinalityFacts>
    where
        Self: 'a;

    fn observe(&self) -> Self::Observe<'_> {
        self.calls.borrow_mut().push("observe");
        self.outside_a_transaction();
        Box::pin(async move {
            match self.failure.as_ref() {
                Some(failure) => Err(failure.clone()),
                None => Ok(self.observation),
            }
        })
    }

    fn finalize(&self, peek: CursorPeek) -> Self::Finalize<'_> {
        self.calls.borrow_mut().push("finalize");
        self.peeks.borrow_mut().push(peek);
        self.outside_a_transaction();
        Box::pin(async move {
            match self.failure.as_ref() {
                Some(failure) => Err(failure.clone()),
                None => Ok(self.finality),
            }
        })
    }
}

/// The writer the prover observes: it holds the fence, owns the run record, and
/// commits authoritative exact cursors through the projection writer.
struct AaveWriter {
    fence: Option<ProjectionWriterGuard>,
    conn: Connection,
    registry: RunRegistry,
    run: StartedRun,
    cursor: ProjectionCursor,
}

impl AaveWriter {
    fn following(db: &Path, height: u64, origin: Option<CursorOrigin>) -> Self {
        Self::range_ended(db, height, height, origin)
    }

    /// A run whose last journaled event is at `event_height` and whose committed
    /// range ends at `range_end`: a trailing empty block range, where the
    /// terminal hash is the range end's and no event names it.
    fn range_ended(
        db: &Path,
        event_height: u64,
        range_end: u64,
        origin: Option<CursorOrigin>,
    ) -> Self {
        let scope = scope(db);
        let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&scope)).unwrap();
        let mut conn = Connection::open(db).unwrap();
        seed_market(&conn);
        let cursor = commit_unit(
            &mut conn,
            event_height,
            range_end,
            CursorAnchor::First {
                replaces_numeric_cursor: Some(u64::try_from(NUMERIC_CURSOR).unwrap()),
            },
        );
        let registry = RunRegistry::new(db).unwrap();
        let run = registry
            .start(
                &mut conn,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: None,
                    family: None,
                    pending_action_resolved: false,
                    now_ms: NOW_MS,
                },
            )
            .unwrap();
        let mut writer = Self {
            fence: Some(guard),
            conn,
            registry,
            run,
            cursor,
        };
        writer.record_terminal(range_end);
        writer.record(
            StatusUpdate {
                lifecycle: Some(Lifecycle::Following),
                cursor_origin: origin,
                observed_head: Some(HEAD),
                ..StatusUpdate::default()
            },
            NOW_MS,
        );
        writer
    }

    /// Move the registry's mirrored terminal cursor and its hash together.
    fn record_terminal(&mut self, range_end: u64) {
        self.record(
            StatusUpdate {
                cursor: Some(i64::try_from(range_end).unwrap()),
                cursor_hash: Some(hex(stored_hash(range_end))),
                ..StatusUpdate::default()
            },
            NOW_MS,
        );
    }

    fn record(&mut self, update: StatusUpdate, now_ms: i64) {
        self.registry
            .record_status(&mut self.conn, &self.run, update, now_ms)
            .unwrap();
    }

    /// Advance the last event, the legacy range end, and the registry mirror
    /// together, which is what a committed unit does.
    fn advance(&mut self, height: u64) {
        let anchor = self.cursor;
        self.cursor = commit_unit(&mut self.conn, height, height, CursorAnchor::At(anchor));
        self.record_terminal(height);
    }

    fn release_fence(&mut self) {
        self.fence = None;
    }
}

fn seed_market(conn: &Connection) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (?1, 1, 'market', 1, ?2)",
        rusqlite::params![MARKET, NUMERIC_CURSOR],
    )
    .unwrap();
}

fn commit_unit(
    conn: &mut Connection,
    event_height: u64,
    range_end: u64,
    anchor: CursorAnchor,
) -> ProjectionCursor {
    let position = LogCoordinate::new(
        ChainAnchor::new(
            1,
            event_height,
            stored_hash(event_height),
            stored_hash(event_height - 1),
        )
        .unwrap(),
        tx_hash(event_height),
        0,
        0,
    );
    let entries = [DeltaJournalEntry {
        position,
        generation: None,
        encoding: "test/v1".to_string(),
    }];
    let transaction = conn.unchecked_transaction().unwrap();
    let committed = write_projection_unit_on_conn(
        &transaction,
        &ProjectionUnit {
            market_id: MARKET,
            chain_id: 1,
            encoding_version: "test/v1",
            entries: &entries,
            range_end_block: range_end,
            anchor,
            checkpoint: None,
        },
    )
    .unwrap()
    .unwrap();
    transaction.commit().unwrap();
    committed
}

/// The `Observe` door's coherent peek, named so the door takes a function
/// rather than a one-call closure.
fn peek_in(session: &ReadSession<'_, Observe>) -> Result<CursorPeek, ReadError> {
    session.cursor_peek()
}

/// The `Observe` door's status, named for the same reason.
fn sync_in(session: &ReadSession<'_, Observe>) -> Result<ScopeStatus, ReadError> {
    session.sync()
}

fn peek_of(db_handle: &DegenbotDb, db: &Path) -> CursorPeek {
    db_handle
        .observe_at(&scope(db), Observation::at(NOW_MS, HEAD), NOW_MS, peek_in)
        .unwrap()
}

fn finalized_evidence(peek: CursorPeek) -> FinalityEvidence {
    let provider = FakeProvider::new(peek, stored_hash(peek.height()));
    block_on(FinalityEvidence::acquire(&provider, peek)).unwrap()
}

fn prove(
    db_handle: &DegenbotDb,
    scope: &ProjectionId,
    evidence: FinalityEvidence,
) -> Result<(), ReadError> {
    db_handle.require_finalized_at(scope, evidence, NOW_MS, |_session| Ok(()))
}

fn refusal_of(outcome: Result<(), ReadError>) -> (Refusal, crate::read_session::ScopeStatus) {
    match outcome {
        Err(ReadError::Refused {
            refusal, status, ..
        }) => (refusal, *status),
        other => panic!("expected a typed refusal, got {other:?}"),
    }
}

#[test]
fn provider_facts_mint_a_fresh_observation_and_refuse_unusable_ones() {
    let provider = FakeProvider::new(
        CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward)),
        other_hash(),
    );
    let observation = block_on(Observation::acquire(&provider)).unwrap();
    assert_eq!(observation.observed_at_ms(), NOW_MS);
    assert_eq!(observation.chain_head(), HEAD);
    assert_eq!(observation.finalized(), Some(WATERMARK));
    assert_eq!(provider.calls.borrow().as_slice(), ["observe"]);

    let mut negative_head = provider.observation;
    negative_head.chain_head = -1;
    let refuses = FakeProvider {
        observation: negative_head,
        ..FakeProvider::new(
            CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward)),
            other_hash(),
        )
    };
    assert_eq!(
        block_on(Observation::acquire(&refuses)).unwrap_err(),
        ObservationError::InvalidFact {
            field: "chain_head",
            value: "-1".to_string(),
        }
    );

    let mut above_head = provider.observation;
    above_head.finalized = Some(u64::try_from(HEAD).unwrap() + 1);
    let refuses = FakeProvider {
        observation: above_head,
        ..FakeProvider::new(
            CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward)),
            other_hash(),
        )
    };
    assert!(matches!(
        block_on(Observation::acquire(&refuses)).unwrap_err(),
        ObservationError::InvalidFact {
            field: "finalized",
            ..
        }
    ));

    let failing = FakeProvider::failing(
        ObservationError::Provider {
            fault: "endpoint unavailable".to_string(),
        },
        CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward)),
    );
    assert_eq!(
        block_on(Observation::acquire(&failing)).unwrap_err(),
        ObservationError::Provider {
            fault: "endpoint unavailable".to_string(),
        }
    );
}

#[test]
fn finality_evidence_binds_the_peek_the_observation_and_the_canonical_hash() {
    let peek = CursorPeek::new(HEIGHT, Some(CursorOrigin::Continuous));
    let provider = FakeProvider::new(peek, other_hash());
    let evidence = block_on(FinalityEvidence::acquire(&provider, peek)).unwrap();

    assert_eq!(evidence.peek(), peek);
    assert_eq!(evidence.watermark(), WATERMARK);
    assert_eq!(evidence.canonical_cursor_hash(), other_hash());
    assert_eq!(
        evidence.observation().finalized(),
        Some(WATERMARK),
        "the evidence carries a fresh observation with the actual watermark"
    );
    assert_eq!(evidence.observation().observed_at_ms(), NOW_MS);
    assert_eq!(provider.calls.borrow().as_slice(), ["finalize"]);
    assert_eq!(
        provider.peeks.borrow().as_slice(),
        [peek],
        "the provider sees the peeked height and origin only"
    );
}

#[test]
fn finality_evidence_refuses_facts_that_miss_the_peek_or_the_finality_data() {
    let peek = CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward));

    let mut advanced = FakeProvider::new(peek, other_hash());
    advanced.finality.cursor_height = HEIGHT + 1;
    assert_eq!(
        block_on(FinalityEvidence::acquire(&advanced, peek)).unwrap_err(),
        ObservationError::CursorHeightMismatch {
            peeked: HEIGHT,
            reported: HEIGHT + 1,
        }
    );

    let mut unfinalized = FakeProvider::new(peek, other_hash());
    unfinalized.finality.observation.finalized = None;
    assert_eq!(
        block_on(FinalityEvidence::acquire(&unfinalized, peek)).unwrap_err(),
        ObservationError::MissingFinalized
    );

    let mut unhashed = FakeProvider::new(peek, other_hash());
    unhashed.finality.canonical_cursor_hash = None;
    assert_eq!(
        block_on(FinalityEvidence::acquire(&unhashed, peek)).unwrap_err(),
        ObservationError::MissingCanonicalHash
    );
}

#[test]
fn a_forward_cursor_at_or_below_the_watermark_proves_finalized() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));

    let proved = db_handle.require_finalized_at(
        &scope(&db),
        finalized_evidence(peek_of(&db_handle, &db)),
        NOW_MS,
        |session| {
            let proof = session.proof();
            assert_eq!(proof.height(), HEIGHT);
            assert_eq!(proof.hash(), stored_hash(HEIGHT));
            assert_eq!(proof.origin(), CursorOrigin::Forward);
            assert_eq!(proof.watermark(), WATERMARK);
            assert_eq!(
                session.finalized_status().lifecycle(),
                Some(Lifecycle::Following)
            );
            assert_eq!(
                proof.status().lifecycle(),
                Some(Lifecycle::Following),
                "the proof carries the status its transaction read"
            );
            assert_eq!(
                session.observation().finalized(),
                Some(WATERMARK),
                "the admitted session exposes the evidence's observation"
            );
            Ok(())
        },
    );
    assert!(
        proved.is_ok(),
        "a finalized forward cursor proves, got {proved:?}"
    );
}

#[test]
fn a_continuous_cursor_proves_finalized() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Continuous));

    let proved = db_handle.require_finalized_at(
        &scope(&db),
        finalized_evidence(peek_of(&db_handle, &db)),
        NOW_MS,
        |session| {
            assert_eq!(session.proof().origin(), CursorOrigin::Continuous);
            Ok(())
        },
    );
    assert!(
        proved.is_ok(),
        "a finalized continuous cursor proves, got {proved:?}"
    );
}

#[test]
fn a_stopped_record_with_a_valid_finalized_cursor_proves_finalized() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    for lifecycle in [Lifecycle::Stopping, Lifecycle::Stopped] {
        writer.record(
            StatusUpdate {
                lifecycle: Some(lifecycle),
                ..StatusUpdate::default()
            },
            NOW_MS,
        );
    }
    writer.release_fence();

    let proved = db_handle.require_finalized_at(
        &scope(&db),
        finalized_evidence(peek_of(&db_handle, &db)),
        NOW_MS,
        |session| {
            assert_eq!(
                session.finalized_status().lifecycle(),
                Some(Lifecycle::Stopped)
            );
            assert_eq!(
                session.finalized_status().health(),
                Health::NotApplicable,
                "a terminal record has no health and needs none"
            );
            Ok(())
        },
    );
    assert!(
        proved.is_ok(),
        "a stopped record with a finalized cursor proves, got {proved:?}"
    );
}

#[test]
fn a_cursor_advanced_between_the_peek_and_the_proof_refuses() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.advance(HEIGHT + 1);

    let (refusal, status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        refusal,
        Refusal::CursorAdvanced {
            peeked: HEIGHT,
            stored: HEIGHT + 1,
        }
    );
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
}

#[test]
fn a_same_height_noncanonical_cursor_hash_refuses() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let peek = peek_of(&db_handle, &db);
    let provider = FakeProvider::new(peek, other_hash());
    let evidence = block_on(FinalityEvidence::acquire(&provider, peek)).unwrap();

    let (refusal, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        refusal,
        Refusal::NoncanonicalCursor {
            conflict: Box::new(CursorHashConflict {
                stored: stored_hash(HEIGHT),
                canonical: other_hash(),
            }),
        }
    );
}

#[test]
fn a_cursor_above_the_finalized_watermark_refuses() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let peek = peek_of(&db_handle, &db);
    let mut provider = FakeProvider::new(peek, stored_hash(HEIGHT));
    provider.finality.observation.finalized = Some(HEIGHT - 1);
    let evidence = block_on(FinalityEvidence::acquire(&provider, peek)).unwrap();

    let (refusal, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        refusal,
        Refusal::AboveFinalized {
            cursor_height: HEIGHT,
            watermark: HEIGHT - 1,
        }
    );
}

#[test]
fn a_cold_boot_or_unknown_origin_refuses() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::ColdBoot));

    let (cold_boot, status) = refusal_of(prove(
        &db_handle,
        &scope(&db),
        finalized_evidence(peek_of(&db_handle, &db)),
    ));
    assert_eq!(cold_boot, Refusal::ColdBoot);
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));

    writer.record(
        StatusUpdate {
            cursor_origin: Some(CursorOrigin::Unknown),
            ..StatusUpdate::default()
        },
        NOW_MS,
    );
    let (unknown, _status) = refusal_of(prove(
        &db_handle,
        &scope(&db),
        finalized_evidence(peek_of(&db_handle, &db)),
    ));
    assert_eq!(unknown, Refusal::Unknown);
}

#[test]
fn a_scope_without_a_status_or_an_exact_cursor_refuses() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);

    let peeked = db_handle.observe_at(&scope(&db), Observation::at(NOW_MS, HEAD), NOW_MS, peek_in);
    match peeked {
        Err(ReadError::Refused {
            refusal: Refusal::NoStatus,
            status,
            ..
        }) => assert!(status.record().is_none()),
        other => panic!("the public peek must refuse NoStatus, not ColdBoot, got {other:?}"),
    }

    let unpeeked = CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward));
    let (missing_status, status) =
        refusal_of(prove(&db_handle, &scope(&db), finalized_evidence(unpeeked)));
    assert_eq!(missing_status, Refusal::NoStatus);
    assert!(status.record().is_none());

    let writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let evidence = finalized_evidence(peek_of(&db_handle, &db));
    writer
        .conn
        .execute("DELETE FROM aave_v3_projection_cursors", [])
        .unwrap();
    let (missing_cursor, status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(missing_cursor, Refusal::MissingCursor);
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
}

#[test]
fn a_pool_scope_mints_no_finalized_witness() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let pool = ProjectionId::pool_exchange(&db, 1, 1).unwrap();

    let peeked = db_handle.observe_at(&pool, Observation::at(NOW_MS, HEAD), NOW_MS, |session| {
        session.cursor_peek()
    });
    match peeked {
        Err(ReadError::Refused {
            refusal: Refusal::UnsupportedFamily { family },
            ..
        }) => assert_eq!(
            family,
            ProjectionFamily::PoolExchange {
                chain_id: 1,
                exchange_id: 1,
            }
        ),
        other => panic!("a pool scope has no Aave cursor peek, got {other:?}"),
    }

    let peek = CursorPeek::new(HEIGHT, Some(CursorOrigin::Forward));
    let (unsupported, _status) = refusal_of(prove(&db_handle, &pool, finalized_evidence(peek)));
    assert_eq!(
        unsupported,
        Refusal::UnsupportedFamily {
            family: ProjectionFamily::PoolExchange {
                chain_id: 1,
                exchange_id: 1,
            },
        }
    );
}

#[test]
fn evidence_older_than_the_thirty_second_bound_refuses_with_the_observed_status() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let peek = peek_of(&db_handle, &db);
    let mut provider = FakeProvider::new(peek, stored_hash(HEIGHT));
    provider.finality.observation.observed_at_ms = NOW_MS - OBSERVATION_MAX_AGE_MS - 1;
    let evidence = block_on(FinalityEvidence::acquire(&provider, peek)).unwrap();

    let mut ran = false;
    let refused = db_handle.require_finalized_at(&scope(&db), evidence, NOW_MS, |_session| {
        ran = true;
        Ok(())
    });
    match &refused {
        Err(ReadError::ObservationStale {
            age_ms,
            bound_ms,
            status,
            ..
        }) => {
            assert_eq!(*age_ms, OBSERVATION_MAX_AGE_MS + 1);
            assert_eq!(*bound_ms, OBSERVATION_MAX_AGE_MS);
            assert_eq!(
                status.lifecycle(),
                Some(Lifecycle::Following),
                "the stale refusal carries the status this transaction read"
            );
        }
        other => panic!("stale evidence must refuse before the closure, got {other:?}"),
    }
    assert!(!ran);
}

#[test]
fn the_proof_transaction_is_coherent_under_a_concurrent_writer() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let projection = scope(&db);
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    let (first, second) = db_handle
        .require_finalized_at(&projection, evidence, NOW_MS, |session| {
            let first = session.proof().clone();
            writer.record(
                StatusUpdate {
                    lifecycle: Some(Lifecycle::CatchingUp),
                    ..StatusUpdate::default()
                },
                NOW_MS,
            );
            writer.advance(HEIGHT + 1);
            assert_eq!(
                session.proof(),
                &first,
                "the proof transaction's rows are one snapshot"
            );
            Ok((first, session.finalized_status().clone()))
        })
        .unwrap();
    assert_eq!(first.height(), HEIGHT);
    assert_eq!(second.lifecycle(), Some(Lifecycle::Following));

    let after = db_handle
        .observe_at(&projection, Observation::at(NOW_MS, HEAD), NOW_MS, sync_in)
        .unwrap();
    assert_eq!(
        after.lifecycle(),
        Some(Lifecycle::CatchingUp),
        "a new session sees the writer's commit"
    );
    let (advanced, _status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(
        advanced,
        Refusal::CursorAdvanced {
            peeked: HEIGHT,
            stored: HEIGHT + 1,
        },
        "the evidence is tied to the peeked height"
    );
}

#[test]
fn no_provider_call_runs_inside_a_read_transaction() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let peek = peek_of(&db_handle, &db);
    let provider = FakeProvider::probing(peek, stored_hash(HEIGHT), &db_handle);

    let observation = block_on(Observation::acquire(&provider)).unwrap();
    let peeked = db_handle
        .observe_at(&scope(&db), observation, NOW_MS, |session| {
            session.cursor_peek()
        })
        .unwrap();
    let evidence = block_on(FinalityEvidence::acquire(&provider, peeked)).unwrap();
    let proved = db_handle.require_finalized_at(&scope(&db), evidence, NOW_MS, |_session| Ok(()));

    assert!(proved.is_ok(), "the two-phase flow proves, got {proved:?}");
    assert_eq!(provider.calls.borrow().as_slice(), ["observe", "finalize"]);
}

#[test]
fn a_trailing_empty_range_certifies_the_range_end_not_the_last_event() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer =
        AaveWriter::range_ended(&db, HEIGHT, TRAIL_RANGE_END, Some(CursorOrigin::Forward));

    let peek = peek_of(&db_handle, &db);
    assert_eq!(
        peek.height(),
        TRAIL_RANGE_END,
        "the peek names the committed range end, not the last event"
    );

    let mut inside = FakeProvider::new(peek, stored_hash(TRAIL_RANGE_END));
    inside.finality.observation.finalized = Some(HEIGHT + 1);
    let evidence = block_on(FinalityEvidence::acquire(&inside, peek)).unwrap();
    let (above, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        above,
        Refusal::AboveFinalized {
            cursor_height: TRAIL_RANGE_END,
            watermark: HEIGHT + 1,
        },
        "a watermark inside the empty tail does not finalize the range end"
    );

    let mut at_end = FakeProvider::new(peek, stored_hash(TRAIL_RANGE_END));
    at_end.finality.observation.finalized = Some(TRAIL_RANGE_END);
    let evidence = block_on(FinalityEvidence::acquire(&at_end, peek)).unwrap();
    let proved = db_handle.require_finalized_at(&scope(&db), evidence, NOW_MS, |session| {
        assert_eq!(session.proof().height(), TRAIL_RANGE_END);
        assert_eq!(session.proof().hash(), stored_hash(TRAIL_RANGE_END));
        Ok(())
    });
    assert!(
        proved.is_ok(),
        "a watermark at the range end proves, got {proved:?}"
    );

    let mut last_event = FakeProvider::new(peek, stored_hash(HEIGHT));
    last_event.finality.observation.finalized = Some(TRAIL_RANGE_END);
    let evidence = block_on(FinalityEvidence::acquire(&last_event, peek)).unwrap();
    let (noncanonical, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        noncanonical,
        Refusal::NoncanonicalCursor {
            conflict: Box::new(CursorHashConflict {
                stored: stored_hash(TRAIL_RANGE_END),
                canonical: stored_hash(HEIGHT),
            }),
        },
        "the last event's hash never certifies a later range end"
    );
}

#[test]
fn a_disagreeing_mirror_or_malformed_cursor_data_fails_closed() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer =
        AaveWriter::range_ended(&db, HEIGHT, TRAIL_RANGE_END, Some(CursorOrigin::Forward));
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.record(
        StatusUpdate {
            cursor: Some(i64::try_from(HEIGHT).unwrap()),
            ..StatusUpdate::default()
        },
        NOW_MS,
    );
    let disagreed =
        db_handle.observe_at(&scope(&db), Observation::at(NOW_MS, HEAD), NOW_MS, peek_in);
    assert!(
        matches!(
            disagreed,
            Err(ReadError::Projection(ProjectionError::Decode(_)))
        ),
        "a mirror that disagrees with the legacy range end fails closed, got {disagreed:?}"
    );
    let refused = prove(&db_handle, &scope(&db), evidence);
    assert!(
        matches!(
            refused,
            Err(ReadError::Projection(ProjectionError::Decode(_)))
        ),
        "the proof fails closed too, got {refused:?}"
    );

    writer.record_terminal(TRAIL_RANGE_END);
    writer.record(
        StatusUpdate {
            cursor_hash: Some("0xsorry, not a hash".to_string()),
            ..StatusUpdate::default()
        },
        NOW_MS,
    );
    let malformed =
        db_handle.observe_at(&scope(&db), Observation::at(NOW_MS, HEAD), NOW_MS, peek_in);
    assert!(
        matches!(
            malformed,
            Err(ReadError::Projection(ProjectionError::Decode(_)))
        ),
        "a hash that is not 32 bytes of hex fails closed, got {malformed:?}"
    );

    writer.record_terminal(TRAIL_RANGE_END);
    writer.record(
        StatusUpdate {
            cursor: Some(-1),
            ..StatusUpdate::default()
        },
        NOW_MS,
    );
    let negative = prove(&db_handle, &scope(&db), evidence);
    assert!(
        matches!(
            negative,
            Err(ReadError::Projection(ProjectionError::Decode(_)))
        ),
        "a negative registry cursor fails closed, got {negative:?}"
    );

    writer
        .conn
        .execute(
            "UPDATE updater_run_registry SET cursor = NULL, cursor_hash = NULL",
            [],
        )
        .unwrap();
    let (missing, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        missing,
        Refusal::MissingCursor,
        "a record with no mirrored cursor stores no terminal position"
    );
}

#[test]
fn the_stored_origin_refusal_wins_over_missing_or_malformed_terminal_evidence() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, Some(CursorOrigin::Forward));
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.record(
        StatusUpdate {
            cursor_origin: Some(CursorOrigin::Unknown),
            ..StatusUpdate::default()
        },
        NOW_MS,
    );
    writer
        .conn
        .execute(
            "UPDATE updater_run_registry SET cursor = NULL, cursor_hash = NULL",
            [],
        )
        .unwrap();
    let (unknown, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        unknown,
        Refusal::Unknown,
        "the stored origin is judged before any terminal cursor is read"
    );

    writer.record_terminal(HEIGHT);
    writer.record(
        StatusUpdate {
            cursor_origin: Some(CursorOrigin::ColdBoot),
            cursor_hash: Some("0xsorry, not a hash".to_string()),
            ..StatusUpdate::default()
        },
        NOW_MS,
    );
    let (cold_boot, _status) = refusal_of(prove(&db_handle, &scope(&db), evidence));
    assert_eq!(
        cold_boot,
        Refusal::ColdBoot,
        "a malformed hash never masks the stored origin"
    );
}
