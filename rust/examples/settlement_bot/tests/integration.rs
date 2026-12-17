//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "operator_file_resolution.rs"]
pub mod operator_file_resolution;

#[path = "sim_pipeline_reach.rs"]
pub mod sim_pipeline_reach;

#[path = "telemetry_boot.rs"]
pub mod telemetry_boot;
