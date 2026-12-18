//! `PyO3` bindings for the pathfinding graph + DFS.
//!
//! Thin translator over `degenbot_pathfinding::graph`. No business logic —
//! extract args (flat int tuples from Python) → build `OwnedPathFinder` →
//! yield paths lazily via the Python iterator protocol.
//!
//! `build_path_graph` choreographs the ONE typed graph read
//! (`PoolChainReadSession::path_graph`: the edge list and the candidate-token
//! set from one read transaction), the candidate-token edge filter, and the
//! core `degenbot_pathfinding::graph::PathGraph` build + `prune_dead_ends`;
//! the Python `_prepare_graph` delegates to it.

#![expect(clippy::doc_markdown)]

use crate::prelude::*;
#[cfg(all(feature = "pathfinding", feature = "db"))]
use degenbot_db::read_session::{PoolChainScope, ReadError};
use degenbot_db::DegenbotDb;
use degenbot_pathfinding::directions::resolve_directions as core_resolve_directions;
use degenbot_pathfinding::directions::CurrencyBridge as CoreCurrencyBridge;
use degenbot_pathfinding::directions::DirectionHop as CoreDirectionHop;
use degenbot_pathfinding::directions::DirectionToken as CoreDirectionToken;
use degenbot_pathfinding::graph::{
    OwnedPathFinder, PoolKind as CorePoolKind, SearchSpec, MAX_HOP_DEPTH,
};
use degenbot_pools::RegisteredPoolFamily;
use pyo3::exceptions::{PyKeyError, PyRuntimeError, PyStopAsyncIteration, PyValueError};
use pyo3::types::{PyDict, PyInt, PyList, PySet, PyTuple};
use std::collections::{HashMap, HashSet};
#[cfg(all(feature = "pathfinding", feature = "db"))]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The pool-family discriminant crossing the FFI.
///
/// This is the single source of truth for the numeric pool-kind
/// discriminants the pathfinding core uses. Python passes these values
/// through the seam — never bare integers — so a kind change is a compile
/// error on both sides, not a silently mistranslated constant.
#[pyclass(eq, hash, frozen, from_py_object, module = "degenbot._ffi")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolKind {
    V2,
    V3,
    V4,
}

impl PoolKind {
    /// The matching `degenbot_pathfinding` core discriminant.
    #[must_use]
    pub const fn to_core(self) -> CorePoolKind {
        match self {
            PoolKind::V2 => CorePoolKind::V2,
            PoolKind::V3 => CorePoolKind::V3,
            PoolKind::V4 => CorePoolKind::V4,
        }
    }

    /// Convert from the core discriminant.
    ///
    /// The core enum is `#[non_exhaustive]`, so this routes through its own
    /// `u8` discriminant (which the core defines exhaustively) rather than
    /// matching its variants directly. Returns `None` for a discriminant the
    /// binding does not know (a stale binding meeting a newer core); every
    /// caller must raise a loud Python exception in that case instead of
    /// silently mistranslating it to `V4`.
    #[must_use]
    pub const fn from_core(kind: CorePoolKind) -> Option<Self> {
        match kind.as_u8() {
            0 => Some(PoolKind::V2),
            1 => Some(PoolKind::V3),
            2 => Some(PoolKind::V4),
            _ => None,
        }
    }
}

/// Validate and return one typed Python [`PoolKind`] value.
///
/// # Errors
///
/// Returns `DegenbotValueError` when `kind` is not a supported `PoolKind`.
#[pyfunction]
pub fn classify_pool_kind<'py>(py: Python<'py>, kind: &Bound<'py, PyAny>) -> PyResult<PoolKind> {
    extract_pool_kind(py, kind)
}

/// The registration family a pathfinding discriminant names.
///
/// `PoolKind` is `#[non_exhaustive]`, so a discriminant this binding does not
/// know is a stale binding meeting a newer core: `None`, and the caller raises
/// loudly rather than guessing a family.
const fn registered_family(kind: CorePoolKind) -> Option<RegisteredPoolFamily> {
    match kind {
        CorePoolKind::V2 => Some(RegisteredPoolFamily::V2),
        CorePoolKind::V3 => Some(RegisteredPoolFamily::V3),
        CorePoolKind::V4 => Some(RegisteredPoolFamily::V4),
        _ => None,
    }
}

/// The canonical pool-family tags, in discriminant order — the internal kebab
/// vocabulary Python derives its family sets from.
///
/// One owner: `degenbot_pools::RegisteredPoolFamily::tag`. This seam exports
/// that spelling instead of Python re-declaring the set, so a Python reader of
/// an internal `family` string and a core consumer of the same string cannot
/// drift apart. The upper-case version labels the operator wire speaks are a
/// separate vocabulary, exported by [`pool_kind_labels`].
/// # Errors
///
/// `ValueError` for a core discriminant this binding cannot name a family for
/// (a stale binding meeting a newer core).
#[pyfunction]
#[pyo3(name = "pool_family_tags")]
pub fn pool_family_tags() -> PyResult<Vec<&'static str>> {
    CorePoolKind::ALL
        .iter()
        .map(|kind| {
            registered_family(*kind)
                .map(RegisteredPoolFamily::tag)
                .ok_or_else(|| {
                    PyValueError::new_err(format!(
                        "core pool kind {kind:?} has no registered family (stale binding)"
                    ))
                })
        })
        .collect()
}

/// The public version labels (`V2`/`V3`/`V4`), aligned index-for-index with
/// [`pool_family_tags`].
///
/// The operator wire's `family` vocabulary and the render seam's hop labels.
/// Deliberately separate from the internal kebab tag: the operator protocol is
/// versioned, so its spelling does not follow the core's internal casing.
/// Python pairs the two lists to mint its taxonomy (`PoolKind` members ↔
/// internal tags ↔ wire labels).
#[must_use]
#[pyfunction]
#[pyo3(name = "pool_kind_labels")]
pub fn pool_kind_labels() -> Vec<&'static str> {
    CorePoolKind::ALL
        .iter()
        .map(|kind| kind.version_label())
        .collect()
}

