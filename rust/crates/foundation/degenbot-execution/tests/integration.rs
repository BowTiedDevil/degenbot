//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "foreign_adapter.rs"]
pub mod foreign_adapter;

#[path = "identity.rs"]
pub mod identity;

#[path = "interface.rs"]
pub mod interface;

#[path = "neutral_path.rs"]
pub mod neutral_path;

#[path = "seam.rs"]
pub mod seam;
