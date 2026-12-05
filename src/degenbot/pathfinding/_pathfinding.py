"""Pathfinding driver: DB/token I/O + Rust seam calls only.

Plan assembly (`prepare_traversal_plan`), the pool-kind table
(`classify_pool_kinds` / `convert_pool_type_filter`), the typed graph value
(`PathGraph`, which carries the edge list and the step builder derived from
the same build call), and `PathStep` instantiation all live in the Rust core.
"""

from __future__ import annotations

import time
from dataclasses import dataclass
from functools import partial
from typing import TYPE_CHECKING

from degenbot.checksum_cache import get_checksum_address
from degenbot.config import resolve_http_rpc_uri
from degenbot.constants import ZERO_ADDRESS
from degenbot.curve.types import NATIVE_COIN_ALL_ES
from degenbot.db import DatabaseChainReader
from degenbot.erc20.native_token import NativeToken
from degenbot.exceptions.base import DegenbotValueError
from degenbot.logging import logger
from degenbot.pathfinding import (
    ALL_POOL_KINDS,
    PathGraph,
    PoolKind,
    build_path_graph,
    call_blocking_on_ambient_runtime,
    classify_pool_kinds,
    convert_pool_type_filter,
    find_paths_async_rust,
    find_paths_rust,
    prepare_traversal_plan,
)

if TYPE_CHECKING:
    import pathlib
    from collections.abc import AsyncGenerator, Callable, Iterable, Iterator, Sequence
    from typing import Any

    from degenbot.types.chain import ChecksummedAddress

type PoolId = int
type TokenId = int

# Minimum elapsed wall-clock between `find_paths_async` progress heartbeats.
_DISCOVERY_HEARTBEAT_INTERVAL_S: float = 15.0


#: The protocol-private spellings of the chain's conceptual native asset (the
#: V4 ``address(0)`` currency, the Curve all-Es coin). A raw sentinel is one
#: protocol's WIRE spelling and is refused at this generic entry point
#: (ADR-097 D1): the conceptual :class:`NativeToken` is the only public
#: spelling of the native asset.
_PROTOCOL_NATIVE_SENTINELS: frozenset[ChecksummedAddress] = frozenset(
    (get_checksum_address(ZERO_ADDRESS), get_checksum_address(NATIVE_COIN_ALL_ES)),
)


@dataclass(slots=True, frozen=True)
class PathStep:
    """One pool hop in a yielded arbitrage path.

    The Rust step builder instantiates this class per hop of a raw DFS path,
    resolving the hop's pool id against the address lookups carried by the
    graph the path came from. That pairing is why a path and its steps must
    originate from the same ``build_path_graph`` call: the builder looks up
    pool ids it did not produce, so a mismatched pair raises ``KeyError``
    (pool absent from the lookups) or — after a database update reassigns a
    pool id to a different pool — silently reports a stale address. The
    graph value makes the pairing structural: its edges and its builder are
    one object, built in one call.

    Fields:
        address: Checksummed pool contract address (V2/V3) or the checksummed
            pool-manager address (V4).
        type: The pool family the graph edge carried (``PoolKind``).
        hash: The V4 pool hash; ``None`` for every non-V4 family — the
            discriminator that keys V4 manager state.
    """

    address: ChecksummedAddress
    type: PoolKind
    hash: str | None = None


def _prepare_graph(
    chain_id: int,
    pool_types: Sequence[PoolKind],
    database_path: pathlib.Path,
    allowed_intermediate_tokens: set[TokenId] | None = None,
) -> PathGraph:
    """Build the typed graph value for the Rust DFS.

    The Rust `build_path_graph` seam opens the explicit file path and returns
    one `PathGraph` carrying the filtered edge list, the address lookups,
    and — because `step_cls` is passed here — the step builder resolved from
    those same lookups. Edges and builder therefore always come from the same
    build call: a path yielded from these edges is only ever stepped through
    the builder of the graph that produced it.

    Returns:
        The typed `PathGraph` for `find_paths` / `find_paths_async`.

    """
    start = time.perf_counter()
    graph = build_path_graph(
        database_path=str(database_path),
        chain_id=chain_id,
        pool_kinds=classify_pool_kinds(pool_types),
        # pyo3 maps every integer function input to typing.SupportsIndex, and
        # the generated stub composes that inside the invariant set container,
        # so the stub demands set[SupportsIndex] even though the Rust seam
        # (HashSet<u64>) accepts the plain ints TokenId aliases.
        allowed_intermediate_token_ids=allowed_intermediate_tokens,  # ty: ignore[invalid-argument-type]
        step_cls=PathStep,
    )
    candidate_tokens = graph.candidate_tokens
    logger.debug(f"Found {len(candidate_tokens)} candidate tokens held by 2 or more pools")
    if allowed_intermediate_tokens is not None:
        logger.debug(f"Token whitelist applied: {len(candidate_tokens)} candidate tokens")
    logger.debug(
        f"Built graph at +{time.perf_counter() - start:.1f}s: {len(graph.edges)} edges",
    )
    return graph


