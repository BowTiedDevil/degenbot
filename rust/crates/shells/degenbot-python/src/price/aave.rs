//! `PyAavePriceOracle` — `PyO3` wrapper over
//! [`degenbot_price::AavePriceOracle`].
//!
//! Python companion shell `OraclePriceFetcher`
//! (:mod:`degenbot.aave.analysis.orchestrator`) delegates `fetch` to this. The
//! refusal semantics live in the Rust core: a batch that could not price an
//! asset is refused naming that asset, so no caller can value a leg the oracle
//! never priced.

use crate::prelude::*;
use crate::rpc::provider::PyAlloyProvider;
use degenbot_price::AavePriceOracle;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::types::PyDict;
use runtime::get_runtime;

/// A typed Aave price-oracle reader.
///
/// Constructed with the oracle contract address + a shared `AlloyProvider`;
/// `fetch` batches one `getAssetPrice(address)` `eth_call` per asset and
/// refuses the whole batch naming any unpriced asset.
#[pyclass(name = "AavePriceOracle", module = "degenbot._ffi.price")]
pub struct PyAavePriceOracle {
    oracle: AavePriceOracle,
}

#[pymethods]
impl PyAavePriceOracle {
    /// Create a new Aave price-oracle reader.
    ///
    /// Args:
    ///     `oracle_address`: Aave price-oracle contract address (hex string)
    ///     provider: An existing `AlloyProvider` instance
    #[new]
    #[pyo3(signature = (oracle_address, provider))]
    fn new(oracle_address: &str, provider: &PyAlloyProvider) -> PyResult<Self> {
        let oracle = AavePriceOracle::new(oracle_address, provider.provider.clone())
            .map_err(Into::<PyErr>::into)?;
        Ok(Self { oracle })
    }

    /// The oracle contract address (EIP-55 checksummed hex string).
    #[getter]
    fn address(&self) -> String {
        format!("{:#x}", self.oracle.address())
    }

    /// Call `getAssetPrice(asset)` and return the `uint256` price.
    ///
    /// Args:
    ///     `asset_address`: Token address (hex string)
    ///
    /// Returns:
    ///     The price as a Python int.
    #[pyo3(signature = (asset_address,))]
    fn get_asset_price<'py>(
        &self,
        py: Python<'py>,
        asset_address: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let asset = crate::address_utils::parse_address(asset_address)
            .map_err(|e| PyValueError::new_err(format!("Invalid asset address: {e}")))?;
        let oracle = self.oracle.clone();
        let price = py
            .detach(|| get_runtime().block_on(async { oracle.get_asset_price(asset, None).await }))
            .map_err(Into::<PyErr>::into)?;
        crate::conversion::alloy::u256_to_py(py, &price)
    }

    /// Fetch prices for a batch of assets.
    ///
    /// Every asset must be priced: an asset the oracle refuses (contract revert,
    /// decode error, or any other RPC failure) raises `ValueError` naming it,
    /// because a partial price map is a valuation that prices the missing leg at
    /// nothing.
    ///
    /// Args:
    ///     `asset_addresses`: Iterable of token addresses (hex strings)
    ///
    /// Returns:
    ///     A dict mapping each checksummed asset address to its price (int).
    ///
    /// Raises:
    ///     `ValueError`: the oracle priced no such asset (named), or an address
    ///         is malformed.
    ///     `RuntimeError`: the read itself failed.
    #[pyo3(signature = (asset_addresses,))]
    fn fetch<'py>(
        &self,
        py: Python<'py>,
        asset_addresses: Vec<String>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let parsed: Vec<(String, alloy::primitives::Address)> = asset_addresses
            .into_iter()
            .map(|addr| {
                let parsed = crate::address_utils::parse_address(&addr)
                    .map_err(|e| PyValueError::new_err(format!("Invalid asset address: {e}")))?;
                Ok((parsed.to_checksum(None), parsed))
            })
            .collect::<PyResult<Vec<_>>>()?;

        let oracle = self.oracle.clone();
        let batch = py.detach(|| {
            get_runtime().block_on(async {
                let assets: Vec<alloy::primitives::Address> =
                    parsed.iter().map(|(_, a)| *a).collect();
                oracle.fetch_prices(&assets, None).await
            })
        });

        // The batch is consumed as a whole: an asset the oracle left unpriceable
        // reaches the caller as a refusal naming it, never as an absent key that
        // a valuation downstream would read as worth nothing.
        let prices = batch.complete().map_err(Into::<PyErr>::into)?;

        let result = PyDict::new(py);
        for (checksum, addr) in parsed {
            let price = prices.get(&addr).ok_or_else(|| {
                PyRuntimeError::new_err(format!(
                    "Aave price oracle: complete() omitted requested asset {checksum}"
                ))
            })?;
            result.set_item(checksum, crate::conversion::alloy::u256_to_py(py, price)?)?;
        }
        Ok(result)
    }
}
