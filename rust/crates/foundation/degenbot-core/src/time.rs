//! Wall-clock epoch reads — the one conversion from `SystemTime` to Unix
//! milliseconds, shared by every crate that stamps a record with wall time.
//!
//! Distinct from the process's monotonic clocks (`Instant`): a stamp that a
//! later process, a database row, or an operator judges must name the same
//! instant on both sides, so it reads the epoch clock here.

use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

/// Milliseconds since the Unix epoch.
///
/// One clamp policy for every stamp: a clock behind the epoch reports `0`, and
/// a millisecond count past `u64` reports `u64::MAX` (reachable only in 584
/// million years). A caller that must distinguish a failed read raises it
/// through [`try_unix_ms`].
#[must_use]
pub fn unix_ms() -> u64 {
    try_unix_ms().unwrap_or(0)
}

/// Milliseconds since the Unix epoch, or the reason the system clock cannot
/// name an instant.
///
/// `u64` clamps rather than wraps: a millisecond count past `u64::MAX` reports
/// `u64::MAX`, so a stamp is never silently smaller than a real one.
///
/// # Errors
///
/// [`SystemTimeError`] when the clock reads before the Unix epoch.
pub fn try_unix_ms() -> Result<u64, SystemTimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn unix_ms_agrees_with_the_fallible_read() {
        let fallible = try_unix_ms().expect("the system clock is after the Unix epoch");
        let infallible = unix_ms();
        // The two reads are separate clock samples; only the order is pinned.
        assert!(infallible >= fallible);
        assert!(infallible > 1_700_000_000_000);
    }
}
