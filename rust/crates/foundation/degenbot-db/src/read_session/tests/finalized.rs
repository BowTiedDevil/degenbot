//! The typed finalized proof against real temporary `SQLite` and local
//! immediate-future providers: two-phase acquisition, the proof transaction's
//! checks against the authoritative market cursor, and its coherence under a
//! writer that commits beside it.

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
use crate::read_session::{
    CursorError, CursorHashConflict, CursorPeek, CursorSource, FinalityEvidence, FinalityFacts,
    Observation, ObservationError, ObservationFacts, ObservationProvider, Observe, ReadError,
    ReadSession, Refusal, ScopeStatus, OBSERVATION_MAX_AGE_MS,
};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{
    CursorOrigin, Health, Lifecycle, Mode, StopReason, TerminalDisposition,
};
use crate::sync::registry::{RunRegistry, RunStart, StartedRun, StatusUpdate};

use super::{database, reader, scope, MARKET, NOW_MS};

/// The cursor the writer commits sits well inside the finalized window, so a
/// valid proof never depends on the head the provider happened to see.
const HEIGHT: u64 = 100;
const WATERMARK: u64 = HEIGHT + 20;
const HEAD: i64 = 200;
/// A height the market commits after the mirror's last write: the mirror has to
/// catch up before that position can be certified.
const AHEAD_OF_MIRROR: u64 = HEIGHT + 15;

/// The block hash the market stores at `height`.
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

/// The stored form of a cursor height, for the columns a test writes directly.
fn block(height: u64) -> i64 {
    i64::try_from(height).unwrap()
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
/// commits authoritative market cursors that the registry mirrors.
struct AaveWriter {
    fence: Option<ProjectionWriterGuard>,
    conn: Connection,
    registry: RunRegistry,
    run: StartedRun,
    origin: CursorOrigin,
}

impl AaveWriter {
    fn following(db: &Path, height: u64, origin: CursorOrigin) -> Self {
        let scope = scope(db);
        let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&scope)).unwrap();
        let mut conn = Connection::open(db).unwrap();
        seed_market(&conn);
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
            origin,
        };
        writer.commit(height, origin);
        writer.record(
            StatusUpdate {
                lifecycle: Some(Lifecycle::Following),
                observed_head: Some(HEAD),
                ..StatusUpdate::default()
            },
            NOW_MS,
        );
        writer
    }

    /// Commit one terminal cursor the way a chunk does: the market row is the
    /// authority and the registry mirror restates it.
    fn commit(&mut self, height: u64, origin: CursorOrigin) {
        self.origin = origin;
        self.store_market(Some(block(height)), Some(stored_hash(height)), origin);
        self.store_mirror(
            Some(block(height)),
            Some(&hex(stored_hash(height))),
            Some(origin),
        );
    }

    /// Advance the terminal cursor on both sides together.
    fn advance(&mut self, height: u64) {
        self.commit(height, self.origin);
    }

    /// Replace the authoritative `aave_v3_markets` triple outright, for a writer
    /// that has not mirrored it, or does not agree with it.
    fn store_market(&mut self, height: Option<i64>, hash: Option<B256>, origin: CursorOrigin) {
        self.conn
            .execute(
                "UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3, \
                 cursor_origin = ?4 WHERE id = ?1",
                rusqlite::params![MARKET, height, hash.map(hex), origin.as_str()],
            )
            .unwrap();
    }

    /// Replace the registry's mirror with whatever the record should store,
    /// including the nulls a record with no exact cursor carries.
    fn store_mirror(
        &mut self,
        height: Option<i64>,
        hash: Option<&str>,
        origin: Option<CursorOrigin>,
    ) {
        self.conn
            .execute(
                "UPDATE updater_run_registry SET cursor = ?1, cursor_hash = ?2, cursor_origin = ?3",
                rusqlite::params![height, hash, origin.map(CursorOrigin::as_str)],
            )
            .unwrap();
    }

    fn record(&mut self, update: StatusUpdate, now_ms: i64) {
        self.registry
            .record_status(&mut self.conn, &self.run, update, now_ms)
            .unwrap();
    }

    fn release_fence(&mut self) {
        self.fence = None;
    }
}

