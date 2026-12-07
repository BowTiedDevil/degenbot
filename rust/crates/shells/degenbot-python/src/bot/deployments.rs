//! Python seam for the Rust-core deployment-identity lookup.
//!
//! Two thin `#[pyfunction]` views over
//! [`degenbot_uniswap::deployments`]: the embedded canonical `deployments.json`
//! is the single source the Python loader *and* the Rust builder both read.
//! These surface the CREATE2-critical fields so a Python builder (and the
//! cross-source lock test) can resolve identity from Rust without touching
//! the Python loader.
//!
//! ```python
//! from degenbot._ffi.deployments import init_hash_for, deployer_for
//! # Uniswap V2 mainnet — deployer=None → effective = factory.
//! assert init_hash_for(1, "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f")
//! assert deployer_for(1, "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f") == \
//!     "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"
//! # PancakeSwap V3 mainnet — separate deployer (the load-bearing case).
//! assert deployer_for(1, "0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865") == \
//!     "0x41ff9AA7e16B8B1a8a8dc4f0eFacd93D02d071c9"
//! ```
//!
//! Lives in this `bot::deployments.rs` file (not in the standalone
//! `degenbot-uniswap` crate) so the Rust core stays `pyo3`-free per the
//! ADR-005 standalone constraint. The view is built at call time from the
//! parsed `&'static` record (no second copy of the data).

use crate::prelude::*;

use address_utils::{address_to_checksum_string, parse_address};
use degenbot_uniswap::deployments as core_deployments;

/// Resolve the CREATE2 init code hash for a ``(chain_id, factory)`` pair from
/// the embedded canonical `deployments.json`.
///
/// Returns the hash as a lowercase `0x`-prefixed hex string, or `None` when
/// the ``(chain, factory)`` is not a shipped deployment OR the row carries
/// no CREATE2 address generation (Aerodrome, Balancer). Address lookup is
/// case-insensitive.
///
/// # Errors
/// Returns `ValueError` if `factory` is not a valid hex address.
#[pyfunction]
fn init_hash_for(chain_id: u64, factory: &str) -> PyResult<Option<String>> {
    let addr = parse_address(factory)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok(core_deployments::lookup(chain_id, addr)
        .and_then(|rec| rec.init_hash.map(|h| format!("{h:#x}"))))
}

/// Resolve the *effective* CREATE2 deployer for a ``(chain_id, factory)``
/// pair from the embedded canonical `deployments.json`.
///
/// The effective deployer is the row's `deployer` when set, else the
/// `factory` itself (the `null → factory` convention). Returns the
/// EIP-55 checksummed address, or `None` for an unregistered
/// ``(chain, factory)``. This is the load-bearing helper for the
/// separate-deployer case (`PancakeSwap` V3 uses a deployer distinct from
/// its factory).
///
/// # Errors
/// Returns `ValueError` if `factory` is not a valid hex address.
#[pyfunction]
fn deployer_for(chain_id: u64, factory: &str) -> PyResult<Option<String>> {
    let addr = parse_address(factory)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok(core_deployments::lookup(chain_id, addr)
        .map(|rec| address_to_checksum_string(&rec.effective_deployer())))
}

/// Resolve the effective CREATE2 deployer for a ``(chain_id, factory)`` pair,
/// with the `None -> factory` convention applied. Returns the factory itself
/// when the ``(chain, factory)`` is not in the shipped JSON.
#[pyfunction]
fn resolve_deployer(chain_id: u64, factory: &str) -> PyResult<String> {
    let addr = parse_address(factory)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok(address_to_checksum_string(
        &core_deployments::resolve_deployer(chain_id, addr),
    ))
}