/// Resolve per-hop directions so the cycle closes — the typed-FFI seam over
/// `degenbot_pathfinding::directions::resolve_directions`.
///
/// Each hop is `(token0, token1, identity)`, where a token is the conceptual
/// `NativeToken` (its Python companion or the FFI handle) or an ERC-20
/// address string; a raw protocol sentinel is refused loudly (ADR-097 D1).
/// Raises the Python `DirectionResolutionError` on a mid-path mismatch or a
/// non-closing cycle (the fatal invariant). Returns `(zero_for_one, bridges)`:
/// one `zero_for_one` per hop in hop order, and one bridge spelling
/// (`"none"` / `"wrap"` / `"unwrap"`) per value-chain boundary in walk order
/// (`len(hops) + 1` — the seed side first, the capture side last).
///
/// # Errors
///
/// Raises `degenbot.exceptions.arbitrage.DirectionResolutionError` when the
/// core refuses the cycle, `ValueError` on a raw sentinel spelling.
#[pyfunction]
pub fn resolve_directions(
    py: Python<'_>,
    hops: Vec<(Bound<'_, PyAny>, Bound<'_, PyAny>, String)>,
    input_token: &Bound<'_, PyAny>,
    weth: &str,
) -> PyResult<(Vec<bool>, Vec<String>)> {
    let mut entries: Vec<(bool, String, bool, String, String)> = Vec::with_capacity(hops.len());
    for (token0, token1, identity) in hops {
        let (native0, spelling0) = direction_token_spelling(&token0)?;
        let (native1, spelling1) = direction_token_spelling(&token1)?;
        entries.push((native0, spelling0, native1, spelling1, identity));
    }
    let (input_native, input_spelling) = direction_token_spelling(input_token)?;
    let input = if input_native {
        CoreDirectionToken::Native
    } else {
        CoreDirectionToken::Erc20(&input_spelling)
    };
    let core_hops: Vec<CoreDirectionHop<'_>> = entries
        .iter()
        .map(
            |(native0, spelling0, native1, spelling1, identity)| CoreDirectionHop {
                token0: if *native0 {
                    CoreDirectionToken::Native
                } else {
                    CoreDirectionToken::Erc20(spelling0)
                },
                token1: if *native1 {
                    CoreDirectionToken::Native
                } else {
                    CoreDirectionToken::Erc20(spelling1)
                },
                identity,
            },
        )
        .collect();
    let resolved = core_resolve_directions(&core_hops, &input, weth)
        .map_err(|error| direction_resolution_error(py, error.to_string()))?;
    let bridges = resolved
        .bridges
        .iter()
        .map(|bridge| match bridge {
            CoreCurrencyBridge::None => "none".to_owned(),
            CoreCurrencyBridge::Wrap => "wrap".to_owned(),
            CoreCurrencyBridge::Unwrap => "unwrap".to_owned(),
        })
        .collect();
    Ok((resolved.zero_for_one, bridges))
}

/// The conceptual spelling of one direction token: the `NativeToken` (its
/// Python companion or the FFI handle), or an ERC-20 address string. A raw
/// protocol sentinel is refused loudly rather than resolved to the native
/// token (ADR-097 D1).
fn direction_token_spelling(item: &Bound<'_, PyAny>) -> PyResult<(bool, String)> {
    if item
        .extract::<PyRef<'_, crate::bot::token::PyNativeToken>>()
        .is_ok()
    {
        return Ok((true, String::new()));
    }
    if let Ok(handle) = item.getattr("_py_native") {
        if handle
            .extract::<PyRef<'_, crate::bot::token::PyNativeToken>>()
            .is_ok()
        {
            return Ok((true, String::new()));
        }
    }
    let text = item.extract::<String>().map_err(|_| {
        pyo3::exceptions::PyValueError::new_err(
            "resolve_directions: each token must be a NativeToken or an address string",
        )
    })?;
    let address = text.parse::<alloy::primitives::Address>().map_err(|err| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "resolve_directions: `{text}` is not an address: {err}"
        ))
    })?;
    if degenbot_db::is_protocol_native_sentinel(&address) {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "resolve_directions: `{text}` is a protocol native-asset sentinel, not a token \
contract address; name the native asset through NativeToken (Bot.get_native_token)"
        )));
    }
    Ok((false, text))
}

/// Build a `degenbot.exceptions.arbitrage.DirectionResolutionError(message=..)`.
pub(crate) fn direction_resolution_error(py: Python<'_>, message: String) -> PyErr {
    let exc_type = py
        .import("degenbot.exceptions.arbitrage")
        .and_then(|module| module.getattr("DirectionResolutionError"));
    match exc_type {
        Ok(exc_type) => {
            let kwargs = PyDict::new(py);
            // set_item on a fresh dict cannot fail with these key/value types.
            let _ = kwargs.set_item("message", message);
            match exc_type.call((), Some(&kwargs)) {
                Ok(exc) => PyErr::from_value(exc),
                Err(err) => err,
            }
        }
        // The exceptions module is always importable inside the package; an
        // import failure here means a broken install, so surface it directly.
        Err(err) => err,
    }
}

pub(crate) fn extract_pool_kind<'py>(
    py: Python<'py>,
    kind: &Bound<'py, PyAny>,
) -> PyResult<PoolKind> {
    if let Ok(kind) = kind.extract::<PoolKind>() {
        return Ok(kind);
    }
    let repr = kind.repr()?.to_string_lossy().into_owned();
    Err(degenbot_value_error(
        py,
        format!("Unsupported pool kind: {repr}"),
    )?)
}

/// Build a `degenbot.exceptions.base.DegenbotValueError(message=..)`.
fn degenbot_value_error(py: Python<'_>, message: String) -> PyResult<PyErr> {
    let exc_type = py
        .import("degenbot.exceptions.base")?
        .getattr("DegenbotValueError")?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("message", message)?;
    Ok(PyErr::from_value(exc_type.call((), Some(&kwargs))?))
}

/// Validate a sequence of typed Python [`PoolKind`] values and deduplicate it.
///
/// # Errors
///
/// Returns `PyValueError` when any value is not a supported `PoolKind`.
#[pyfunction]
#[expect(clippy::needless_pass_by_value)]
pub fn classify_pool_kinds<'py>(
    _py: Python<'py>,
    kinds: Vec<Bound<'py, PyAny>>,
) -> PyResult<HashSet<PoolKind>> {
    kinds
        .iter()
        .map(|kind| {
            kind.extract::<PoolKind>().map_err(|_| {
                let repr = kind.repr().map_or_else(
                    |_| "<unknown>".to_string(),
                    |value| value.to_string_lossy().into_owned(),
                );
                PyValueError::new_err(format!("Unsupported pool kind: {repr}"))
            })
        })
        .collect()
}

/// Validate and copy a Python per-depth filter of typed [`PoolKind`] sets.
///
/// The filter is a LIST of per-depth collections (a `set`/`list`/`tuple` of
/// `PoolKind`, or `None` for a depth that allows every family). A dict, a
/// string, and bytes are none of those at either level: they iterate to nothing,
/// so reading them would state "no filter" (outer) or "this depth allows
/// nothing" (inner) — a search pruned by a shape the caller never wrote.
///
/// # Errors
///
/// Returns `DegenbotValueError` when any declared type has no known pool
/// family, and `PyValueError` when either level is not one of the declared
/// shapes.
#[pyfunction]
pub fn convert_pool_type_filter(
    py: Python<'_>,
    pool_type_per_depth: Option<Bound<'_, PyAny>>,
) -> PyResult<Option<Vec<Option<HashSet<PoolKind>>>>> {
    let Some(value) = pool_type_per_depth else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let depths = value.cast::<PyList>().map_err(|_| {
        PyValueError::new_err(
            "`pool_type_per_depth` must be a list of per-depth pool-kind sets (a dict, a \
             string, and bytes iterate to nothing)",
        )
    })?;
    let mut out = Vec::with_capacity(depths.len());
    for (index, depth) in depths.iter().enumerate() {
        if depth.is_none() {
            out.push(None);
            continue;
        }
        let kinds: Vec<Bound<'_, PyAny>> = if let Ok(set) = depth.cast::<PySet>() {
            set.iter().collect()
        } else if let Ok(frozen) = depth.cast::<pyo3::types::PyFrozenSet>() {
            frozen.iter().collect()
        } else if let Ok(list) = depth.cast::<PyList>() {
            list.iter().collect()
        } else if let Ok(tuple) = depth.cast::<pyo3::types::PyTuple>() {
            tuple.iter().collect()
        } else {
            return Err(PyValueError::new_err(format!(
                "`pool_type_per_depth[{index}]` must be a set, list, or tuple of pool kinds \
                 (a dict, a string, and bytes iterate to nothing)"
            )));
        };
        let mut allowed = HashSet::with_capacity(kinds.len());
        for pool_kind in kinds {
            allowed.insert(classify_pool_kind(py, &pool_kind)?);
        }
        out.push(Some(allowed));
    }
    Ok(Some(out))
}

