//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "aave_adversarial_capture_replay.rs"]
pub mod aave_adversarial_capture_replay;

#[path = "aave_cassette_replay.rs"]
pub mod aave_cassette_replay;

#[path = "aave_config_cassette_replay.rs"]
pub mod aave_config_cassette_replay;

#[path = "aave_config_span_replay.rs"]
pub mod aave_config_span_replay;

#[path = "aave_discount_token_generation.rs"]
pub mod aave_discount_token_generation;

#[path = "aave_endpoint_generation.rs"]
pub mod aave_endpoint_generation;

#[path = "aave_market_reset.rs"]
pub mod aave_market_reset;

#[path = "aave_market_reset_module.rs"]
pub mod aave_market_reset_module;
