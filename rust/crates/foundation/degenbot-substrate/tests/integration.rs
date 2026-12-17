//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "central_matcher_census.rs"]
pub mod central_matcher_census;

#[path = "nonce_occupancy.rs"]
pub mod nonce_occupancy;

#[path = "nonce_occupancy_matrix.rs"]
pub mod nonce_occupancy_matrix;