/// Assemble the traversal plan for a search request.
///
/// Returns one `(start_token_id, end_token_id, include_reverse, min_depth)`
/// entry per plan position, in product order with reverse pairs consolidated.
/// `filter_len` is the per-depth filter length (or `None`); when set it floors
/// the effective minimum depth at that length.
#[pyfunction]
#[must_use]
#[expect(clippy::needless_pass_by_value)]
pub fn prepare_traversal_plan(
    start_token_ids: Vec<u64>,
    end_token_ids: Vec<u64>,
    min_depth: usize,
    filter_len: Option<usize>,
) -> Vec<(u64, u64, bool, usize)> {
    degenbot_pathfinding::plan::prepare_traversal_plan(
        &start_token_ids,
        &end_token_ids,
        min_depth,
        filter_len,
    )
    .into_iter()
    .map(|traversal| {
        (
            traversal.start_token_id,
            traversal.end_token_id,
            traversal.include_reverse,
            traversal.min_depth,
        )
    })
    .collect()
}

/// Resolves typed `(pool_id, pool_kind)` hops into Python `PathStep` objects.
///
/// The graph edge already carries the authoritative family discriminant, so
/// the builder only resolves byte-stable pool identities and instantiates the
/// Python-owned step class.
///
/// Two construction paths: `build_path_graph` builds one from its own address
/// lookups (the graph value's step builder, so a path and its steps always
/// share one build call), and synthetic-map callers (probe/tests) build one
/// directly from hand-written `v2v3_addresses` / `v4_lookups`.
#[pyclass(module = "degenbot._ffi")]
pub struct PathStepBuilder {
    /// V2/V3 pool id → checksummed address.
    v2v3_addresses: HashMap<u64, String>,
    /// V4 namespaced pool id → `(manager_address, pool_hash)`.
    v4_lookups: HashMap<u64, (String, String)>,
    /// The Python `PathStep` class to instantiate.
    step_cls: Py<PyAny>,
}

#[pymethods]
impl PathStepBuilder {
    #[new]
    fn new(
        v2v3_addresses: HashMap<u64, String>,
        v4_lookups: HashMap<u64, (String, String)>,
        step_cls: Py<PyAny>,
    ) -> Self {
        Self {
            v2v3_addresses,
            v4_lookups,
            step_cls,
        }
    }

    /// Convert a raw `[(pool_id, pool_kind)]` path into `PathStep` objects.
    ///
    /// # Errors
    ///
    /// Returns `PyKeyError` when a hop's address is missing from the lookups.
    fn build(&self, py: Python<'_>, raw_path: Vec<(u64, PoolKind)>) -> PyResult<Vec<Py<PyAny>>> {
        let mut steps = Vec::with_capacity(raw_path.len());
        for (pool_id, kind) in raw_path {
            let is_v4 = kind == PoolKind::V4;
            let kind = kind.into_pyobject(py)?;
            if is_v4 {
                let (manager_address, pool_hash) =
                    self.v4_lookups.get(&pool_id).ok_or_else(|| {
                        PyKeyError::new_err(format!("no V4 lookup for pool id {pool_id}"))
                    })?;
                steps.push(
                    self.step_cls
                        .call1(py, (manager_address.clone(), kind, pool_hash.clone()))?,
                );
            } else {
                let address = self.v2v3_addresses.get(&pool_id).ok_or_else(|| {
                    PyKeyError::new_err(format!("no V2/V3 address for pool id {pool_id}"))
                })?;
                steps.push(
                    self.step_cls
                        .call1(py, (address.clone(), kind, py.None()))?,
                );
            }
        }
        Ok(steps)
    }
}

/// One typed `build_path_graph` result: the filtered flat edge list, the
/// address lookups, the candidate-token set, and the path-step builder,
/// carried as ONE value so they cannot drift apart.
///
/// The invariant this shape makes structural: the edge list and the step
/// builder always come from the same `build_path_graph` call. The builder
/// resolves each hop's pool id against the graph's address lookups, and
/// those mappings are only valid for the database read that produced the
/// edges — a builder from an earlier build paired with re-built edges (the
/// updater may have reassigned a pool id) resolves hops to stale addresses
/// or misses pools entirely. `build_path_graph` constructs the builder from
/// its own lookups, so Python cannot pair them across calls.
///
/// The containers are materialized once inside the build call, so every
/// getter is an O(1) handout: re-reading `edges` never re-converts the
/// ~100k-tuple list under the GIL.
#[cfg(all(feature = "pathfinding", feature = "db"))]
#[pyclass(module = "degenbot._ffi")]
pub struct PathGraph {
    /// The filtered edge list as flat
    /// `(token0_id, token1_id, pool_id, pool_kind)` tuples.
    edges: Py<PyList>,
    /// V2/V3 pool id → checksummed pool address.
    v2v3_addresses: Py<PyDict>,
    /// V4 namespaced pool id → `(checksummed manager address, pool hash)`.
    v4_lookups: Py<PyDict>,
    /// `pool_id` → family discriminant.
    pool_id_to_kind: Py<PyDict>,
    /// Candidate token ids (after the whitelist intersection).
    candidate_tokens: Py<PySet>,
    /// The step builder `build_path_graph` derived from the maps above;
    /// `None` only for probe-style calls that passed no `step_cls`.
    step_builder: Option<PathStepBuilder>,
}

#[pymethods]
impl PathGraph {
    // The getters hand out `Bound` clones (one refcount bump each): the crate
    // does not enable pyo3's `py-clone` feature, so `Py<T>::clone` is
    // unavailable, and a bound clone is equally O(1) on the attached thread
    // every getter runs on.

