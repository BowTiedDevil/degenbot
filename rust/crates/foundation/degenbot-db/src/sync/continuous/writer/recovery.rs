//! The fenced continuous-recovery writer (ADR-111 D5/D6, plan section 9.3).
//!
//! [`ContinuousWriter::recover`] is the run's one recovery transaction. The
//! caller acquires the canonical replacement segment and the validated
//! observation outside every transaction; this module plans the read-only
//! evidence, opens ONE fenced transaction, re-proves the run, the branch, and
//! every plan row, restores the recovery base through
//! [`MarketCheckpointSnapshot::restore_on`], replays the span through the
//! protocol's existing apply, deletes the abandoned evidence, installs the
//! recovered branch cursor and numeric mirror, bounds the evidence by the
//! observed watermark, and records `CatchingUp` with the observation, evidence
//! usage, and heartbeat.
//!
//! The protocol owns decode and apply: the closure receives a
//! [`ContinuousRecoveryApply`], which is the chunk's typed relational surface
//! plus the plan's raw retained deltas and the restore door. The closure decodes
//! every retained delta before it restores anything, so a malformed encoding
//! refuses before the first relational write. The writer proves the closure
//! restored the base, so a recovery that skipped it cannot commit.
//!
//! Every refusal rolls the whole transaction back: relational rows, abandoned
//! evidence, both cursors, and the run record stay exactly as they were, and the
//! in-memory writer keeps its old branch and lifecycle for a corrected retry or
//! an explicit stop.

use std::cell::Cell;

use rusqlite::Transaction;

use super::chunk::install_recovered_branch;
use super::ContinuousWriter;
use crate::sync::backfill::{read_market_cursor, write_market_claim, MarketCursor};
use crate::sync::continuous::checkpoint::MarketCheckpointSnapshot;
use crate::sync::continuous::prune::prune_recovery_evidence;
use crate::sync::continuous::recovery::{
    confirm_plan, delete_abandoned, plan_recovery, AbandonedError, AbandonedReport, PlanFailure,
    RecoveryInput, RecoveryPlan, RecoveryPlanError, ResetRequired, RetainedFrame,
};
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::writer::read_branch_cursor;
use crate::sync::continuous::{BranchCursor, CheckpointError, CheckpointRecord, RetainedEvidence};
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, Lifecycle, StopReason};
use crate::sync::registry::{ContinuousObservation, RunRecord, RunRegistry, StatusUpdate};
use crate::sync::AaveChunkApply;

