//! The pool family's per-subject state encoding and the v14 schema step that
//! gives the historical evidence relations their shape.
//!
//! The exchange-marker evidence write/recovery/prune surface is retired with the
//! forward chunk engine; liquidity progress lives in the coordinator's per-pool
//! `pool_sync_cursors` rows. The pure state encoding and `PoolSubject` identity
//! remain for the coordinator and family adapters.

mod evidence;
mod migration;

pub use evidence::{
    decode_checkpoint, decode_snapshot, encode_checkpoint, encode_snapshot, PoolCheckpointEncoding,
    PoolDeltaEncoding, PoolEvidenceError, PoolStamp, PoolStateSet, PoolStateSnapshot, PoolSubject,
    PoolTickRow, TouchedPool, POOL_CHECKPOINT_ENCODING_VERSION, POOL_DELTA_ENCODING_VERSION,
};
pub(crate) use migration::apply_pool_continuous_step;