    /// The filtered flat edge list, ready for `find_paths_rust`.
    #[getter]
    fn edges<'py>(&self, py: Python<'py>) -> Bound<'py, PyList> {
        self.edges.bind(py).clone()
    }

    /// V2/V3 pool id → checksummed pool address.
    #[getter]
    fn v2v3_addresses<'py>(&self, py: Python<'py>) -> Bound<'py, PyDict> {
        self.v2v3_addresses.bind(py).clone()
    }

    /// V4 namespaced pool id → `(checksummed manager address, pool hash)`.
    #[getter]
    fn v4_lookups<'py>(&self, py: Python<'py>) -> Bound<'py, PyDict> {
        self.v4_lookups.bind(py).clone()
    }

    /// `pool_id` → family discriminant.
    #[getter]
    fn pool_id_to_kind<'py>(&self, py: Python<'py>) -> Bound<'py, PyDict> {
        self.pool_id_to_kind.bind(py).clone()
    }

    /// Candidate token ids (after the whitelist intersection).
    #[getter]
    fn candidate_tokens<'py>(&self, py: Python<'py>) -> Bound<'py, PySet> {
        self.candidate_tokens.bind(py).clone()
    }

    /// Build the `PathStep` objects for one raw DFS path.
    ///
    /// # Errors
    ///
    /// Returns `PyValueError` when the graph was built without a `step_cls`
    /// (probe-style `build_path_graph` calls read the maps only), and the
    /// builder's `PyKeyError` when a hop's pool id is missing from the
    /// graph's lookups — which, for edges and steps of one build call,
    /// means the path does not belong to this graph.
    fn build_steps(
        &self,
        py: Python<'_>,
        raw_path: Vec<(u64, PoolKind)>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let builder = self.step_builder.as_ref().ok_or_else(|| {
            PyValueError::new_err(
                "this graph was built without step_cls; pass step_cls to \
                 build_path_graph to build steps",
            )
        })?;
        builder.build(py, raw_path)
    }
}

/// Project a caller-supplied hop bound onto the core's depth domain.
///
/// `None` is the sole unlimited representation: the core carries a bound as a
/// hop count in `0..=MAX_HOP_DEPTH` (the width its remaining-budget arithmetic
/// works in), so every other spelling is refused here — before a graph is
/// built — instead of being reinterpreted inside the walk.
///
/// The bound arrives as a `PyInt` rather than a fixed-width integer because
/// Python integers are arbitrary precision: keeping the range check here makes
/// a value far past the ceiling the same deliberate error as one just past it,
/// instead of an overflow raised inside the extractor. A non-integer bound is
/// still refused by the extractor itself, as a `TypeError`.
fn project_max_depth(raw: Option<Bound<'_, PyInt>>) -> PyResult<Option<u32>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    value.extract::<u32>().map(Some).map_err(|_| {
        PyValueError::new_err(format!(
            "max_depth must be None (unlimited) or a hop count in 0..={MAX_HOP_DEPTH}; got {value}"
        ))
    })
}

/// Find arbitrage paths (cycles) through a liquidity-pool graph.
///
/// The Rust-backed DFS over the flat edge list. Returns a **lazy iterator** —
/// paths are yielded one at a time,
/// so memory usage is bounded even for graphs that produce millions of paths.
///
/// Args:
///     edges: A list of ``(token0_id, token1_id, pool_id, pool_kind)`` tuples,
///         where ``pool_kind`` is a typed [`PoolKind`].
///     start_token_id: The token ID where the search begins.
///     end_token_id: The token ID the path must return to.
///     min_depth: Minimum number of hops in a completed path.
///     max_depth: Maximum number of hops, or ``None`` for no limit (the only
///         unlimited spelling). A bound outside ``0..=4294967295`` — negative
///         bounds included — is refused before any graph is built.
///     include_reverse: If ``True``, yield each found path again reversed.
///     pool_type_per_depth: Optional per-depth allowed pool kinds. A list where
///         each element is ``None`` (all kinds allowed) or a set of
///         [`PoolKind`] values. Implicitly caps ``max_depth`` at its length.
///
/// Returns:
///     A ``PathIterator`` — iterate it (``for path in iter: ...``) to lazily
///     yield paths, each a list of ``(pool_id, pool_kind)`` tuples.
///
/// # Errors
///
/// Returns `PyValueError` when `max_depth` is negative or wider than
/// `MAX_HOP_DEPTH`. `None` (unlimited) and `0` are both accepted; `0` admits no
/// completed path.
#[expect(clippy::implicit_hasher)]
#[pyfunction]
#[pyo3(signature = (
    edges,
    start_token_id,
    end_token_id,
    min_depth,
    max_depth,
    include_reverse,
    pool_type_per_depth=None,
))]
pub fn find_paths_rust(
    edges: Vec<(u64, u64, u64, PoolKind)>,
    start_token_id: u64,
    end_token_id: u64,
    min_depth: usize,
    max_depth: Option<Bound<'_, PyInt>>,
    include_reverse: bool,
    pool_type_per_depth: Option<Vec<Option<HashSet<PoolKind>>>>,
) -> PyResult<PathIterator> {
    let max_depth = project_max_depth(max_depth)?;
    Ok(PathIterator {
        finder: build_owned_finder(
            edges,
            start_token_id,
            end_token_id,
            min_depth,
            max_depth,
            include_reverse,
            pool_type_per_depth,
        ),
        buffer: Vec::new(),
        batch_lens: Vec::new(),
        pool_keys: Vec::new(),
    })
}

/// Create a batched **async** iterator over the lazy arbitrage DFS.
///
/// The async twin of [`find_paths_rust`]: it builds the same owning lazy DFS
/// but returns a [`PathBatchIterator`] whose `__anext__` yields up to
/// `batch_size` paths per call on the shared tokio runtime. Python's
/// `find_paths_async` drives it with `async for`, so the event loop is
/// suspended on a Rust future — no Python worker thread, queue, or stop flag.
///
/// Args:
///     edges: Same flat `(token0_id, token1_id, pool_id, pool_kind)` list as
///         [`find_paths_rust`].
///     start_token_id: The token ID where the search begins.
///     end_token_id: The token ID the path must return to.
///     min_depth: Minimum number of hops in a completed path.
///     max_depth: Maximum number of hops, or `None` for no limit (the only
///         unlimited spelling). A bound outside `0..=4294967295` — negative
///         bounds included — is refused before any graph is built.
///     include_reverse: If `True`, yield each found path again reversed.
///     pool_type_per_depth: Optional per-depth allowed pool kinds.
///     batch_size: Maximum number of paths per `__anext__` batch
///         (positive-clamped to `>= 1`).
///
/// Returns:
///     A `PathBatchIterator` — `async for batch in iter:` yields
///     `list[list[tuple[int, int]]]`; exhaustion raises
///     `StopAsyncIteration`. Dropping the iterator cancels a mid-search DFS.
///
/// # Errors
///
/// Returns `PyValueError` when `max_depth` is negative or wider than
/// `MAX_HOP_DEPTH`, through the projection [`find_paths_rust`] applies.
#[expect(clippy::implicit_hasher)]
#[expect(clippy::too_many_arguments)] // one parameter per caller-supplied pathfinding input
#[pyfunction]
#[pyo3(signature = (
    edges,
    start_token_id,
    end_token_id,
    min_depth,
    max_depth,
    include_reverse,
    pool_type_per_depth=None,
    batch_size=1000,
))]
pub fn find_paths_async_rust(
    edges: Vec<(u64, u64, u64, PoolKind)>,
    start_token_id: u64,
    end_token_id: u64,
    min_depth: usize,
    max_depth: Option<Bound<'_, PyInt>>,
    include_reverse: bool,
    pool_type_per_depth: Option<Vec<Option<HashSet<PoolKind>>>>,
    batch_size: usize,
) -> PyResult<PathBatchIterator> {
    let max_depth = project_max_depth(max_depth)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let finder = build_owned_finder(
        edges,
        start_token_id,
        end_token_id,
        min_depth,
        max_depth,
        include_reverse,
        pool_type_per_depth,
    )
    .with_cancel(Arc::clone(&cancel));
    Ok(PathBatchIterator::new(finder, cancel, batch_size))
}

