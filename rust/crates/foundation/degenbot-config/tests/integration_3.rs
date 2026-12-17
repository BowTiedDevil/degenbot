//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "standard_file_path.rs"]
pub mod standard_file_path;

#[path = "strategy_backrun_facet.rs"]
pub mod strategy_backrun_facet;

#[path = "strategy_facets.rs"]
pub mod strategy_facets;

#[path = "strategy_readiness.rs"]
pub mod strategy_readiness;

#[path = "strategy_settlement_facet.rs"]
pub mod strategy_settlement_facet;
