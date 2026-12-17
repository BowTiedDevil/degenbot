//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "precedence.rs"]
pub mod precedence;

#[path = "pump_validation.rs"]
pub mod pump_validation;

#[path = "resolver_layers.rs"]
pub mod resolver_layers;

#[path = "resolvers.rs"]
pub mod resolvers;

#[path = "schema_completeness.rs"]
pub mod schema_completeness;

#[path = "solve_runtime_stances.rs"]
pub mod solve_runtime_stances;