/// Parse the flat int tuples + optional per-depth kind filter, build the
/// pruned `PathGraph`, and return the owning lazy DFS.
///
/// Shared by the sync [`find_paths_rust`] and async [`find_paths_async_rust`]
/// seams so both validate their arguments identically.
fn build_owned_finder(
    edges: Vec<(u64, u64, u64, PoolKind)>,
    start_token_id: u64,
    end_token_id: u64,
    min_depth: usize,
    max_depth: Option<u32>,
    include_reverse: bool,
    pool_type_per_depth: Option<Vec<Option<HashSet<PoolKind>>>>,
) -> OwnedPathFinder {
    let rust_edges: Vec<(u64, u64, u64, CorePoolKind)> = edges
        .into_iter()
        .map(|(t0, t1, pid, kind)| (t0, t1, pid, kind.to_core()))
        .collect();

    let rust_filter: Option<Vec<Option<Vec<CorePoolKind>>>> = pool_type_per_depth.map(|raw| {
        raw.into_iter()
            .map(|allowed| allowed.map(|kinds| kinds.into_iter().map(PoolKind::to_core).collect()))
            .collect()
    });

    // The graph is pruned and node-valid-depths are computed inside
    // OwnedPathFinder::new.
    let mut graph = degenbot_pathfinding::graph::PathGraph::from_edges(rust_edges);
    graph.prune_dead_ends();

    OwnedPathFinder::new(
        graph,
        SearchSpec::new(
            start_token_id,
            end_token_id,
            min_depth,
            max_depth,
            include_reverse,
            rust_filter,
        ),
    )
}

/// Build the pathfinding edge list + address lookups via the Rust DB core
///
/// Choreographs ONE typed graph read — `PoolChainReadSession::path_graph`
/// answers the candidate-token set (`degree` ≥ 2 for a token to anchor a
/// cycle) and the bulk edge + address list from the session's one transaction,
/// so a candidate filter cannot be applied to edges read at another instant —
/// then the candidate-token edge filter. The filtered edge list is ready to
/// pass to `find_paths_rust`; the typed edge families and address maps
/// reconstruct `PathStep`s through `PathStepBuilder`.
///
/// Args:
///     database_path: The SQLite file path (resolved by the Python caller
///         from `db._engine.url.database`).
///     chain_id: The chain ID to restrict pool + token queries.
///     pool_kinds: A set of `pool_kind` ints (`0` = V2, `1` = V3, `2` = V4).
///         Mirrors the `pool_types` input mapped via `_pool_kind_for_type`.
///     allowed_intermediate_token_ids: Optional set of token IDs; when set,
///         the candidate-token set is intersected with it before edge
///         filtering (mirrors Python's `allowed_token_ids` whitelist).
///
/// Returns:
///     A `PathGraph` — one value carrying the filtered edge list, the address
///     lookups, the candidate-token set, and (when `step_cls` is given) the
///     step builder resolved from those same lookups:
///     - ``edges``: ``list[(token0_id, token1_id, pool_id, pool_kind)]``
///       for `find_paths_rust`, with typed `PoolKind` values.
///     - ``v2v3_addresses``: ``{pool_id: checksum_address_str}``.
///     - ``v4_lookups``: ``{pool_id: (manager_address_str, pool_hash_hex)}``.
///     - ``pool_id_to_kind``: ``{pool_id: pool_kind}``.
///     - ``candidate_tokens``: ``set[int]`` of candidate token IDs (after the
///       whitelist intersection) for caller diagnostics.
///     The step builder is only present when the call carried `step_cls`;
///     `PathGraph.build_steps` raises a loud `ValueError` otherwise, so a
///     probe-style call cannot be mistaken for a step-producing one.
///
/// # Errors
///
/// Returns `PyValueError` if the DB cannot be opened or the bulk read fails
/// (mirrors `db_err_to_py`'s `ValueError` mapping for the snapshot seam).
#[cfg(all(feature = "pathfinding", feature = "db"))]
#[pyfunction]
#[expect(clippy::implicit_hasher, clippy::needless_pass_by_value)]
#[pyo3(signature = (database_path, chain_id, pool_kinds, allowed_intermediate_token_ids=None, step_cls=None))]
pub fn build_path_graph(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    pool_kinds: HashSet<PoolKind>,
    allowed_intermediate_token_ids: Option<HashSet<u64>>,
    step_cls: Option<Py<PyAny>>,
) -> PyResult<PathGraph> {
    let kinds: Vec<CorePoolKind> = pool_kinds.into_iter().map(PoolKind::to_core).collect();

    let (edges, v2v3_addresses, v4_lookups, pool_id_to_kind, candidate_tokens) = py
        .detach(|| -> Result<_, ReadError> {
            fetch_graph_data(
                Path::new(database_path),
                chain_id,
                &kinds,
                allowed_intermediate_token_ids.as_ref(),
            )
        })
        .map_err(|e| PyValueError::new_err(e.to_string()))?;

    // The step builder is constructed from the SAME checksummed lookups the
    // edge list indexes into — the same-build-call invariant is structural:
    // Python cannot obtain a builder whose maps did not come from this graph
    // (`PathStepBuilder`'s own constructor is the synthetic-map probe path).
    let step_builder =
        step_cls.map(|cls| PathStepBuilder::new(v2v3_addresses.clone(), v4_lookups.clone(), cls));

    build_graph_value(
        py,
        &edges,
        &v2v3_addresses,
        &v4_lookups,
        &pool_id_to_kind,
        &candidate_tokens,
        step_builder,
    )
}

/// The Rust-side result of `fetch_graph_data`: the filtered edge list + the
/// three address/kind maps + the candidate-token set, ready for
/// `build_graph_value` to materialize into the `PathGraph` value.
///
/// The address maps hold PRE-COMPUTED checksum strings (not `Address`) so
/// `build_graph_value` does no keccak/EIP-55 work under the GIL — the
/// `to_checksum(None)` calls run inside the `py.detach` span in
/// `build_path_graph`: a keccak loop over tens of thousands of V2/V3
/// addresses under the GIL holds it for ~24 s, starving every tokio worker
/// that needs `PyGILState_Ensure` and triggering the dispatch circular
/// deadlock during the rolling-start `build_paths` overlap.
//
// The maps are STD collections, not the core's `hashbrown` maps: PyO3 (without
// its `hashbrown` feature) extracts dict arguments into `std::collections`
// only, so `PathStepBuilder`'s Python-facing constructor is std-shaped, and
// this projection converts once so the whole seam tail is uniform.
#[cfg(all(feature = "pathfinding", feature = "db"))]
type GraphBuildResult = (
    Vec<(u64, u64, u64, PoolKind)>,
    HashMap<u64, String>,
    HashMap<u64, (String, String)>,
    HashMap<u64, CorePoolKind>,
    HashSet<u64>,
);

