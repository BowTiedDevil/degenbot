//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[cfg(feature = "probe-support")]
#[path = "bal_head_lifecycle.rs"]
pub mod bal_head_lifecycle;

#[cfg(feature = "probe-support")]
#[path = "bal_head_lifecycle_probe.rs"]
pub mod bal_head_lifecycle_probe;

#[path = "bal_head_lifecycle_public_paths.rs"]
pub mod bal_head_lifecycle_public_paths;

#[cfg(feature = "probe-support")]
#[path = "bal_head_pipeline.rs"]
pub mod bal_head_pipeline;

#[cfg(feature = "probe-support")]
#[path = "bal_production_relevance.rs"]
pub mod bal_production_relevance;

#[cfg(feature = "probe-support")]
#[path = "bal_real_read_oracle.rs"]
pub mod bal_real_read_oracle;

#[cfg(feature = "probe-support")]
#[path = "bal_retention.rs"]
pub mod bal_retention;

#[cfg(feature = "probe-support")]
#[path = "bal_session_relevance.rs"]
pub mod bal_session_relevance;
