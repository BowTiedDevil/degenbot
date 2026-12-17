//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "config_parity_oracle.rs"]
pub mod config_parity_oracle;

#[path = "config_writer.rs"]
pub mod config_writer;

#[path = "env_family_enumeration.rs"]
pub mod env_family_enumeration;

#[path = "legacy_layout_cutover.rs"]
pub mod legacy_layout_cutover;

#[path = "no_stray_env_reads.rs"]
pub mod no_stray_env_reads;

#[path = "node_layers.rs"]
pub mod node_layers;