/// Run the typed graph read + candidate-token edge filter inside the
/// GIL-released span.
///
/// The database is the Python caller's own file, read through the explicitly
/// named unobserved chain session: `build_path_graph` receives a path and no
/// node, so it holds no chain evidence to observe with, and the session reports
/// none rather than fabricating a head. The session closes before the checksum
/// projection below, so no session is alive while the GIL-released span does its
/// keccak work.
#[cfg(all(feature = "pathfinding", feature = "db"))]
fn fetch_graph_data(
    database_path: &Path,
    chain_id: i64,
    kinds: &[CorePoolKind],
    allowed_intermediate_token_ids: Option<&HashSet<u64>>,
) -> Result<GraphBuildResult, ReadError> {
    let (db, _state) = DegenbotDb::open(database_path)?;
    let scope = PoolChainScope::chain(database_path, chain_id)?;
    // Candidate tokens: those appearing in ≥ `degree` pools across the
    // requested kinds. `degree=2` because a cycle needs at least two pools,
    // and the door answers it from the SAME transaction as the edge list below.
    let graph = db.read_pool_chain(&scope, |session| session.path_graph(kinds, 2))?;
    let mut candidate_tokens: HashSet<u64> = graph.candidate_tokens().iter().copied().collect();
    if let Some(allowed) = allowed_intermediate_token_ids {
        candidate_tokens.retain(|t| allowed.contains(t));
    }

    // ALL chain-filtered edges; the candidate-token filter is applied below.
    let data = graph.data().clone();

    // Filter edges to those where BOTH tokens are candidate tokens. An unknown
    // core discriminant is a stale-binding/newer-core mismatch: refuse it
    // (the caller's DbError -> PyValueError mapping surfaces it to Python)
    // instead of silently mistranslating it to V4.
    let mut edges: Vec<(u64, u64, u64, PoolKind)> = Vec::with_capacity(data.edges.len());
    for (t0, t1, pid, kind) in data.edges {
        if !(candidate_tokens.contains(&t0) && candidate_tokens.contains(&t1)) {
            continue;
        }
        let discriminant = kind.as_u8();
        let Some(kind) = PoolKind::from_core(kind) else {
            return Err(degenbot_db::DbError::Decode(format!(
                "unknown core pool-kind discriminant {discriminant} crossing the FFI (pool id {pid})"
            ))
            .into());
        };
        edges.push((t0, t1, pid, kind));
    }

    // Pre-compute EIP-55 checksum strings for every V2/V3 pool address +
    // every V4 manager address inside this GIL-released span: per-pool
    // `to_checksum` under the GIL held it for ~24 s (see `GraphBuildResult`).
    let v2v3_checksums: HashMap<u64, String> = data
        .v2v3_addresses
        .iter()
        .map(|(pid, addr)| (*pid, addr.to_checksum(None)))
        .collect();
    let v4_checksums: HashMap<u64, (String, String)> = data
        .v4_lookups
        .iter()
        .map(|(pid, (mgr, hash))| (*pid, (mgr.to_checksum(None), hash.clone())))
        .collect();

    Ok((
        edges,
        v2v3_checksums,
        v4_checksums,
        data.pool_id_to_kind.into_iter().collect(),
        candidate_tokens,
    ))
}

/// Materialize the Python containers of one `PathGraph` value — the address
/// maps use checksum strings (the `Address` ↔ Python str boundary the
/// snapshot seam already uses). Runs under the GIL once per build; the
/// keccak/EIP-55 work already happened inside the `py.detach` span.
#[cfg(all(feature = "pathfinding", feature = "db"))]
fn build_graph_value(
    py: Python<'_>,
    edges: &[(u64, u64, u64, PoolKind)],
    v2v3_addresses: &HashMap<u64, String>,
    v4_lookups: &HashMap<u64, (String, String)>,
    pool_id_to_kind: &HashMap<u64, CorePoolKind>,
    candidate_tokens: &HashSet<u64>,
    step_builder: Option<PathStepBuilder>,
) -> PyResult<PathGraph> {
    let edges_vec: Vec<(u64, u64, u64, PoolKind)> = edges.to_vec();
    let edges_list = PyList::new(py, edges_vec)?;

    let v2v3 = PyDict::new(py);
    for (pid, addr) in v2v3_addresses {
        v2v3.set_item(pid, addr.as_str())?;
    }

    let v4 = PyDict::new(py);
    for (pid, (mgr, hash)) in v4_lookups {
        v4.set_item(pid, (mgr.as_str(), hash.as_str()))?;
    }

    let kind_map = PyDict::new(py);
    for (pid, kind) in pool_id_to_kind {
        let pool_kind = PoolKind::from_core(*kind).ok_or_else(|| {
            PyValueError::new_err(format!(
                "unknown core pool-kind discriminant {} crossing the FFI (pool id {pid})",
                kind.as_u8()
            ))
        })?;
        kind_map.set_item(pid, pool_kind)?;
    }

    let cand = PySet::empty(py)?;
    for t in candidate_tokens {
        cand.add(t)?;
    }

    Ok(PathGraph {
        edges: edges_list.unbind(),
        v2v3_addresses: v2v3.unbind(),
        v4_lookups: v4.unbind(),
        pool_id_to_kind: kind_map.unbind(),
        candidate_tokens: cand.unbind(),
        step_builder,
    })
}

/// A lazy Python iterator over arbitrage paths.
///
/// Yields ``list[tuple[int, int]]`` — each path is a list of
/// ``(pool_id, pool_kind_u8)`` tuples. The DFS runs incrementally: each call
/// to ``__next__`` advances the search until a complete path is found.
///
/// To amortize the per-path FFI cost, the iterator internally buffers up to
/// [`BATCH_SIZE`] paths per GIL-released span (the DFS advances while the
/// GIL is released, so other Python threads may run between batches). Paths
/// are held as **flat compact pool indices** (not `EdgeKey`s) in a single
/// growable buffer — this avoids the per-path `Vec<EdgeKey>` allocation
/// (~96k small allocs for a typical search) and only converts indices →
/// `(pool_id, kind_u8)` lazily when building each Python list.
#[pyclass(module = "degenbot._ffi")]
pub struct PathIterator {
    finder: OwnedPathFinder,
    /// Flat pool-index buffer for the current batch. Consume from the back:
    /// the last `len` indices form the current path (length in
    /// `batch_lens`), then the buffer is truncated by `len`.
    buffer: Vec<u32>,
    /// Path lengths within `buffer`, in insert order; the back entry is the
    /// next path to serve.
    batch_lens: Vec<usize>,
    /// Lazily built, per-pool `(pool_id, kind_u8)` tuples. Tuples are
    /// immutable, so sharing one object across every path that traverses the
    /// pool is semantics-preserving and turns the per-hop conversion from a
    /// fresh tuple allocation into a reference bump.
    pool_keys: Vec<Option<Py<PyTuple>>>,
}

/// Number of paths to fetch per GIL-released span. Tuned so a batch is large
/// enough to amortize the GIL release (~µs) yet small enough to bound memory
/// (`BATCH_SIZE` paths × max-depth × 4 B ≈ 100 KB per batch) and give other
/// threads periodic slices.
const BATCH_SIZE: usize = 8192;

