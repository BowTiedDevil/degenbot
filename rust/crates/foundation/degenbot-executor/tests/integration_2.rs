//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "honesty_invariant.rs"]
pub mod honesty_invariant;

#[path = "native_eth_3hop_bridge.rs"]
pub mod native_eth_3hop_bridge;

#[path = "release_registry.rs"]
pub mod release_registry;

#[path = "walker_shapes_layout.rs"]
pub mod walker_shapes_layout;

#[path = "zero_capital.rs"]
pub mod zero_capital;
