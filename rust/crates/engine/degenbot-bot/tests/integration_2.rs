//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "otel_env_endpoint.rs"]
pub mod otel_env_endpoint;

#[path = "otel_export_runtime_matrix.rs"]
pub mod otel_export_runtime_matrix;

#[path = "otel_init.rs"]
pub mod otel_init;

#[path = "otel_plumbing.rs"]
pub mod otel_plumbing;

#[path = "probe_quote_live.rs"]
pub mod probe_quote_live;

#[path = "snapshot_seed.rs"]
pub mod snapshot_seed;

#[path = "with_core_packs_installed_fleet.rs"]
pub mod with_core_packs_installed_fleet;