fn seed_market(conn: &Connection) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, 1, 'market', 1)",
        rusqlite::params![MARKET],
    )
    .unwrap();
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

fn peek_with(db_handle: &DegenbotDb, projection: &ProjectionId) -> Result<CursorPeek, ReadError> {
    db_handle.observe_at(projection, Observation::at(NOW_MS, HEAD), NOW_MS, peek_in)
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

fn refusal_of(outcome: Result<(), ReadError>) -> (Refusal, ScopeStatus) {
    match outcome {
        Err(ReadError::Refused {
            refusal, status, ..
        }) => (refusal, *status),
        other => panic!("expected a typed refusal, got {other:?}"),
    }
}

fn cursor_error_of(outcome: Result<(), ReadError>) -> CursorError {
    match outcome {
        Err(ReadError::Cursor(error)) => error,
        other => panic!("expected a typed cursor error, got {other:?}"),
    }
}

fn peek_error(outcome: Result<CursorPeek, ReadError>) -> CursorError {
    match outcome {
        Err(ReadError::Cursor(error)) => error,
        other => panic!("expected a typed cursor error, got {other:?}"),
    }
}

fn missing_cursor_of(outcome: Result<CursorPeek, ReadError>) {
    match outcome {
        Err(ReadError::Refused {
            refusal: Refusal::MissingCursor,
            ..
        }) => {}
        other => panic!("a scope with no exact cursor refuses MissingCursor, got {other:?}"),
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

/// Every finalize-only refusal is decided before the proof transaction opens:
/// the acquisition refuses with exactly that variant, no second read is issued,
/// and each refusal is structural — a retry asks the endpoint the same question
/// and reads the same answer, so no run may treat it as a retryable round.
#[test]
fn every_finalize_only_refusal_is_structural_and_precedes_the_proof() {
    let peek = CursorPeek::new(HEIGHT, Some(CursorOrigin::Continuous));

    let mut advanced = FakeProvider::new(peek, other_hash());
    advanced.finality.cursor_height = HEIGHT + 1;
    let mut unfinalized = FakeProvider::new(peek, other_hash());
    unfinalized.finality.observation.finalized = None;
    let mut unhashed = FakeProvider::new(peek, other_hash());
    unhashed.finality.canonical_cursor_hash = None;

    let cases = [
        (
            advanced,
            ObservationError::CursorHeightMismatch {
                peeked: HEIGHT,
                reported: HEIGHT + 1,
            },
        ),
        (unfinalized, ObservationError::MissingFinalized),
        (unhashed, ObservationError::MissingCanonicalHash),
    ];
    for (provider, expected) in cases {
        let refused = block_on(FinalityEvidence::acquire(&provider, peek)).unwrap_err();
        assert_eq!(refused, expected);
        assert_eq!(
            refused.stop_reason(),
            StopReason::InternalFailure,
            "a finalize-only refusal is structural: {refused}"
        );
        assert_eq!(
            refused.stop_reason().disposition(),
            TerminalDisposition::InterventionRequired
        );
        assert_eq!(
            provider.calls.borrow().as_slice(),
            ["finalize"],
            "acquisition refuses at the first unusable fact instead of re-reading"
        );
    }
}
#[test]
fn a_forward_cursor_at_or_below_the_watermark_proves_finalized() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);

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
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Continuous);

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
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::ColdBoot);

    let (cold_boot, status) = refusal_of(prove(
        &db_handle,
        &scope(&db),
        finalized_evidence(peek_of(&db_handle, &db)),
    ));
    assert_eq!(cold_boot, Refusal::ColdBoot);
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));

    writer.commit(HEIGHT, CursorOrigin::Unknown);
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

    let peeked = peek_with(&db_handle, &scope(&db));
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

    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let projection = scope(&db);
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.store_market(None, None, CursorOrigin::Forward);
    writer.store_mirror(None, None, Some(CursorOrigin::Forward));
    missing_cursor_of(peek_with(&db_handle, &projection));
    let (missing_cursor, status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(missing_cursor, Refusal::MissingCursor);
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));

    writer
        .conn
        .execute(
            "DELETE FROM aave_v3_markets WHERE id = ?1",
            rusqlite::params![MARKET],
        )
        .unwrap();
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        CursorError::MissingMarket { market_id: MARKET }
    );
    assert_eq!(
        cursor_error_of(prove(&db_handle, &projection, evidence)),
        CursorError::MissingMarket { market_id: MARKET }
    );
}

