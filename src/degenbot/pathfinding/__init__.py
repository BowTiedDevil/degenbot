"""Pathfinding utilities for discovering arbitrage routes.

Barrier module (ADR-013: the Pydantic barrier): bridges the Rust
``build_path_graph`` / ``find_paths_rust`` seams from ``_ffi`` and re-exports
the deep pathfinding logic from :mod:`._pathfinding`. Importers should use::

    from degenbot.pathfinding import find_paths, find_paths_async

rather than reaching into ``degenbot._ffi`` directly.

# The initialization seam

Both private modules read their names back through this package (the one cycle in
the domain: the taxonomy is minted from the core's exported tag/label lists, and
the driver composes the graph seams re-exported here). That means this barrier
must be COMPLETE before either of them runs — a rule that, as a statement order,
was one careless edit away from an ``ImportError` and lived only in a comment.

The two private modules are therefore deferred to the first attribute access
(PEP 562, :func:`__getattr__` below). A submodule can only be imported after this
module has finished executing, so the barrier is complete by construction and no
statement order carries the contract. The ``_ffi`` bindings stay right here, in
the domain's one barrel, for the same reason the ADR-013 rule exists.
"""

from __future__ import annotations

from importlib import import_module
from typing import TYPE_CHECKING

from degenbot._ffi import (
    PathGraph,
    PathStepBuilder,
    PoolKind,
    build_path_graph,
    call_blocking_on_ambient_runtime,
    classify_pool_kind,
    classify_pool_kinds,
    convert_pool_type_filter,
    find_paths_async_rust,
    find_paths_rust,
    pool_family_tags,
    pool_kind_labels,
    prepare_traversal_plan,
    resolve_directions,
)

if TYPE_CHECKING:
    from ._kinds import (
        ALL_POOL_KINDS,
        FAMILY_TAG_TO_POOL_KIND,
        POOL_FAMILY_TAGS,
        POOL_KIND_BY_LABEL,
        POOL_KIND_LABEL,
        POOL_KIND_LABELS,
    )
    from ._pathfinding import PathfindingRequest, PathStep, find_paths, find_paths_async

#: The names the private modules own, and the module that owns each.
_PRIVATE_EXPORTS: dict[str, str] = {
    "ALL_POOL_KINDS": "_kinds",
    "FAMILY_TAG_TO_POOL_KIND": "_kinds",
    "POOL_FAMILY_TAGS": "_kinds",
    "POOL_KIND_BY_LABEL": "_kinds",
    "POOL_KIND_LABEL": "_kinds",
    "POOL_KIND_LABELS": "_kinds",
    "PathfindingRequest": "_pathfinding",
    "PathStep": "_pathfinding",
    "find_paths": "_pathfinding",
    "find_paths_async": "_pathfinding",
}


def __getattr__(name: str) -> object:
    """Resolve one private-module export, loading that module now.

    Returns:
        The attribute the owning private module exports.

    Raises:
        AttributeError: when no private module owns ``name``.

    """
    owner = _PRIVATE_EXPORTS.get(name)
    if owner is None:
        msg = f"module {__name__!r} has no attribute {name!r}"
        raise AttributeError(msg)
    return getattr(import_module(f".{owner}", __name__), name)


def __dir__() -> list[str]:
    return sorted(set(globals()) | set(_PRIVATE_EXPORTS))


__all__ = [
    "ALL_POOL_KINDS",
    "FAMILY_TAG_TO_POOL_KIND",
    "POOL_FAMILY_TAGS",
    "POOL_KIND_BY_LABEL",
    "POOL_KIND_LABEL",
    "POOL_KIND_LABELS",
    "PathGraph",
    "PathStep",
    "PathStepBuilder",
    "PathfindingRequest",
    "PoolKind",
    "build_path_graph",
    "call_blocking_on_ambient_runtime",
    "classify_pool_kind",
    "classify_pool_kinds",
    "convert_pool_type_filter",
    "find_paths",
    "find_paths_async",
    "find_paths_async_rust",
    "find_paths_rust",
    "pool_family_tags",
    "pool_kind_labels",
    "prepare_traversal_plan",
    "resolve_directions",
]