/// Resolve the CREATE2 init code hash a V3 ``(chain_id, factory)`` registration
/// stores, from the embedded canonical `deployments.json`.
///
/// A shipped row answers its *measured* hash as a lowercase `0x`-prefixed hex
/// string: its own `init_hash`, or — for an EIP-1167 clone row, whose pools are
/// minimal-proxy clones — the clone's init code hash derived from its verified
/// `implementation_address` (the Aerodrome V2/V3 rows). A measured hash is
/// admitted on every chain. An unshipped ``(chain, factory)`` has no measured
/// hash: the call answers the documented Uniswap V3 mainnet default on chain 1
/// (the measured mainnet) and on the chain-0 placeholder ``Bot()`` registers
/// under (the ad-hoc/offline path — no network exists there), as an ASSUMED
/// hash; every real other network is refused, because a pool identity must come
/// from a shipped record. Address lookup is case-insensitive.
///
/// The answer is ``(hash, standing)``: the standing names what stands behind
/// the hash — ``"verified"`` for a shipped row's measurement, ``"assumed"`` for
/// the documented mainnet default. A bare hash could not say which it was.
///
/// # Errors
/// ``ValueError`` if `factory` is not a valid hex address, or if the
/// ``(chain, factory)`` has no verifiable CREATE2 init hash on that chain
/// (unshipped off the admitted chains, or a row with no address-derived
/// identity, i.e. a Balancer row carrying neither an init hash nor a clone
/// implementation).
#[pyfunction]
fn resolve_v3_init_hash(chain_id: u64, factory: &str) -> PyResult<(String, &'static str)> {
    let addr = parse_address(factory)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    admitted_init_hash(
        chain_id,
        addr,
        core_deployments::resolve_v3_init_hash(chain_id, addr),
    )
}

/// Resolve the CREATE2 init code hash a V2 ``(chain_id, factory)`` registration
/// stores — the V2 twin of ``resolve_v3_init_hash``: a shipped row's measured
/// hash (its own, or the EIP-1167 clone hash its `implementation_address`
/// names) on every chain, the documented Uniswap V2 mainnet default (an ASSUMED
/// hash) for an unshipped ``(chain, factory)`` on chain 1 and the chain-0
/// placeholder only, and a ``ValueError`` refusal on every real other network.
/// The answer is ``(hash, standing)``, the V2 twin of ``resolve_v3_init_hash``'s:
/// ``"verified"`` for a shipped row's measurement, ``"assumed"`` for the
/// documented mainnet default.
///
/// # Errors
/// ``ValueError`` if `factory` is not a valid hex address, or if the
/// ``(chain, factory)`` has no verifiable CREATE2 init hash on that chain
/// (unshipped off the admitted chains, or a row with no address-derived
/// identity, i.e. a Balancer row).
#[pyfunction]
fn resolve_v2_init_hash(chain_id: u64, factory: &str) -> PyResult<(String, &'static str)> {
    let addr = parse_address(factory)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    admitted_init_hash(
        chain_id,
        addr,
        core_deployments::resolve_v2_init_hash(chain_id, addr),
    )
}

/// The admitted init hash and the standing its provenance carries: a shipped
/// row's measurement is ``"verified"``, the documented mainnet default is
/// ``"assumed"``.
///
/// A provenance with no standing (a row carrying neither an init hash nor a
/// clone implementation) never reaches the admission — [`admit_init_hash`]
/// refuses it first — so the `RuntimeError` is the seam refusing to render a
/// hash whose provenance it cannot name.
fn admitted_init_hash(
    chain_id: u64,
    factory: alloy::primitives::Address,
    provenance: core_deployments::InitHashProvenance,
) -> PyResult<(String, &'static str)> {
    let init_hash = core_deployments::admit_init_hash(chain_id, factory, provenance)
        .map_err(|refusal| pyo3::exceptions::PyValueError::new_err(refusal.to_string()))?;
    provenance.standing().map_or_else(
        || {
            Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "chain {chain_id} factory {factory}: the admitted init hash carries no \
                 identity standing"
            )))
        },
        |standing| Ok((format!("{init_hash:#x}"), standing.as_str())),
    )
}

/// Register the `init_hash_for` / `deployer_for` free functions on the
/// `degenbot._ffi.deployments` submodule.
/// The `degenbot._ffi.deployments` Python submodule (declarative
/// `#[pymodule]`), carrying the deployment-identity lookup over the
/// embedded deployments.json. The parent module registers
/// the submodule itself and its `sys.modules` entry.
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod deployments {
    #[pymodule_export]
    use super::{
        deployer_for, init_hash_for, resolve_deployer, resolve_v2_init_hash, resolve_v3_init_hash,
    };
}
