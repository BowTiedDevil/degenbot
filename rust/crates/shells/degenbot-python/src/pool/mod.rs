//! `PyO3` seam for the pool-verification surface.
//!
//! This module exposes `verify_liquidity_map`, the read-only on-chain-truth
//! spot check. The pool coordinator is driven by Rust/CLI (`run_exchange_sync` /
//! `run_exchange_forever`); no Python pool-run entry remains.

use std::path::PathBuf;
use std::str::FromStr;

use alloy::primitives::{Address, B256};
use pyo3::prelude::*;
use pyo3::types::PyDict;

use degenbot_pool_updater::run::RunError;

/// The pool identity a verify call is keyed by, resolved from the `family`
/// argument plus the raw argument strings.
#[derive(Debug)]
enum VerifyIdentity {
    /// A V3 pool contract, plus the checksummed key its committed row is
    /// stored under.
    V3 {
        /// The pool contract.
        pool_address: Address,
        /// The committed `pools` row key.
        db_key: String,
    },
    /// A V4 pool: its `PoolManager` singleton, its `PoolId`, plus the caller's
    /// `pool_id` text. The committed `pool_hash` column stores that text
    /// verbatim, so re-formatting the parsed value would miss row spellings
    /// the lookup accepts.
    V4 {
        /// The V4 `PoolManager` singleton.
        pool_manager: Address,
        /// The V4 pool identity.
        pool_id: B256,
        /// The committed `pool_hash` row key.
        db_key: String,
    },
}

/// Resolve a verify call's identity, refusing a key that names no pool before
/// any DB open or provider build.
fn parse_verify_identity(
    family: &str,
    address_or_manager: &str,
    pool_id: Option<&str>,
) -> PyResult<VerifyIdentity> {
    use pyo3::exceptions::PyValueError;

    match family {
        "v3" => {
            if pool_id.is_some() {
                return Err(PyValueError::new_err(
                    "pool_id names a V4 pool; pass None with family \"v3\"",
                ));
            }
            let pool_address: Address = address_or_manager
                .parse()
                .map_err(|e| PyValueError::new_err(format!("bad pool_address: {e}")))?;
            Ok(VerifyIdentity::V3 {
                pool_address,
                db_key: pool_address.to_checksum(None),
            })
        }
        "v4" => {
            let pool_id_hex = pool_id.ok_or_else(|| {
                PyValueError::new_err("pool_id is required with family \"v4\" (bytes32 hex)")
            })?;
            let pool_manager: Address = address_or_manager
                .parse()
                .map_err(|e| PyValueError::new_err(format!("bad pool_manager_address: {e}")))?;
            // `B256::from_str` already tolerates exactly ONE `0x` prefix, so a
            // manual strip in front of it accepted the malformed `0x0x…` — a pool
            // identity the caller never spelled, keyed into a live verify read.
            let pool_id = B256::from_str(pool_id_hex)
                .map_err(|e| PyValueError::new_err(format!("bad pool_id: {e}")))?;
            Ok(VerifyIdentity::V4 {
                pool_manager,
                pool_id,
                db_key: pool_id_hex.to_string(),
            })
        }
        other => Err(PyValueError::new_err(format!(
            "unknown family {other:?}; expected \"v3\" or \"v4\""
        ))),
    }
}

