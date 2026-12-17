//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "bribe_config_contract.rs"]
pub mod bribe_config_contract;

#[path = "command_stream_bytepin.rs"]
pub mod command_stream_bytepin;

#[path = "encode_intake.rs"]
pub mod encode_intake;

#[path = "encoders_parity.rs"]
pub mod encoders_parity;

#[path = "grammar_parity.rs"]
pub mod grammar_parity;
