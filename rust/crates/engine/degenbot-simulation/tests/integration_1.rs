//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "async_fanout.rs"]
pub mod async_fanout;

#[cfg(feature = "probe-support")]
#[path = "bal_candidate_scaling.rs"]
pub mod bal_candidate_scaling;

#[cfg(feature = "probe-support")]
#[path = "bal_capability.rs"]
pub mod bal_capability;

#[path = "bal_carry_policy_parity.rs"]
pub mod bal_carry_policy_parity;

#[path = "bal_codec_parity.rs"]
pub mod bal_codec_parity;

#[cfg(feature = "probe-support")]
#[path = "bal_corpus_segments.rs"]
pub mod bal_corpus_segments;

#[cfg(feature = "probe-support")]
#[path = "bal_delta_rounds.rs"]
pub mod bal_delta_rounds;

#[cfg(feature = "probe-support")]
#[path = "bal_delta_snapshot.rs"]
pub mod bal_delta_snapshot;