/// `degenbot._ffi.pool.verify_liquidity_map(database_path, rpc_url, chain_id,
/// family, address_or_manager, pool_id, block_number) -> list[dict]`
///
/// Standalone on-chain-truth verification of one pool's COMMITTED liquidity
/// map (read-only — no SQL writes, no event apply). Opens the DB, fetches the
/// pool's `liquidity_positions` rows, builds the in-memory map, + compares
/// EVERY tick + (derived) bitmap word against chain state at `block_number`:
/// `IUniswapV3Pool.ticks(int24)` / `tickBitmap(int16)` batched through
/// Multicall3 for `family="v3"`, the singleton
/// `PoolManager.extsload(bytes32[])` for `family="v4"`. Returns the divergence
/// list (empty when the DB matches the chain at `block_number`).
///
/// This is the post-run spot check: the coordinator verifies canonical
/// head/pin coordinates on commit, not the liquidity-map gate; this function
/// compares the already-committed map with chain truth.
///
/// The GIL is released across the whole call (`py.detach`); the live
/// `AlloyProvider` is built through [`crate::provider_seam`] and the call
/// runs on the ambient tokio runtime — a missing runtime is a typed error,
/// never a per-call runtime build
/// ([`crate::provider_seam::require_ambient_runtime`]; mirrors the aave
/// verify seam).
///
/// # Args
///
/// - `database_path` — the readable `DegenbotDb` path holding the committed map.
/// - `rpc_url` — the HTTP RPC endpoint.
/// - `chain_id` — the chain the pool's committed rows belong to.
/// - `family` — `"v3"` (a pool contract) or `"v4"` (the `PoolManager`
///   singleton).
/// - `address_or_manager` — the V3 pool address, or the V4 `PoolManager`
///   address.
/// - `pool_id` — the V4 `PoolId` (bytes32 hex, `0x…`); `None` for `"v3"`.
/// - `block_number` — the block the on-chain reads pin.
///
/// # Raises
///
/// `ValueError` for a key that names no pool (unknown family, malformed
/// address or `pool_id`, a `pool_id` on a V3 call, none on a V4 call), for a
/// DB or RPC failure, and when no ambient tokio runtime exists.
#[pyfunction]
#[pyo3(signature = (database_path, rpc_url, chain_id, family, address_or_manager, pool_id, block_number))]
#[expect(clippy::too_many_arguments)]
fn verify_liquidity_map(
    py: Python<'_>,
    database_path: &str,
    rpc_url: &str,
    chain_id: i64,
    family: &str,
    address_or_manager: &str,
    pool_id: Option<&str>,
    block_number: u64,
) -> PyResult<Vec<Py<PyDict>>> {
    use degenbot_db::{DbError, PoolUpdaterDb};
    use degenbot_pool_updater::verify_liquidity_map_on_chain;
    use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;

    let path = PathBuf::from(database_path);
    let identity = parse_verify_identity(family, address_or_manager, pool_id)?;

    let divergences = py
        .detach(move || {
            // The verify seams' runtime policy, spelled once in the seam
            // module: resolve the ambient runtime BEFORE any DB work, and
            // refuse a missing one with a typed error instead of building +
            // dropping a per-call multi-thread runtime (its default worker
            // count is the raw core count — the dead tokio-rt-worker churn
            // source in the live process).
            crate::provider_seam::require_ambient_runtime()?;
            // The diagnostic handle and its ONE read transaction: the pool's
            // committed state and its full map are one snapshot, and the
            // transaction is rolled back before the provider is built.
            let (database, _schema_state) = PoolUpdaterDb::open_read_only(&path)?;
            let (computed, target) = match &identity {
                VerifyIdentity::V3 {
                    pool_address,
                    db_key,
                } => (
                    database
                        .verification(|tx| tx.v3_verification_state(chain_id, db_key))?
                        .ok_or_else(|| {
                            RunError::Db(DbError::Decode(format!(
                                "v3 pool {db_key} not found on chain {chain_id}"
                            )))
                        })?
                        .into_update(),
                    LiquidityMapTarget::V3(*pool_address),
                ),
                VerifyIdentity::V4 {
                    pool_manager,
                    pool_id,
                    db_key,
                } => (
                    database
                        .for_v4_manager_verification(*pool_manager, true)
                        .verification(|tx| tx.v4_verification_state(db_key, chain_id))?
                        .ok_or_else(|| {
                            RunError::Db(DbError::Decode(format!(
                                "v4 pool {db_key} not found on chain {chain_id}"
                            )))
                        })?
                        .into_update(),
                    LiquidityMapTarget::V4 {
                        pool_manager: *pool_manager,
                        pool_id: *pool_id,
                    },
                ),
            };
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            crate::provider_seam::drive(verify_liquidity_map_on_chain(
                &provider,
                target,
                &computed,
                block_number,
            ))
        })
        .map_err(|err| run_err_to_py(&err))?;

    Ok(divergences_to_dicts(py, &divergences))
}

