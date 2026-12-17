//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "aerodrome_v2_identity_truth.rs"]
pub mod aerodrome_v2_identity_truth;

#[path = "census_gate.rs"]
pub mod census_gate;

#[path = "metric_cardinality.rs"]
pub mod metric_cardinality;

#[path = "metric_name_parity.rs"]
pub mod metric_name_parity;

#[path = "metrics_lifecycle.rs"]
pub mod metrics_lifecycle;

#[path = "observability_naming.rs"]
pub mod observability_naming;