#[test]
fn a_pool_scope_mints_no_finalized_witness() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let pool = ProjectionId::pool_exchange(&db, 1, 1).unwrap();

    let peeked = peek_with(&db_handle, &pool);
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
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
    let _writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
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
fn the_market_cursor_is_the_certified_height_and_a_lagging_mirror_refuses() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let projection = scope(&db);

    writer.store_market(
        Some(block(AHEAD_OF_MIRROR)),
        Some(stored_hash(AHEAD_OF_MIRROR)),
        CursorOrigin::Forward,
    );
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        CursorError::HeightDisagreement {
            registry: HEIGHT,
            market: AHEAD_OF_MIRROR,
        },
        "a mirror that trails the market certifies nothing"
    );

    writer.store_mirror(
        Some(block(AHEAD_OF_MIRROR)),
        Some(&hex(stored_hash(AHEAD_OF_MIRROR))),
        Some(CursorOrigin::Forward),
    );
    let peek = peek_of(&db_handle, &db);
    assert_eq!(
        peek.height(),
        AHEAD_OF_MIRROR,
        "the peek names the market's committed height"
    );
    assert_eq!(peek.origin(), Some(CursorOrigin::Forward));

    let mut inside = FakeProvider::new(peek, stored_hash(AHEAD_OF_MIRROR));
    inside.finality.observation.finalized = Some(HEIGHT + 1);
    let evidence = block_on(FinalityEvidence::acquire(&inside, peek)).unwrap();
    let (above, _status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(
        above,
        Refusal::AboveFinalized {
            cursor_height: AHEAD_OF_MIRROR,
            watermark: HEIGHT + 1,
        },
        "a watermark below the committed height does not finalize it"
    );

    let mut at_end = FakeProvider::new(peek, stored_hash(AHEAD_OF_MIRROR));
    at_end.finality.observation.finalized = Some(AHEAD_OF_MIRROR);
    let evidence = block_on(FinalityEvidence::acquire(&at_end, peek)).unwrap();
    let proved = db_handle.require_finalized_at(&projection, evidence, NOW_MS, |session| {
        assert_eq!(session.proof().height(), AHEAD_OF_MIRROR);
        assert_eq!(session.proof().hash(), stored_hash(AHEAD_OF_MIRROR));
        Ok(())
    });
    assert!(
        proved.is_ok(),
        "a watermark at the committed height proves, got {proved:?}"
    );

    let mut other_block = FakeProvider::new(peek, stored_hash(HEIGHT));
    other_block.finality.observation.finalized = Some(AHEAD_OF_MIRROR);
    let evidence = block_on(FinalityEvidence::acquire(&other_block, peek)).unwrap();
    let (noncanonical, _status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(
        noncanonical,
        Refusal::NoncanonicalCursor {
            conflict: Box::new(CursorHashConflict {
                stored: stored_hash(AHEAD_OF_MIRROR),
                canonical: stored_hash(HEIGHT),
            }),
        },
        "a canonical hash naming another block at that height certifies nothing"
    );
}

#[test]
fn a_registry_hash_or_origin_disagreeing_with_the_market_fails_closed() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let projection = scope(&db);
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.store_mirror(
        Some(block(HEIGHT)),
        Some(&hex(other_hash())),
        Some(CursorOrigin::Forward),
    );
    let hash_disagreement = CursorError::HashDisagreement {
        registry: other_hash(),
        market: stored_hash(HEIGHT),
    };
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        hash_disagreement
    );
    assert_eq!(
        cursor_error_of(prove(&db_handle, &projection, evidence)),
        hash_disagreement
    );

    writer.commit(HEIGHT, CursorOrigin::Forward);
    writer.store_market(
        Some(block(HEIGHT)),
        Some(stored_hash(HEIGHT)),
        CursorOrigin::Continuous,
    );
    let origin_disagreement = CursorError::OriginDisagreement {
        registry: Some(CursorOrigin::Forward),
        market: CursorOrigin::Continuous,
    };
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        origin_disagreement
    );
    assert_eq!(
        cursor_error_of(prove(&db_handle, &projection, evidence)),
        origin_disagreement
    );

    writer.store_market(
        Some(block(HEIGHT)),
        Some(stored_hash(HEIGHT)),
        CursorOrigin::Forward,
    );
    writer.store_mirror(Some(block(HEIGHT)), Some(&hex(stored_hash(HEIGHT))), None);
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        CursorError::OriginDisagreement {
            registry: None,
            market: CursorOrigin::Forward,
        },
        "a record that mirrors no origin claim cannot certify one"
    );
}