@dataclass(slots=True, frozen=True)
class _Traversal:
    """One `(start, end, direction)` DFS traversal over a built graph."""

    graph: PathGraph
    start_token_id: TokenId
    end_token_id: TokenId
    include_reverse: bool
    min_depth: int
    pool_kind_filter: list[set[PoolKind] | None] | None


@dataclass(slots=True, frozen=True)
class PathfindingRequest:
    """Search parameters shared by `find_paths` and `find_paths_async`.

    Fields:
        chain_id: Chain ID restricting pool and token queries.
        start_tokens: Tokens that begin a path — the conceptual
            :class:`NativeToken` and/or ERC-20 address spellings. A raw
            protocol sentinel address is refused loudly (ADR-097 D1).
        end_tokens: Tokens that end a path, spelled like ``start_tokens``.
        database_path: File-backed SQLite database opened by Rust read seams.
        min_depth: Minimum hops in yielded paths.
        max_depth: Optional maximum hops in yielded paths.
        pool_types: Typed pool families to include (default V2/V3/V4).
        pool_type_per_depth: Optional per-depth allowed pool-family sets; a
            ``None`` entry allows all kinds at that depth.
        allowed_intermediate_tokens: Optional intermediate-token whitelist,
            spelled like ``start_tokens``.

    """

    chain_id: int
    start_tokens: Iterable[NativeToken | ChecksummedAddress | str]
    end_tokens: Iterable[NativeToken | ChecksummedAddress | str]
    database_path: pathlib.Path
    min_depth: int = 2
    max_depth: int | None = None
    # The full taxonomy, minted from the core's exported tag list — a family
    # added in the core traverses by default instead of being silently absent
    # from a hand-written tuple.
    pool_types: Sequence[PoolKind] = ALL_POOL_KINDS
    pool_type_per_depth: Sequence[set[PoolKind] | None] | None = None
    allowed_intermediate_tokens: Iterable[NativeToken | ChecksummedAddress | str] | None = None


type _ChainReaderOpener = Callable[[str, int, str], DatabaseChainReader]


def _boundary_catalog(  # ruff: ignore[too-many-arguments] - the boundary's own inputs plus the reader seam, each named once
    *,
    chain_id: int,
    database_path: pathlib.Path,
    address_spellings: Sequence[ChecksummedAddress],
    needs_native_sentinel: bool,
    label: str,
    open_reader: _ChainReaderOpener = DatabaseChainReader,
) -> tuple[dict[str, TokenId], list[TokenId]]:
    """Read the one catalog cut the boundary arms resolve from.

    Args:
        chain_id: The chain whose catalog is read.
        database_path: File-backed SQLite database the reader opens.
        address_spellings: The ERC-20 address spellings in the input.
        needs_native_sentinel: Whether the input names the native token.
        label: The boundary's name, for the refusal message.
        open_reader: The reader construction, one per boundary resolution (a
            test observes the single open).

    Returns:
        The address index and the native sentinel ids (empty when the input
        names no native token).

    Raises:
        DegenbotValueError: The native token has no protocol sentinel row.

    """
    if not address_spellings and not needs_native_sentinel:
        return {}, []

    catalog = open_reader(
        str(database_path),
        chain_id,
        resolve_http_rpc_uri(chain_id),
    ).get_token_catalog()
    token_ids: dict[str, TokenId] = catalog["token_ids"]

    if not needs_native_sentinel:
        return token_ids, []

    sentinel_ids: list[TokenId] = catalog["native_sentinel_ids"]

    if not sentinel_ids:
        msg = f"The {label} native token has no protocol sentinel row in the database."
        raise DegenbotValueError(message=msg)

    return token_ids, sentinel_ids


