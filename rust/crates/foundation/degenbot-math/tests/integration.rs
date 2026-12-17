//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "alloc_tracking.rs"]
pub mod alloc_tracking;

#[path = "camelot_outcome.rs"]
pub mod camelot_outcome;

#[path = "liquidity_map_doors.rs"]
pub mod liquidity_map_doors;

#[path = "oracle_crosscheck_balancer.rs"]
pub mod oracle_crosscheck_balancer;

#[path = "oracle_crosscheck_curve.rs"]
pub mod oracle_crosscheck_curve;

#[path = "oracle_crosscheck_solidly.rs"]
pub mod oracle_crosscheck_solidly;

#[path = "tier3_compute_swap_step_vs_reference_bytecode.rs"]
pub mod tier3_compute_swap_step_vs_reference_bytecode;
