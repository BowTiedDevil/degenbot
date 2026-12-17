//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "envelope_invariant.rs"]
pub mod envelope_invariant;

#[path = "scan_topk_invariant.rs"]
pub mod scan_topk_invariant;
