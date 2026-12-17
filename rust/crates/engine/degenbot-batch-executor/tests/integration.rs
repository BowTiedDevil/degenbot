//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "bal_startup_probe.rs"]
pub mod bal_startup_probe;

#[path = "heterogeneous_fanout.rs"]
pub mod heterogeneous_fanout;

#[path = "probe_executor.rs"]
pub mod probe_executor;

#[path = "session_consumption.rs"]
pub mod session_consumption;