/// Why a recovery could not commit.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryError<E> {
    /// Recovery is not available for this branch; the caller records
    /// `ResetRequired` and stops the run. Nothing was written.
    #[error(transparent)]
    ResetRequired(#[from] ResetRequired),
    /// The retained evidence does not form a recoverable plan. Nothing was
    /// written.
    #[error(transparent)]
    Plan(#[from] RecoveryPlanError),
    /// The run is not recovering, so it takes no recovery.
    #[error("the run is {lifecycle} and admits no recovery")]
    NotRecovering {
        /// The lifecycle that refused the recovery.
        lifecycle: Lifecycle,
    },
    /// The fence, the cursors, the registry, or a database write refused.
    #[error(transparent)]
    Sync(#[from] SyncError),
    /// The evidence reaper refused the recovered branch.
    #[error(transparent)]
    Prune(#[from] crate::sync::continuous::PruneError),
    /// A database read or write refused.
    #[error(transparent)]
    Db(#[from] crate::error::DbError),
    /// The lifecycle machine refused the recovery completion.
    #[error(transparent)]
    Driver(#[from] super::DriverError),
    /// The closure refused: a decode, restore, or apply fault. The whole
    /// recovery rolled back.
    #[error("the recovery apply refused")]
    Apply(E),
    /// The closure never restored the plan's recovery base, so the replayed
    /// span was not applied over the checkpoint. Nothing was written.
    #[error("the recovery apply never restored its checkpoint")]
    NotRestored,
    /// Abandoned evidence row deletes did not complete. The whole recovery
    /// rolled back.
    #[error(transparent)]
    Abandoned(#[from] AbandonedError),
}

/// The terminal class a recovery closure's own refusal states.
///
/// The recovery transaction owns the fence, the cursors, the evidence, and the
/// recovered branch; the protocol closure owns decode, restore, and the
/// relational apply. Each side classifies what it refuses, so a recovery's
/// recorded stop reason is one type-owned answer instead of a match over both
/// vocabularies in every caller.
pub trait RecoveryRefusal {
    /// The terminal stop reason this apply refusal records.
    fn stop_reason(&self) -> StopReason;
}

impl<E: RecoveryRefusal> RecoveryError<E> {
    /// The terminal stop reason this recovery refusal records (ADR-111 D8).
    ///
    /// The transaction rolled back whole, so the distinction is what the refusal
    /// says about the run's state. A typed reset, a lost fence, and a moved
    /// cursor keep their own classes because no retry repairs them, and a plan,
    /// decode, restore, or lifecycle defect re-reads the same wrong rows on a
    /// retry, so it is a structural `InternalFailure`. Every operational fault —
    /// the connection, the file, a held maintenance fence, the abandoned-row
    /// deletes, a held market or superseded writer — is retryable: the fenced run
    /// kept its old branch, so the supervisor's restart re-plans the same
    /// evidence.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::ResetRequired(_) => StopReason::ResetRequired,
            Self::Sync(error) => error.stop_reason(),
            Self::Prune(error) => error.stop_reason(),
            Self::Db(error) => error.stop_reason(),
            Self::Abandoned(error) => error.stop_reason(),
            Self::Apply(error) => error.stop_reason(),
            Self::Plan(_) | Self::NotRecovering { .. } | Self::NotRestored | Self::Driver(_) => {
                StopReason::InternalFailure
            }
        }
    }
}

impl<E> RecoveryError<E> {
    fn of_plan(failure: PlanFailure) -> Self {
        match failure {
            PlanFailure::ResetRequired(reset) => Self::ResetRequired(reset),
            PlanFailure::Defect(defect) => Self::Plan(defect),
        }
    }
}

/// What one committed recovery installed and replayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOutcome<T> {
    branch: BranchCursor,
    cursor: MarketCursor,
    record: RunRecord,
    replayed_frames: usize,
    replayed_creations: usize,
    replayed_deltas: usize,
    removed: AbandonedReport,
    retained: RetainedEvidence,
    output: T,
}

impl<T> RecoveryOutcome<T> {
    /// The recovered branch cursor.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.branch
    }

    /// The market row's cursor after the commit.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.cursor
    }

    /// The registry record after the commit.
    #[must_use]
    pub const fn record(&self) -> &RunRecord {
        &self.record
    }

    /// The retained frames the plan replayed.
    #[must_use]
    pub const fn replayed_frames(&self) -> usize {
        self.replayed_frames
    }

    /// The identity creations the replay recreated.
    #[must_use]
    pub const fn replayed_creations(&self) -> usize {
        self.replayed_creations
    }

    /// The retained deltas the plan replayed.
    #[must_use]
    pub const fn replayed_deltas(&self) -> usize {
        self.replayed_deltas
    }

    /// The abandoned evidence rows the recovery deleted.
    #[must_use]
    pub const fn removed(&self) -> AbandonedReport {
        self.removed
    }

    /// The recovery evidence the market retains after the recovery.
    #[must_use]
    pub const fn retained(&self) -> RetainedEvidence {
        self.retained
    }

    /// The closure's own value.
    #[must_use]
    pub fn output(self) -> T {
        self.output
    }
}

/// The restore door and the chunk relational surface one recovery transaction
/// mints, together with the plan's raw retained evidence.
///
/// The type is reachable only from [`ContinuousWriter::recover`]'s closure. It
/// derefs to [`AaveChunkApply`], so the protocol's existing apply writes through
/// exactly the surface a block commit does; the extra doors are the retained
/// evidence a recovery reads and the restore only a recovery may perform.
#[derive(Debug)]
pub struct ContinuousRecoveryApply<'tx, 'conn> {
    plan: &'tx RecoveryPlan,
    transaction: &'tx Transaction<'conn>,
    restored: Cell<bool>,
    apply: AaveChunkApply<'tx>,
}

impl<'tx, 'conn> ContinuousRecoveryApply<'tx, 'conn> {
    fn over(plan: &'tx RecoveryPlan, transaction: &'tx Transaction<'conn>) -> Self {
        Self {
            plan,
            transaction,
            restored: Cell::new(false),
            apply: AaveChunkApply::over(transaction),
        }
    }

    /// The market the recovery projects.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.plan.market_id()
    }

    /// The chain the market trades on.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.plan.chain_id()
    }

    /// The observed finalized watermark.
    #[must_use]
    pub const fn finalized(&self) -> u64 {
        self.plan.finalized()
    }

    /// The noncanonical branch the plan recovers from.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.plan.branch()
    }

    /// The recovered branch cursor the commit installs.
    #[must_use]
    pub const fn ancestor(&self) -> BranchCursor {
        self.plan.ancestor()
    }

    /// The recovery base checkpoint the restore rewrites.
    #[must_use]
    pub const fn base(&self) -> &CheckpointRecord {
        self.plan.base()
    }

    /// The retained frames the plan replays, ascending from the base.
    #[must_use]
    pub fn frames(&self) -> &[RetainedFrame] {
        self.plan.frames()
    }

    /// Recreate one identity row the plan's frames created, at its exact id,
    /// before the deltas that name it apply.
    ///
    /// The row is inserted when the replayed state holds none under that id; a
    /// row already present is the same logical identity and is left alone, and
    /// a state that names another identity under the creation's key is the
    /// typed refusal rather than a write of the wrong row.
    ///
    /// # Errors
    ///
    /// [`crate::error::DbError::IdentityAmbiguity`] when the evidence and the
    /// replayed state name two identities, and a `SQLite` refusal otherwise.
    pub fn replay_identity_creation(
        &self,
        creation: &crate::identity::IdentityCreation,
    ) -> Result<crate::identity::CreationReplay, crate::error::DbError> {
        crate::identity::replay_identity_creation_on_conn(self.transaction, creation)
    }

    /// Restore the plan's recovery base into this transaction: decode the
    /// versioned payload, prove it is the plan's market and exact anchor, and
    /// replace that market's relational children with the snapshot's rows.
    ///
    /// # Errors
    ///
    /// [`CheckpointError`] when the payload is not this codec's document, names
    /// another market or anchor, or a delete/insert fails; the caller's
    /// transaction is what rolls the whole recovery back.
    pub fn restore(&self) -> Result<(), CheckpointError> {
        let snapshot = MarketCheckpointSnapshot::decode(self.plan.base().payload())?;
        let metadata = self.plan.base().metadata();
        if snapshot.market_id() != metadata.market_id() {
            return Err(CheckpointError::Anchor {
                detail: format!(
                    "the checkpoint payload names market {}, not the record's {}",
                    snapshot.market_id(),
                    metadata.market_id()
                ),
            });
        }
        if snapshot.anchor_height() != metadata.height()
            || snapshot.anchor_hash() != metadata.hash()
        {
            return Err(CheckpointError::Anchor {
                detail: format!(
                    "the checkpoint payload is anchored at {} {}, not the record's {} {}",
                    snapshot.anchor_height(),
                    alloy::hex::encode_prefixed(snapshot.anchor_hash()),
                    metadata.height(),
                    alloy::hex::encode_prefixed(metadata.hash())
                ),
            });
        }
        snapshot.restore_on(self.transaction)?;
        self.restored.set(true);
        Ok(())
    }

    const fn restored(&self) -> bool {
        self.restored.get()
    }
}

