//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "run_directory.rs"]
pub mod run_directory;

#[path = "runs_root.rs"]
pub mod runs_root;

#[path = "xdg_explicit_path.rs"]
pub mod xdg_explicit_path;

#[path = "xdg_state_root.rs"]
pub mod xdg_state_root;
