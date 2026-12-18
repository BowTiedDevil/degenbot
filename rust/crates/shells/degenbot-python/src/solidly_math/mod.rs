//! Solidly-stable math `PyO3` wrappers over the `degenbot-math` pure core.
//!
//! Thin binding layer that extracts Python arguments, calls the pure-Rust math
//! leaf (`degenbot_math::solidly`), and converts results back to Python `int`s.
//! Mirrors the `balancer_math` / `curve_math` binding shape (top-level
//! functions exported from the declarative `solidly_math` `#[pymodule]`).
//! The GIL is held during computation — the Solidly math operations are cheap
//! and never block on I/O.
//!
//! Wraps the eleven Solidly / Aerodrome / Camelot math functions: the core
//! invariant and get-y leaves, the volatile and stable exact-in/out
//! entrypoints, and the pre-baked stable orchestration helpers the companions
//! use.

pub mod lib;
