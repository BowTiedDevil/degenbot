//! `PyO3` wrappers for the Curve `get_dy` calculator layer.
//!
//! Thin binding layer that extracts Python arguments into a
//! [`DyCalculationInputs`] snapshot, calls the pure Rust core
//! (`degenbot_math::curve::curve_dy_calculator`), and converts the result back
//! to a Python `int`. The I/O orchestration (amp resolution, lending-rate
//! fetch, xp construction) stays in the Python companion; `calculate_dy`
//! performs the pure calculation. Mirrors the `curve_math` binding shape.
//!
//! `calculate_dy_underlying` re-enters Python through `PyBasePoolPort`, which
//! calls the base-pool object's `get_dy`, `calc_token_amount`, and
//! `calc_withdraw_one_coin` companion entry points — so this seam can trigger
//! provider fetches and holds the GIL across those nested calls.

pub mod lib;
