//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "parity_inspector.rs"]
pub mod parity_inspector;

#[path = "parity_pool_builder.rs"]
pub mod parity_pool_builder;

#[path = "parity_v2_swap.rs"]
pub mod parity_v2_swap;

#[path = "parity_v3_swap.rs"]
pub mod parity_v3_swap;

#[path = "parity_v4_swap.rs"]
pub mod parity_v4_swap;

#[path = "reachability.rs"]
pub mod reachability;

#[path = "session_end_fact.rs"]
pub mod session_end_fact;

#[path = "session_path_identity.rs"]
pub mod session_path_identity;