#[pymethods]
impl PathIterator {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyList>>> {
        if self.batch_lens.is_empty() {
            // Refill the flat buffer in one GIL-released span — the DFS
            // advances (appending compact pool indices, no per-path Vec
            // allocation) while other Python threads may run.
            let finder = &mut self.finder;
            let buffer = &mut self.buffer;
            let batch_lens = &mut self.batch_lens;
            py.detach(|| {
                buffer.clear();
                batch_lens.clear();
                while batch_lens.len() < BATCH_SIZE {
                    match finder.next_path_indices_into(buffer) {
                        Some(len) => batch_lens.push(len),
                        None => break,
                    }
                }
            });
        }

        // Serve one path from the back of the flat buffer.
        let Some(len) = self.batch_lens.pop() else {
            return Ok(None);
        };
        let start = self.buffer.len() - len;
        let list = PyList::empty(py);
        for i in start..self.buffer.len() {
            let idx = self.buffer[i];
            if (idx as usize) >= self.pool_keys.len() || self.pool_keys[idx as usize].is_none() {
                self.materialize_pool_key(py, idx)?;
            }
            let key = materialized_pool_key(&self.pool_keys, idx)?;
            list.append(key.bind(py))?;
        }
        self.buffer.truncate(start);
        Ok(Some(list))
    }
}

impl PathIterator {
    /// Materialize the cached tuple for `idx`, filling any gap below it.
    /// Amortized: only pools that appear on yielded paths cost a tuple.
    fn materialize_pool_key(&mut self, py: Python<'_>, idx: u32) -> PyResult<()> {
        materialize_pool_keys(&self.finder, py, &mut self.pool_keys, idx)
    }
}

/// The materialized tuple for `idx`: after `materialize_pool_keys` succeeds
/// every slot up to `idx` is filled, so a missing slot is an internal
/// invariant violation — raise rather than silently dropping the hop.
fn materialized_pool_key<'a>(
    slots: &'a [Option<Py<PyTuple>>],
    idx: u32,
) -> PyResult<&'a Py<PyTuple>> {
    slots
        .get(idx as usize)
        .and_then(Option::as_ref)
        .ok_or_else(|| {
            PyRuntimeError::new_err(format!(
                "pathfinding iterator: pool key {idx} was not materialized"
            ))
        })
}

/// Fill the shared per-pool tuple cache up to `idx`: only pools that appear
/// on yielded paths ever allocate their tuple.
fn materialize_pool_keys(
    finder: &OwnedPathFinder,
    py: Python<'_>,
    cache: &mut Vec<Option<Py<PyTuple>>>,
    idx: u32,
) -> PyResult<()> {
    let new_len = (idx as usize) + 1;
    cache.resize_with(new_len, || None);
    for (i, slot) in cache.iter_mut().enumerate() {
        if slot.is_none() {
            let pool_idx = u32::try_from(i).map_err(|_| {
                PyValueError::new_err(format!(
                    "pathfinding iterator: pool index {i} exceeds the u32 index domain"
                ))
            })?;
            let (pool_id, pool_kind) = finder.pool_edge_key(pool_idx);
            let pool_kind = PoolKind::from_core(pool_kind).ok_or_else(|| {
                PyValueError::new_err(format!(
                    "unknown core pool-kind discriminant {} crossing the FFI (pool id {pool_id})",
                    pool_kind.as_u8()
                ))
            })?;
            let tuple = PyTuple::new(
                py,
                [
                    pool_id.into_pyobject(py)?.into_any(),
                    pool_kind.into_pyobject(py)?.into_any(),
                ],
            )?;
            *slot = Some(tuple.unbind());
        }
    }
    Ok(())
}

/// Mutable state carried across `__anext__` calls.
struct AsyncPathState {
    finder: OwnedPathFinder,
    /// Flat pool-index buffer for the current batch. Consume from the back:
    /// the last `len` indices form one path (length in `batch_lens`), then the
    /// buffer is truncated by `len` (mirrors `PathIterator`).
    buffer: Vec<u32>,
    /// Path lengths within `buffer`, in insert order.
    batch_lens: Vec<usize>,
    /// Lazily built shared `(pool_id, kind_u8)` tuples (see `PathIterator`).
    pool_keys: Vec<Option<Py<PyTuple>>>,
}

/// A batched **async** iterator over the lazy DFS.
///
/// `__anext__` returns `list[list[tuple[int, int]]]`: up to `batch_size`
/// paths per call, computed on the shared tokio runtime with the GIL released
/// (the DFS refill runs in the pyo3-async future body, which is polled without
/// the GIL; only the Python list construction re-acquires it). Exhaustion
/// raises `StopAsyncIteration`.
///
/// The mutable search state lives behind an `Arc<Mutex<Option<..>>>` and is
/// taken for the duration of one `__anext__` (mirroring the subscription
/// receiver take/put-back), so a single shared iterator survives across awaits.
/// Dropping the Python object sets the cooperative `cancel` flag: a consumer
/// that abandons the sweep (`aclose()` / GC) stops a mid-grind DFS at its next
/// loop iteration instead of pinning a tokio worker until the search ends.
#[pyclass(name = "PathBatchIterator", module = "degenbot._ffi")]
pub struct PathBatchIterator {
    state: Arc<parking_lot::Mutex<Option<AsyncPathState>>>,
    cancel: Arc<AtomicBool>,
    batch_size: usize,
}

impl PathBatchIterator {
    fn new(finder: OwnedPathFinder, cancel: Arc<AtomicBool>, batch_size: usize) -> Self {
        Self {
            state: Arc::new(parking_lot::Mutex::new(Some(AsyncPathState {
                finder,
                buffer: Vec::new(),
                batch_lens: Vec::new(),
                pool_keys: Vec::new(),
            }))),
            cancel,
            batch_size: batch_size.max(1),
        }
    }
}

impl Drop for PathBatchIterator {
    fn drop(&mut self) {
        // Cooperative cancel: the in-flight `__anext__` future checks this
        // between DFS advances, so a mid-search abandonment releases the Rust
        // iterator promptly instead of grinding out the remaining batches.
        self.cancel.store(true, Ordering::Release);
    }
}