/// Encode a [`degenbot_pool_updater::LiquidityDivergence`] list as a list of
/// dicts (empty when nothing diverges). Each dict carries `variant` + the named fields for
/// bisect-able triage (the same shape the pre-commit gate surfaces).
#[expect(clippy::unwrap_used)] // dict.set_item can't fail on these literal values
fn divergences_to_dicts(
    py: Python<'_>,
    divergences: &[degenbot_pool_updater::LiquidityDivergence],
) -> Vec<Py<PyDict>> {
    use degenbot_pool_updater::LiquidityDivergence;
    let mut out = Vec::with_capacity(divergences.len());
    for d in divergences {
        let dict = PyDict::new(py);
        match d {
            LiquidityDivergence::TickGross {
                tick,
                expected,
                actual,
            } => {
                dict.set_item("variant", "TickGross").unwrap();
                dict.set_item("tick", tick).unwrap();
                dict.set_item("expected", format!("{expected}")).unwrap();
                dict.set_item("actual", format!("{actual}")).unwrap();
            }
            LiquidityDivergence::TickNet {
                tick,
                expected,
                actual,
            } => {
                dict.set_item("variant", "TickNet").unwrap();
                dict.set_item("tick", tick).unwrap();
                dict.set_item("expected", format!("{expected}")).unwrap();
                dict.set_item("actual", format!("{actual}")).unwrap();
            }
            LiquidityDivergence::BitmapWord {
                word,
                expected,
                actual,
            } => {
                dict.set_item("variant", "BitmapWord").unwrap();
                dict.set_item("word", word).unwrap();
                dict.set_item("expected", format!("{expected}")).unwrap();
                dict.set_item("actual", format!("{actual}")).unwrap();
            }
            LiquidityDivergence::TickPresence {
                tick,
                stored,
                observed,
            } => {
                dict.set_item("variant", "TickPresence").unwrap();
                dict.set_item("tick", tick).unwrap();
                dict.set_item("stored", stored).unwrap();
                dict.set_item("observed", observed).unwrap();
            }
        }
        out.push(dict.unbind());
    }
    out
}

// Shared with the Aave updater seam. Re-exported here so the shared updater seam's
// `cancel_handle: &CancelHandle` resolves + existing `pool::CancelHandle`
// references work.
pub use crate::cancel::CancelHandle;

/// Map a [`RunError`] to a Python exception.
///
/// Every [`RunError`] is an operation failure and maps to `ValueError` (the
/// degenbot convention, mirroring [`crate::db::db_err_to_py`] where `Db`
/// variants already land).
fn run_err_to_py(err: &RunError) -> PyErr {
    pyo3::exceptions::PyValueError::new_err(err.to_string())
}

/// The `degenbot._ffi.pool` Python submodule (declarative `#[pymodule]`),
/// exposing only the read-only liquidity-map verification function
/// `verify_liquidity_map`. No Python pool-run entry remains: the pool
/// coordinator is driven from Rust/CLI. The parent module registers the
/// submodule itself and its `sys.modules` entry. `CancelHandle` is registered
/// by `crate::cancel::cancel` (shared with the Aave updater seam).
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod pool {
    #[pymodule_export]
    use super::verify_liquidity_map;
}

