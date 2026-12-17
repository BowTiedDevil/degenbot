//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "builder_relay.rs"]
pub mod builder_relay;

#[path = "bundle_wire.rs"]
pub mod bundle_wire;

#[path = "hosted_driver_ambient_runtime.rs"]
pub mod hosted_driver_ambient_runtime;

#[path = "mock_third_family.rs"]
pub mod mock_third_family;

#[path = "settlement_lane_namespace.rs"]
pub mod settlement_lane_namespace;

#[path = "sim_pipeline_lifecycle.rs"]
pub mod sim_pipeline_lifecycle;
