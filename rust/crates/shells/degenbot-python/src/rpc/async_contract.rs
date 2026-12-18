//! Async contract interface with ABI encoding/decoding.

use crate::ambient_runtime::future_into_py;
use crate::contract::Contract;
use crate::prelude::*;
use crate::rpc::provider::PyAlloyProvider;
use std::sync::Arc;

/// Async contract wrapper for Python.
#[pyclass(name = "AsyncContract", module = "degenbot._ffi.contract")]
pub struct PyAsyncContract {
    contract: Arc<Contract>,
}

#[pymethods]
impl PyAsyncContract {
    /// Args:
    ///     address: Contract address (hex string)
    ///     `provider_url`: RPC provider URL (HTTP/HTTPS or IPC path)
    #[staticmethod]
    #[pyo3(signature = (address, provider_url, max_retries=None))]
    fn create(
        py: Python<'_>,
        address: String,
        provider_url: String,
        max_retries: Option<u32>,
    ) -> PyResult<Bound<'_, PyAny>> {
        let retries = max_retries.unwrap_or(crate::provider::DEFAULT_MAX_RETRIES);
        future_into_py(py, async move {
            let provider = crate::provider_seam::live_provider(&provider_url, retries)
                .await
                .map_err(Into::<PyErr>::into)?;

            let provider = Arc::new(provider);

            let contract = Contract::new(&address, provider).map_err(Into::<PyErr>::into)?;

            Ok(Self {
                contract: Arc::new(contract),
            })
        })
    }

    /// Create an async contract from an existing `AlloyProvider`, sharing
    /// its connection pool across multiple contract instances.
    ///
    /// Args:
    ///     address: Contract address (hex string)
    ///     provider: An existing `AlloyProvider` instance
    #[staticmethod]
    fn from_provider(address: &str, provider: &PyAlloyProvider) -> PyResult<Self> {
        let contract =
            Contract::new(address, Arc::clone(&provider.provider)).map_err(Into::<PyErr>::into)?;
        Ok(Self {
            contract: Arc::new(contract),
        })
    }

    /// Execute a contract call asynchronously.
    ///
    /// Args:
    ///     `function_signature`: Function signature like "balanceOf(address)"
    ///     args: List of arguments as strings
    ///     `block_number`: Optional block number to query
    ///
    /// Returns:
    ///     List of decoded return values as strings
    #[pyo3(signature = (function_signature, args, block_number=None))]
    fn call<'py>(
        &self,
        py: Python<'py>,
        function_signature: String,
        args: Vec<String>,
        block_number: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let contract = Arc::clone(&self.contract);

        future_into_py(py, async move {
            contract
                .call(&function_signature, &args, block_number)
                .await
                .map_err(Into::<PyErr>::into)
        })
    }

    /// Batch execute multiple contract calls in parallel.
    ///
    /// Args:
    ///     calls: List of (`function_signature`, args) tuples
    ///     `block_number`: Optional block number to query
    ///
    /// Returns:
    ///     List of results in call order, where each result is a list of decoded return values
    #[pyo3(signature = (calls, block_number=None))]
    fn batch_call<'py>(
        &self,
        py: Python<'py>,
        calls: Vec<(String, Vec<String>)>,
        block_number: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let contract = Arc::clone(&self.contract);

        future_into_py(py, async move {
            let mut set = tokio::task::JoinSet::new();
            for (index, (func_sig, args)) in calls.into_iter().enumerate() {
                let contract = Arc::clone(&contract);
                set.spawn(async move {
                    let result = contract
                        .call(&func_sig, &args, block_number)
                        .await
                        .map_err(Into::<PyErr>::into);
                    (index, result)
                });
            }

            // JoinSet yields in completion order; the caller's positional
            // contract is call order, so reassemble by the spawned index.
            let mut results = Vec::with_capacity(set.len());
            while let Some(task_result) = set.join_next().await {
                let (index, call_result) = task_result.map_err(|e| {
                    pyo3::exceptions::PyRuntimeError::new_err(format!("Task panicked: {e}"))
                })?;
                results.push((index, call_result));
            }
            results.sort_by_key(|(index, _)| *index);
            results
                .into_iter()
                .map(|(_, call_result)| call_result)
                .collect::<Result<Vec<_>, _>>()
        })
    }

    /// Get the contract address.
    #[getter]
    fn address(&self) -> String {
        format!("{:#x}", self.contract.address())
    }
}