#[cfg(all(test, feature = "auto-initialize"))]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// The `PoolId` the V4 verify cases carry.
    const POOL_ID_HEX: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";

    /// The V3 pool address fake the offline cases carry.
    const V3_POOL: &str = "0x0000000000000000000000000000000000000001";

    /// The V4 `PoolManager` address fake the offline cases carry.
    const V4_MANAGER: &str = "0x0000000000000000000000000000000000000002";

    /// A V4 pool id as BARE hex — what one `0x` prefix, or none, must decode to.
    const POOL_ID_BODY: &str = "4f88f7c99022eace4740c6898f59ce6a2e798a1e64ce54589720b7153eb224a7";

    /// The pool id a resolved verify identity carries.
    fn parsed_pool_id(identity: &VerifyIdentity) -> alloy::primitives::B256 {
        match identity {
            VerifyIdentity::V4 { pool_id, .. } => *pool_id,
            other @ VerifyIdentity::V3 { .. } => panic!("expected a v4 identity, got {other:?}"),
        }
    }

    /// One prefix, EXACTLY: `B256::from_str` already tolerates one, so a manual
    /// `strip_prefix("0x")` in front of it accepted the malformed `0x0x…` — a
    /// pool identity the caller never spelled, silently keyed into the verify
    /// call instead of refused.
    #[test]
    fn the_v4_pool_id_door_accepts_exactly_one_prefix() {
        let prefixed = parsed_pool_id(
            &parse_verify_identity("v4", V4_MANAGER, Some(&format!("0x{POOL_ID_BODY}")))
                .expect("one prefix decodes"),
        );
        let bare = parsed_pool_id(
            &parse_verify_identity("v4", V4_MANAGER, Some(POOL_ID_BODY))
                .expect("no prefix decodes"),
        );
        assert_eq!(bare, prefixed, "both accepted spellings name one pool");

        let err = parse_verify_identity("v4", V4_MANAGER, Some(&format!("0x0x{POOL_ID_BODY}")))
            .expect_err("a second prefix is malformed, not an id to trim");
        assert!(err.to_string().contains("bad pool_id"), "{err}");
    }

    /// With NO ambient tokio runtime, the verify seam must fail with the typed
    /// no-ambient-runtime error INSTEAD of building + dropping a per-call
    /// multi-thread runtime (its default worker count is the raw core count —
    /// the dead tokio-rt-worker churn seen in the live process). An empty
    /// in-memory DB + an unroutable RPC keep the test offline; the
    /// runtime-policy check fires before any DB work, for BOTH key shapes.
    #[test]
    fn verify_no_ambient_runtime_errors_instead_of_spawning() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must have no ambient tokio runtime"
        );
        Python::attach(|py| {
            for (family, address_or_manager, pool_id) in
                [("v3", V3_POOL, None), ("v4", V4_MANAGER, Some(POOL_ID_HEX))]
            {
                let err = verify_liquidity_map(
                    py,
                    ":memory:",
                    "http://127.0.0.1:1",
                    1,
                    family,
                    address_or_manager,
                    pool_id,
                    1,
                )
                .unwrap_err();
                let msg = err.to_string();
                assert!(
                    msg.contains("no ambient tokio runtime"),
                    "expected the typed no-ambient-runtime error, got: {msg}"
                );
                assert!(
                    !msg.contains("database error"),
                    "must fail on runtime policy before DB work, got: {msg}"
                );
            }
        });
    }

    /// A key that names no pool is a `ValueError` raised before the DB open,
    /// the provider build, and the runtime-policy check.
    #[test]
    fn verify_refuses_a_key_that_names_no_pool() {
        use pyo3::exceptions::PyValueError;

        Python::attach(|py| {
            for (family, address_or_manager, pool_id) in [
                ("v2", V3_POOL, None),
                ("v3", V3_POOL, Some(POOL_ID_HEX)),
                ("v4", V4_MANAGER, None),
                ("v4", "not-an-address", Some(POOL_ID_HEX)),
                ("v4", V4_MANAGER, Some("0xnothex")),
            ] {
                let err = verify_liquidity_map(
                    py,
                    ":memory:",
                    "http://127.0.0.1:1",
                    1,
                    family,
                    address_or_manager,
                    pool_id,
                    1,
                )
                .unwrap_err();
                assert!(
                    err.is_instance_of::<PyValueError>(py),
                    "family {family:?} with pool_id {pool_id:?} must be refused as                      ValueError, got: {err}"
                );
            }
        });
    }
}
