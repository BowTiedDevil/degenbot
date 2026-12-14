//! The V4 snapshot read concurrency is a measured setting, not an assumption:
//! these tests prove the knob exists, defaults to the value the bootstrap shipped,
//! and can be lowered and restored by a caller that wants to compare costs.
//!
//! The live measurement (observed wall time or call count at two settings against a
//! real node) belongs to the operator; what lands here is the knob that makes such a
//! measurement possible without editing a `const`.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::num::NonZeroUsize;

use degenbot_pool_updater::{set_v4_snapshot_read_concurrency, v4_snapshot_read_concurrency};

/// The knob is process-wide, so each test restores the default before it asserts.
fn restore() {
    set_v4_snapshot_read_concurrency(0);
}

#[test]
fn the_default_read_concurrency_is_the_shipped_value() {
    restore();
    assert_eq!(
        v4_snapshot_read_concurrency().get(),
        64,
        "the default the bootstrap shipped must remain the default"
    );
}

#[test]
fn a_caller_can_lower_the_concurrency_and_restore_it() {
    restore();
    set_v4_snapshot_read_concurrency(1);
    assert_eq!(v4_snapshot_read_concurrency().get(), 1);
    set_v4_snapshot_read_concurrency(8);
    assert_eq!(v4_snapshot_read_concurrency().get(), 8);
    // Zero is the documented way back to the default, so a measurement cannot leave
    // the process pinned at an experimental setting.
    set_v4_snapshot_read_concurrency(0);
    assert_eq!(v4_snapshot_read_concurrency().get(), 64);
}

#[test]
fn the_knob_is_never_zero() {
    restore();
    for setting in [0, 1, 2, 64, 1_024] {
        set_v4_snapshot_read_concurrency(setting);
        let lanes: NonZeroUsize = v4_snapshot_read_concurrency();
        assert!(lanes.get() >= 1, "a read wave always has at least one lane");
    }
    restore();
}