#[test]
fn a_malformed_or_missing_mirror_cursor_fails_closed() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let projection = scope(&db);
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.store_mirror(
        Some(-1),
        Some(&hex(stored_hash(HEIGHT))),
        Some(CursorOrigin::Forward),
    );
    let negative = CursorError::Height {
        side: CursorSource::Registry,
        value: -1,
    };
    assert_eq!(peek_error(peek_with(&db_handle, &projection)), negative);
    assert_eq!(
        cursor_error_of(prove(&db_handle, &projection, evidence)),
        negative
    );

    writer.store_mirror(
        Some(block(HEIGHT)),
        Some("0xsorry, not a hash"),
        Some(CursorOrigin::Forward),
    );
    let malformed = CursorError::Hash {
        side: CursorSource::Registry,
        value: "0xsorry, not a hash".to_string(),
    };
    assert_eq!(peek_error(peek_with(&db_handle, &projection)), malformed);
    assert_eq!(
        cursor_error_of(prove(&db_handle, &projection, evidence)),
        malformed
    );

    writer.store_mirror(
        Some(block(HEIGHT)),
        Some(&hex(B256::ZERO)),
        Some(CursorOrigin::Forward),
    );
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        CursorError::ZeroHash {
            side: CursorSource::Registry,
        }
    );

    writer.store_mirror(None, None, Some(CursorOrigin::Forward));
    missing_cursor_of(peek_with(&db_handle, &projection));
    let (missing, status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(
        missing,
        Refusal::MissingCursor,
        "a record with no mirrored cursor stores no terminal position"
    );
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
}

#[test]
fn a_malformed_market_cursor_fails_closed() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let projection = scope(&db);

    writer.store_market(Some(-1), Some(stored_hash(HEIGHT)), CursorOrigin::Forward);
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        CursorError::Height {
            side: CursorSource::Market,
            value: -1,
        }
    );

    writer.store_market(Some(block(HEIGHT)), Some(B256::ZERO), CursorOrigin::Forward);
    assert_eq!(
        peek_error(peek_with(&db_handle, &projection)),
        CursorError::ZeroHash {
            side: CursorSource::Market,
        }
    );
}

#[test]
fn the_stored_origin_refusal_wins_over_missing_or_malformed_terminal_evidence() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let db_handle = reader(&db);
    let mut writer = AaveWriter::following(&db, HEIGHT, CursorOrigin::Forward);
    let projection = scope(&db);
    let evidence = finalized_evidence(peek_of(&db_handle, &db));

    writer.commit(HEIGHT, CursorOrigin::Unknown);
    writer.store_mirror(None, None, Some(CursorOrigin::Unknown));
    let (unknown, _status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(
        unknown,
        Refusal::Unknown,
        "the stored origin is judged before any terminal cursor is read"
    );

    writer.commit(HEIGHT, CursorOrigin::ColdBoot);
    writer.store_mirror(
        Some(block(HEIGHT)),
        Some("0xsorry, not a hash"),
        Some(CursorOrigin::ColdBoot),
    );
    let (cold_boot, _status) = refusal_of(prove(&db_handle, &projection, evidence));
    assert_eq!(
        cold_boot,
        Refusal::ColdBoot,
        "a malformed hash never masks the stored origin"
    );
}