def _resolve_boundary_token_ids(
    chain_id: int,
    tokens: Iterable[NativeToken | ChecksummedAddress | str],
    database_path: pathlib.Path,
    label: str,
    *,
    open_reader: _ChainReaderOpener = DatabaseChainReader,
) -> list[TokenId]:
    """Resolve every boundary token to its token id(s), preserving order.

    A :class:`NativeToken` resolves to EVERY protocol sentinel row (the V4
    ``address(0)`` currency row, the Curve all-Es coin row) — distinct ids,
    never coalesced (ADR-097 D4); each row IS the native asset in the protocol
    context that persists it, and session identity resolves both to the one
    conceptual token. A raw protocol sentinel address is refused loudly: it is
    one protocol's wire spelling, never a way to spell the conceptual native
    token (ADR-097 D1).

    Both arms resolve from ONE ``get_token_catalog`` cut: the address index and
    the chain's protocol-sentinel ids are one snapshot, so no sentinel row can
    resolve one arm and miss the other. The reader is constructed only when a
    token actually needs the database — an empty input opens no database and
    dials no endpoint.

    Args:
        chain_id: The chain the ids resolve in.
        tokens: The boundary tokens, spelled as addresses, strings, or
            :class:`NativeToken`.
        database_path: File-backed SQLite database the reader opens.
        label: The boundary's name, for the refusal message.
        open_reader: The reader construction, one per boundary resolution (a
            test observes the single open).

    Returns:
        The token ids in first-seen order, deduplicated.

    Raises:
        DegenbotValueError: A boundary token is a raw sentinel, a
            ``NativeToken`` names another chain, or an ERC-20 token is absent
            from the database.

    """
    materialized = list(tokens)

    address_spellings: list[ChecksummedAddress] = []

    for token in materialized:
        if isinstance(token, NativeToken):
            if token.chain_id != chain_id:
                msg = (
                    f"{label} token NativeToken(chain_id={token.chain_id}) does not "
                    f"belong to chain {chain_id}."
                )
                raise DegenbotValueError(message=msg)
            continue
        address = get_checksum_address(token)
        if address in _PROTOCOL_NATIVE_SENTINELS:
            msg = (
                f"{label} token {address} is a protocol native-asset sentinel, "
                "not a token contract address; name the native asset through "
                "NativeToken (Bot.get_native_token)."
            )
            raise DegenbotValueError(message=msg)
        address_spellings.append(address)

    resolved, sentinel_ids = _boundary_catalog(
        chain_id=chain_id,
        database_path=database_path,
        address_spellings=address_spellings,
        needs_native_sentinel=any(isinstance(token, NativeToken) for token in materialized),
        label=label,
        open_reader=open_reader,
    )

    ordered: list[TokenId] = []

    seen: set[TokenId] = set()

    for token in materialized:
        if isinstance(token, NativeToken):
            token_ids = sentinel_ids
        else:
            address = get_checksum_address(token)
            token_id = resolved.get(address)
            if token_id is None:
                msg = f"{label} token {address} was not found in the database."
                raise DegenbotValueError(message=msg)
            token_ids = [token_id]
        for token_id in token_ids:
            if token_id not in seen:
                seen.add(token_id)
                ordered.append(token_id)

    return ordered


def _prepare_traversals(request: PathfindingRequest) -> list[_Traversal]:
    """Resolve boundary token ids, then build the graph + Rust traversal plan.

    Returns:
        One `_Traversal` per `(start, end, direction)` plan entry.

    """
    # @dev Liquidity pool lookups using a token ID are implicitly filtered for
    # the chain ID, since token addresses are unique to the chain.
    allowed_token_ids: set[TokenId] | None = None

    if request.allowed_intermediate_tokens is not None:
        allowed_token_ids = set(
            _resolve_boundary_token_ids(
                request.chain_id,
                request.allowed_intermediate_tokens,
                request.database_path,
                "Intermediate",
            ),
        )

    graph = _prepare_graph(
        chain_id=request.chain_id,
        pool_types=request.pool_types,
        database_path=request.database_path,
        allowed_intermediate_tokens=allowed_token_ids,
    )
    rust_filter = convert_pool_type_filter(request.pool_type_per_depth)
    start_ids = _resolve_boundary_token_ids(
        request.chain_id,
        request.start_tokens,
        request.database_path,
        "Start",
    )

    end_ids = _resolve_boundary_token_ids(
        request.chain_id,
        request.end_tokens,
        request.database_path,
        "End",
    )

    filter_len = (
        len(request.pool_type_per_depth) if request.pool_type_per_depth is not None else None
    )

    traversals: list[_Traversal] = []
    for start_id, end_id, include_reverse, min_depth in prepare_traversal_plan(
        start_ids, end_ids, request.min_depth, filter_len
    ):
        logger.debug(f"Finding paths from token {start_id} -> token {end_id}")
        logger.debug(f"Performing generic {request.max_depth}-pool path search")
        traversals.append(
            _Traversal(
                graph=graph,
                start_token_id=start_id,
                end_token_id=end_id,
                include_reverse=include_reverse,
                min_depth=min_depth,
                pool_kind_filter=rust_filter,
            )
        )
    return traversals


