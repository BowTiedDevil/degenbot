//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "admitted_candidates.rs"]
pub mod admitted_candidates;

#[cfg(feature = "probe-support")]
#[path = "bal_dispatch_scaling.rs"]
pub mod bal_dispatch_scaling;

#[path = "candidate_identity.rs"]
pub mod candidate_identity;

#[path = "captured_swap_mirror_parity.rs"]
pub mod captured_swap_mirror_parity;

#[path = "early_projection.rs"]
pub mod early_projection;

#[path = "execution_receipt_parity.rs"]
pub mod execution_receipt_parity;
