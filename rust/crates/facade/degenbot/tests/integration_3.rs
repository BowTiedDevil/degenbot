//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "session_position_identity.rs"]
pub mod session_position_identity;

#[path = "session_position_reachability.rs"]
pub mod session_position_reachability;

#[path = "standalone_typed_door.rs"]
pub mod standalone_typed_door;

#[path = "strategy_plane_hosting.rs"]
pub mod strategy_plane_hosting;

#[path = "strategy_reexports.rs"]
pub mod strategy_reexports;

#[path = "tier3_path5000_v4_clamp.rs"]
pub mod tier3_path5000_v4_clamp;

#[path = "tier3_path73385_v4_oracle.rs"]
pub mod tier3_path73385_v4_oracle;

#[path = "tier3_terminal_v2_crossing.rs"]
pub mod tier3_terminal_v2_crossing;
