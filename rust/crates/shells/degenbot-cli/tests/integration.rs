//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "argv.rs"]
pub mod argv;

#[path = "sigint_escalation.rs"]
pub mod sigint_escalation;

#[path = "sigint_runtime_isolation.rs"]
pub mod sigint_runtime_isolation;