#[pymethods]
impl PathBatchIterator {
    /// Return self as the async iterator.
    #[expect(clippy::missing_const_for_fn)]
    fn __aiter__(slf: PyClassGuard<'_, Self>) -> PyClassGuard<'_, Self> {
        slf
    }

    /// Await the next batch of paths (`list[list[tuple[int, int]]]`).
    ///
    /// Raises `StopAsyncIteration` when the DFS is exhausted (or after the
    /// owning iterator was dropped/cancelled). A producer failure raises here
    /// at the consumer.
    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = Arc::clone(&self.state);
        let batch_size = self.batch_size;

        crate::ambient_runtime::future_into_py(py, async move {
            let taken = state
                .lock()
                .take()
                .ok_or_else(|| PyStopAsyncIteration::new_err("pathfinding iterator exhausted"))?;
            let mut guard = PutBackState {
                state: Arc::clone(&state),
                taken: Some(taken),
            };
            let taken = guard.taken.as_mut().ok_or_else(|| {
                PyRuntimeError::new_err("pathfinding iterator state vanished during __anext__")
            })?;

            // Refill the shared flat buffer only when it is drained, using the
            // SAME chunk size as the sync `PathIterator`. Both serve paths from
            // the back of the buffer, so the async stream reproduces the sync
            // stream's order exactly; a delivery batch is just the next
            // `batch_size` pops.
            if taken.batch_lens.is_empty() {
                let finder = &mut taken.finder;
                let buffer = &mut taken.buffer;
                let batch_lens = &mut taken.batch_lens;
                buffer.clear();
                batch_lens.clear();
                while batch_lens.len() < BATCH_SIZE {
                    match finder.next_path_indices_into(buffer) {
                        Some(len) => batch_lens.push(len),
                        None => break,
                    }
                }
            }

            if taken.batch_lens.is_empty() {
                // Exhausted (or cancelled): drop the finder, never put it back.
                guard.taken = None;
                return Err(PyStopAsyncIteration::new_err(
                    "pathfinding iterator exhausted",
                ));
            }

            // Tuples are immutable, so sharing one per pool is
            // semantics-preserving.
            let finder = &taken.finder;
            let buffer = &mut taken.buffer;
            let batch_lens = &mut taken.batch_lens;
            let take = batch_size.min(batch_lens.len());
            let batch = Python::attach(|py| -> PyResult<Py<PyList>> {
                let out = PyList::empty(py);
                for _ in 0..take {
                    let Some(len) = batch_lens.pop() else {
                        break;
                    };
                    let start = buffer.len() - len;
                    let path = PyList::empty(py);
                    for &idx in &buffer[start..] {
                        if (idx as usize) >= taken.pool_keys.len()
                            || taken.pool_keys[idx as usize].is_none()
                        {
                            materialize_pool_keys(finder, py, &mut taken.pool_keys, idx)?;
                        }
                        let key = materialized_pool_key(&taken.pool_keys, idx)?;
                        path.append(key.bind(py))?;
                    }
                    buffer.truncate(start);
                    out.append(path)?;
                }
                Ok(out.unbind())
            })?;

            let restored = guard.taken.take().ok_or_else(|| {
                PyRuntimeError::new_err("pathfinding iterator state vanished during __anext__")
            })?;
            *state.lock() = Some(restored);
            Ok(batch)
        })
    }
}

/// Restores a taken search state when an `__anext__` future is dropped (a
/// Python task cancellation) or returns early on an error. An exhausted search
/// clears `taken` first so the empty slot means exhausted, not abandoned.
struct PutBackState {
    state: Arc<parking_lot::Mutex<Option<AsyncPathState>>>,
    taken: Option<AsyncPathState>,
}

impl Drop for PutBackState {
    fn drop(&mut self) {
        if let Some(taken) = self.taken.take() {
            *self.state.lock() = Some(taken);
        }
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "test assertions fail loudly")]
mod tests {
    use super::*;
    use degenbot_pathfinding::graph::PathGraph;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// An unmaterialized pool-key slot must raise rather than skip the hop
    /// and yield a truncated arbitrage path.
    #[test]
    fn an_unmaterialized_pool_key_is_an_error_not_a_skipped_hop() {
        Python::attach(|_py| {
            let none_slot = materialized_pool_key(&[None], 0)
                .expect_err("a None slot after materialization is an invariant violation");
            assert!(none_slot.to_string().contains("pool key 0"));
            let out_of_bounds = materialized_pool_key(&[], 3)
                .expect_err("an absent slot is an invariant violation");
            assert!(out_of_bounds.to_string().contains("pool key 3"));
        });
    }

    /// A cancelled or failed `__anext__` must restore the taken search state,
    /// so the next call continues the search instead of reporting exhaustion.
    #[test]
    fn a_dropped_async_next_restores_the_search_state() {
        let graph = PathGraph::from_edges(vec![(1u64, 2u64, 100u64, CorePoolKind::V2)]);
        let finder = OwnedPathFinder::new(graph, SearchSpec::new(1, 1, 2, Some(2), false, None));
        let state = Arc::new(parking_lot::Mutex::new(Some(AsyncPathState {
            finder,
            buffer: Vec::new(),
            batch_lens: Vec::new(),
            pool_keys: Vec::new(),
        })));
        let guard = PutBackState {
            state: Arc::clone(&state),
            taken: state.lock().take(),
        };
        assert!(state.lock().is_none(), "the search is in flight");
        drop(guard);
        assert!(
            state.lock().is_some(),
            "dropping the in-flight future restores the search state"
        );
    }

    /// Dropping the async iterator must set its cooperative cancel flag so an
    /// in-flight `__anext__` DFS can stop at its next advance.
    #[test]
    fn drop_sets_cancel_flag() {
        let graph = PathGraph::from_edges(vec![
            (1u64, 2u64, 100u64, CorePoolKind::V2),
            (2u64, 1u64, 200u64, CorePoolKind::V2),
        ]);
        let cancel = Arc::new(AtomicBool::new(false));
        let finder = OwnedPathFinder::new(graph, SearchSpec::new(1, 1, 2, Some(2), false, None))
            .with_cancel(Arc::clone(&cancel));
        let iterator = PathBatchIterator::new(finder, Arc::clone(&cancel), 4);
        assert!(!cancel.load(Ordering::Acquire));
        drop(iterator);
        assert!(
            cancel.load(Ordering::Acquire),
            "dropping the iterator must set the cancel flag"
        );
    }

    /// The per-depth filter is a LIST of per-depth pool-kind collections. A
    /// dict, a string and empty bytes iterate to nothing at either level, so an
    /// arbitrary iterable read malformed input as "no filter at all" (outer) or
    /// as "this depth allows nothing" (inner) — a search pruned by a shape the
    /// caller never stated.
    #[test]
    fn the_per_depth_filter_refuses_non_list_shapes() {
        Python::attach(|py| {
            let v2 = pyo3::types::PySet::new(py, [PoolKind::V2]).expect("set");
            let depths = PyList::new(py, [&v2]).expect("list");
            let parsed = convert_pool_type_filter(py, Some(depths.into_any()))
                .expect("a per-depth set parses");
            assert_eq!(
                parsed,
                Some(vec![Some(std::iter::once(PoolKind::V2).collect())])
            );

            let none = PyList::new(py, [py.None()]).expect("list");
            assert_eq!(
                convert_pool_type_filter(py, Some(none.into_any())).expect("an unrestricted depth"),
                Some(vec![None])
            );

            for not_a_list in [
                pyo3::types::PyDict::new(py).into_any(),
                pyo3::types::PyString::new(py, "").into_any(),
                pyo3::types::PyBytes::new(py, &[]).into_any(),
            ] {
                let err = convert_pool_type_filter(py, Some(not_a_list))
                    .expect_err("the outer level is a list");
                assert!(err.to_string().contains("must be a list"), "{err}");
            }

            for not_a_collection in [
                pyo3::types::PyDict::new(py).into_any(),
                pyo3::types::PyString::new(py, "").into_any(),
                pyo3::types::PyBytes::new(py, &[]).into_any(),
            ] {
                let depths = PyList::new(py, [&not_a_collection]).expect("list");
                let err = convert_pool_type_filter(py, Some(depths.into_any()))
                    .expect_err("a depth names a collection of kinds");
                assert!(err.to_string().contains("must be a set"), "{err}");
            }

            assert_eq!(convert_pool_type_filter(py, None).expect("absent"), None);
        });
    }
}