def find_paths(
    *,
    request: PathfindingRequest,
) -> Iterator[Sequence[PathStep]]:
    """Find paths from each start token to each end token via the Rust DFS.

    Args:
        request: The graph scope + traversal constraints for this search.

    Yields:
        A valid arbitrage path from a start token to an end token.

    """
    start = time.perf_counter()
    traversals = _prepare_traversals(request=request)
    for traversal in traversals:
        # One lazy Rust iterator per plan entry; `PathStep` construction in Rust.
        path_iter = find_paths_rust(
            traversal.graph.edges,
            traversal.start_token_id,
            traversal.end_token_id,
            traversal.min_depth,
            request.max_depth,
            traversal.include_reverse,
            traversal.pool_kind_filter,
        )
        for raw_path in path_iter:
            # The generated PathIterator.__next__ stub types the item as
            # `list | None` (the Rust Option return), but PyO3 maps exhaustion
            # to StopIteration, so a None item never reaches this loop.
            yield traversal.graph.build_steps(raw_path)
        logger.debug(
            f"Completed structured generic search (max depth {request.max_depth}) "
            f"at +{time.perf_counter() - start:.1f}s",
        )


async def find_paths_async(
    *,
    request: PathfindingRequest,
    batch_size: int = 1000,
    prepare_traversals: Callable[..., list[_Traversal]] = _prepare_traversals,
    find_paths_async_rust: Callable[..., Any] = find_paths_async_rust,
) -> AsyncGenerator[Sequence[PathStep], None]:
    """Async `find_paths`, driving the Rust batched async iterator.

    The one-time prep runs on the shared tokio blocking pool, so neither the
    database resolution nor the Rust bulk read stalls the event loop.

    Args:
        request: The graph scope + traversal constraints for this search.
        batch_size: Paths per Rust delivery batch (default 1000), clamped `>= 1`.
        prepare_traversals: The one-time prep seam called as
            ``prepare_traversals(request=request)`` on the blocking pool.
        find_paths_async_rust: The Rust batched async iterator factory, called
            with the traversal's positional seam arguments.

    Yields:
        Sequences of PathStep objects representing arbitrage paths.

    Raises:
        The producer's exception, re-raised at the consumer.

    """
    discovery_start = time.perf_counter()
    discovery_yielded = 0
    discovery_last_log = discovery_start

    traversals = await call_blocking_on_ambient_runtime(
        partial(prepare_traversals, request=request)
    )
    effective_batch = max(1, int(batch_size))

    for traversal in traversals:
        path_batches = find_paths_async_rust(
            traversal.graph.edges,
            traversal.start_token_id,
            traversal.end_token_id,
            traversal.min_depth,
            request.max_depth,
            traversal.include_reverse,
            traversal.pool_kind_filter,
            effective_batch,
        )
        async for batch in path_batches:
            for raw_path in batch:
                yield traversal.graph.build_steps(raw_path)
                discovery_yielded += 1
                now = time.perf_counter()
                if now - discovery_last_log >= _DISCOVERY_HEARTBEAT_INTERVAL_S:
                    logger.info(
                        "[pathfinding] discovery progress: paths_yielded=%d elapsed=%.1fs",
                        discovery_yielded,
                        now - discovery_start,
                    )
                    discovery_last_log = now

    logger.info(
        "[pathfinding] discovery complete: paths_yielded=%d elapsed=%.1fs",
        discovery_yielded,
        time.perf_counter() - discovery_start,
    )
