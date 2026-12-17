//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "aave_oracle_partial_failure.rs"]
pub mod aave_oracle_partial_failure;

#[path = "chainlink_rpc_feed_data.rs"]
pub mod chainlink_rpc_feed_data;
