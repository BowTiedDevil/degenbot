//! The pool family's follow-phase evidence: frames, canonical deltas, checkpoints,
//! the rewind that folds them, and the reaper that bounds them (ADR-111 D2/D5/D6,
//! Q11/Q12).
//!
//! One encoding is both a chunk's delta and a checkpoint's payload: a pool's
//! ABSOLUTE post-state at a block. It is what makes the recovery a fold instead of an
//! inverse: the newest statement of a pool at or below the surviving anchor wins, and
//! a pool no retained statement names was created on the abandoned branch.
//!
//! [`store`] is the row layer, [`recovery`] the rewind, [`prune`] the reaper, and
//! [`migration`] the v14 schema step that gives the family its relations.

mod evidence;
mod migration;
mod prune;
mod recovery;
mod store;

pub use evidence::{
    decode_checkpoint, decode_snapshot, encode_checkpoint, encode_snapshot, PoolCheckpointEncoding,
    PoolDeltaEncoding, PoolEvidenceError, PoolFollowEvidence, PoolStamp, PoolStateSet,
    PoolStateSnapshot, PoolSubject, PoolTickRow, TouchedPool, POOL_CHECKPOINT_ENCODING_VERSION,
    POOL_DELTA_ENCODING_VERSION,
};
pub(crate) use migration::apply_pool_continuous_step;
pub use prune::{reap_pool_evidence, PoolReapReport};
pub use recovery::{
    apply_pool_recovery, plan_pool_recovery, PoolRecoveryPlan, PoolRecoveryRefusal,
    PoolRecoveryReport, SurvivingAnchor,
};
pub(crate) use store::retained as retained_pool_evidence;
pub use store::{record_follow_evidence, write_pool_baseline, write_pool_checkpoint};
