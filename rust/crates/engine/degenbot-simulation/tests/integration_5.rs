//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[cfg(feature = "test-harness")]
#[path = "harness_poolv3.rs"]
pub mod harness_poolv3;

#[path = "inv_t2_settlement_capital.rs"]
pub mod inv_t2_settlement_capital;

#[cfg(feature = "evm2-jit")]
#[path = "jit_spine.rs"]
pub mod jit_spine;

#[path = "journal_pools.rs"]
pub mod journal_pools;

#[path = "mirror_anchor_coverage.rs"]
pub mod mirror_anchor_coverage;

#[path = "production_leaf.rs"]
pub mod production_leaf;

#[path = "read_anchor.rs"]
pub mod read_anchor;

#[path = "read_hub.rs"]
pub mod read_hub;
