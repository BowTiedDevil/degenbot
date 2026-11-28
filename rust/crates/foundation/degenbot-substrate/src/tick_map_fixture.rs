//! Test-only fixtures for the held-read seams.
//!
//! The fixture is test code, so it lives in this module's `tests` child: the
//! ADR-070 writer fence scans production sources for write-capable
//! constructors and reads a `tests.rs` module as what it is.

pub(crate) mod tests;
