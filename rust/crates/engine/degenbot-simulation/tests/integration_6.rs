//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "session_async.rs"]
pub mod session_async;

#[path = "session_reads.rs"]
pub mod session_reads;

#[path = "sim_lab_cold_fetch.rs"]
pub mod sim_lab_cold_fetch;

#[cfg(feature = "test-harness")]
#[path = "spike_derivation.rs"]
pub mod spike_derivation;

#[path = "tier3_executor_artifacts.rs"]
pub mod tier3_executor_artifacts;

#[path = "tier3_executor_deploy.rs"]
pub mod tier3_executor_deploy;

#[path = "tier3_harness_artifacts.rs"]
pub mod tier3_harness_artifacts;

#[path = "tier3_pancake_v2_initcode.rs"]
pub mod tier3_pancake_v2_initcode;
