//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "alloc_tracking.rs"]
pub mod alloc_tracking;

#[cfg(all(feature = "capture-fixtures", feature = "cache-lab"))]
#[path = "concentrated_liquidity_cache_lab_goldens.rs"]
pub mod concentrated_liquidity_cache_lab_goldens;

#[cfg(all(feature = "capture-fixtures", feature = "cache-lab"))]
#[path = "concentrated_liquidity_cache_patch_regressions.rs"]
pub mod concentrated_liquidity_cache_patch_regressions;

#[path = "dead_pool_tick_ranges.rs"]
pub mod dead_pool_tick_ranges;

#[path = "live_map_door.rs"]
pub mod live_map_door;

#[cfg(feature = "capture-fixtures")]
#[path = "offline_heavy_replay.rs"]
pub mod offline_heavy_replay;

#[path = "pool_handle_aerodrome.rs"]
pub mod pool_handle_aerodrome;