impl<'tx> std::ops::Deref for ContinuousRecoveryApply<'tx, '_> {
    type Target = AaveChunkApply<'tx>;

    fn deref(&self) -> &Self::Target {
        &self.apply
    }
}

impl ContinuousWriter<'_> {
    /// Recover this market's branch in one fenced transaction from the caller's
    /// canonical replacement segment.
    ///
    /// # Errors
    ///
    /// [`RecoveryError::ResetRequired`] for the finalized boundary, a segment
    /// with no canonical retained position, or no recovery base — all write
    /// nothing; [`RecoveryError::Plan`] for malformed retained evidence;
    /// [`RecoveryError::NotRecovering`] for a run that is not `Recovering`;
    /// [`RecoveryError::Sync`] for a fence, cursor, registry, or database
    /// refusal; [`RecoveryError::Apply`] for the closure's decode/restore/apply
    /// fault; [`RecoveryError::NotRestored`] for a closure that never restored
    /// the base; and [`RecoveryError::Abandoned`] for a delete fault. Every
    /// refusal rolls the whole recovery back and leaves the writer at its old
    /// branch and lifecycle.
    pub fn recover<F, T, E>(
        &mut self,
        input: &RecoveryInput,
        apply: F,
        now_ms: i64,
    ) -> Result<RecoveryOutcome<T>, RecoveryError<E>>
    where
        F: FnOnce(&ContinuousRecoveryApply<'_, '_>) -> Result<T, E>,
    {
        let lifecycle = self.driver().lifecycle();
        if lifecycle != Lifecycle::Recovering {
            return Err(RecoveryError::NotRecovering { lifecycle });
        }
        let projection = self.projection().clone();
        let market_id = self.market_id();
        if input.branch() != self.branch {
            return Err(RecoveryError::Sync(SyncError::cursor_moved(
                &projection.key(),
                claim_of(self.branch)?,
                claim_of(input.branch())?,
            )));
        }
        let chain_id = self.cursor().chain_id();
        let plan = {
            let conn = self.inner.holder.db.lock();
            plan_recovery(&conn, market_id, chain_id, input).map_err(RecoveryError::of_plan)?
        };
        let ancestor = plan.ancestor();
        let finalized = column("observed_finalized", input.finalized())?;
        let continuous = ContinuousObservation {
            eligibility: ContinuousEligibility::Eligible,
            observed_finalized: Some(finalized),
            observed_at_ms: Some(input.observation().observed_at_ms()),
        };
        let next_cursor = self.cursor().advanced(
            ancestor.height(),
            ancestor.hash(),
            CursorOrigin::Continuous,
            continuous.clone(),
        );
        let market_claim = self.cursor().claim();
        let mirror = claim_of(plan.branch())?;
        let mut conn = self.inner.holder.db.lock();
        let transaction = conn.transaction().map_err(SyncError::from)?;
        self.inner.holder.guard.reconcile()?;
        prove_recovery(&transaction, self, &plan, &market_claim, &mirror)?;
        confirm_plan(&transaction, &plan).map_err(RecoveryError::Plan)?;
        let capability = ContinuousRecoveryApply::over(&plan, &transaction);
        let output = apply(&capability).map_err(RecoveryError::Apply)?;
        if !capability.restored() {
            return Err(RecoveryError::NotRestored);
        }
        self.inner.holder.guard.reconcile()?;
        let removed = delete_abandoned(&transaction, &plan)?;
        install_recovered_branch(
            &transaction,
            &projection,
            market_id,
            plan.ancestor(),
            plan.branch(),
        )?;
        write_market_claim(
            &transaction,
            &projection,
            market_id,
            &market_claim,
            column("block height", ancestor.height())?,
            ancestor.hash(),
            CursorOrigin::Continuous,
        )?;
        prune_recovery_evidence(&transaction, market_id, input.finalized())?;
        let retained = retained_evidence(&transaction, market_id)?;
        let status = StatusUpdate {
            lifecycle: Some(Lifecycle::CatchingUp),
            cursor: Some(column("block height", ancestor.height())?),
            cursor_hash: Some(alloy::hex::encode_prefixed(ancestor.hash())),
            cursor_origin: Some(CursorOrigin::Continuous),
            observed_head: Some(input.observation().chain_head()),
            observed_finalized: Some(finalized),
            evidence: Some(retained.usage()),
            continuous: Some(continuous),
            ..StatusUpdate::default()
        };
        let records = RunRegistry::status_on(&transaction, self.inner.run(), &status, now_ms)?;
        let record = records.into_iter().next().ok_or(SyncError::NoScopes)?;
        transaction.commit().map_err(SyncError::from)?;
        drop(conn);
        let mut driver = self.driver().clone();
        driver.finish_recovery()?;
        self.inner.driver = driver;
        self.branch = ancestor;
        self.inner.holder.adopt_cursor(next_cursor.clone());
        Ok(RecoveryOutcome {
            branch: ancestor,
            cursor: next_cursor,
            record,
            replayed_frames: plan.frames().len(),
            replayed_creations: plan.creation_count(),
            replayed_deltas: plan.delta_count(),
            removed,
            retained,
            output,
        })
    }
}

