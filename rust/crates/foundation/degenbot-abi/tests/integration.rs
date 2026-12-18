//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "bit_width.rs"]
pub mod bit_width;

#[path = "narrow_uint_width_probe.rs"]
pub mod narrow_uint_width_probe;

#[path = "width_range_parity.rs"]
pub mod width_range_parity;

#[path = "empty_types_rule_parity.rs"]
pub mod empty_types_rule_parity;