/// Prove the run still holds the exact branch and mirror the recovery was
/// planned against.
fn prove_recovery<E>(
    transaction: &rusqlite::Connection,
    writer: &ContinuousWriter<'_>,
    plan: &RecoveryPlan,
    market_claim: &CursorClaim,
    mirror: &CursorClaim,
) -> Result<(), RecoveryError<E>> {
    let projection = writer.projection();
    let market_id = writer.market_id();
    let market = read_market_cursor(transaction, projection, market_id)?;
    if market.origin() != CursorOrigin::Continuous
        || market.height() != Some(plan.branch().height())
        || market.hash() != Some(plan.branch().hash())
    {
        return Err(RecoveryError::Sync(SyncError::cursor_moved(
            &projection.key(),
            market_claim.clone(),
            market.claim(),
        )));
    }
    let branch = read_branch_cursor(transaction, market_id)?.ok_or_else(|| {
        RecoveryError::Sync(SyncError::Refused {
            projection: projection.key(),
            refusal: ChunkRefusal::BranchMissing,
        })
    })?;
    if branch != plan.branch() {
        return Err(RecoveryError::Sync(SyncError::cursor_moved(
            &projection.key(),
            mirror.clone(),
            claim_of(branch)?,
        )));
    }
    RunRegistry::preflight_on(transaction, writer.run(), mirror)?;
    Ok(())
}

fn claim_of(branch: BranchCursor) -> Result<CursorClaim, SyncError> {
    Ok(CursorClaim {
        chain: None,
        height: Some(column("block height", branch.height())?),
        hash: Some(alloy::hex::encode_prefixed(branch.hash())),
        origin: Some(CursorOrigin::Continuous),
    })
}

fn column(field: &'static str, value: u64) -> Result<i64, SyncError> {
    i64::try_from(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}
