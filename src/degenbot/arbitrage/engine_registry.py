"""The canonical bot-startup orchestrator.

:class:`EngineRegistry` is the **one correct way to start** a
:class:`~degenbot._ffi.ArbitrageEngine` operator: it runs the
pre-pump startup ritual (``subscribe`` → ``backfill`` → verify config)
and *stops before* ``resume()``, so the caller can attach its
result consumer before any batches flow. It also registers pools and paths.

It is a **thin adapter**: every decision belongs to the
Rust core. Pool identity is derived, not mirrored — a pool's engine
``pool_id`` comes from the shared ``BotState`` through
``ArbitrageEngine.pool_id_for_pool`` / ``pool_id_for_v4_pool`` (or straight
off the pool's own core handle), so this module holds no address → id map
that could disagree with the state owner. The at-most-once verify claim is
likewise core-owned: ``run_registration_lifecycle`` enters the session's
``VerifyClaims`` table inside the driver (ADR-022), so concurrent
registration workers share one lifecycle run without a Python claim table.

The name stays ``EngineRegistry`` because it remains the public registration
interface for operators; it holds no registration *state*.
"""

from __future__ import annotations

import inspect
from typing import TYPE_CHECKING

from degenbot import Bot, UniswapV2Pool, UniswapV3Pool
from degenbot.aerodrome.pools import AerodromeV2Pool
from degenbot.arbitrage import ArbitrageEngine, RegistrationLifecycle
from degenbot.exceptions import DegenbotTypeError
from degenbot.logging import logger as bot_logger
from degenbot.uniswap.v4_liquidity_pool import UniswapV4Pool
from degenbot.utils.bytes import to_0x_hex

from .policy import NoOpPathPredicate, PathCompositionPredicate

if TYPE_CHECKING:
    from collections.abc import Sequence

__all__ = ["EngineRegistry"]

#: The core family tag each Python pool class registers under in the shared
#: ``BotState``. Used to ask the core for a pool's engine ``pool_id`` by
#: identity; the engine derives the hop family from that same registration, so
#: the tag is the join between a Python pool object and the core's identity.
_V2_FAMILY = "v2"
_AERODROME_FAMILY = "aerodrome-v2"
_V3_FAMILY = "v3"


class EngineRegistry:
    """Thin adapter over the Rust engine: the public registration interface.

    Registration is three questions, all answered by the core:

    * **which id does this pool have?** — the shared ``BotState``, either off
      the pool's own core handle or, for a caller holding only an identity,
      via :meth:`ArbitrageEngine.pool_id_for_pool` /
      :meth:`ArbitrageEngine.pool_id_for_v4_pool`.
    * **does this pool owe its verification?** — the core's own registration
      verify lifecycle, run at most once per live claim window (ADR-022 D1).
      The core's verify duty decides each call: a durable verified fact excuses
      the work only over a currently ``Live`` entry, a registered non-``Live``
      entry owes it again, and an absent entry owes nothing. The fact and the
      duty both live on the shared driver, never here.
    * **what is this path's id?** — the engine's signature dedup, via
      :meth:`register_and_solve_path`.

    The first pool in each path provides the flash borrow: V2 via
    uniswapV2Call, V3 via swapCallback, V4 via unlockCallback. V4 pools are
    keyed by the ``(PoolManager, pool_id)`` pair — the engine receives the
    pool_manager address at registration time.
    """

    def __init__(  # ruff:ignore[undocumented-public-init]
        self,
        bot: Bot | None = None,
        *,
        engine: ArbitrageEngine | None = None,
        path_predicate: PathCompositionPredicate | None = None,
    ) -> None:
        # ADR-006 D1+D4: the engine adopts the Bot's shared BotState, so the
        # engine reads/writes the SAME core that V2 Pool handles
        # share — no dual-BotState split (rust-owned-bot.md §17 closure). The
        # registry takes the Bot directly (Python-side expression of ADR-006 D4:
        # Bot owns the engine; the user drives Bot) — never `bot._py_bot`.
        # `engine` is a testability seam: when omitted, the production engine is
        # constructed against the bot's shared BotState.
        if engine is not None:
            self.engine = engine
        elif bot is None:
            msg = "EngineRegistry requires either `engine` (test path) or `bot` (production)."
            raise ValueError(msg)
        else:
            self.engine = ArbitrageEngine(py_bot=bot._py_bot)  # ruff:ignore[private-member-access]
        # ADR-006 D4: a pluggable path-composition predicate enforces
        # deployment policy (token denylist/allowlist, hop-count bounds,
        # min-liquidity, duplicate-pool guard) BEFORE hop building + engine
        # dispatch. Distinct from the Rust core's pool-admission floor
        # (HookedPoolRejectedError / DynamicFeePoolRejectedError). Default:
        # NoOpPathPredicate (accept all).
        self.path_predicate: PathCompositionPredicate = path_predicate or NoOpPathPredicate()
        # The snapshot seed block `S`, read back from the shared `BotState` in
        # start(): the per-pool two-step verify's step 1 passes it to the verify
        # closures, and `None` on a cold start (no DB seed) is the case those
        # closures guard. Verify block pins reach the engine through that seed,
        # never through engine setters. (The registry carries no
        # `_verify_backfill_block`: the post-drain pin carries its OWN block,
        # captured atomically with the drain, so step-2 takes no `block` argument
        # from the registry.)
        self._verify_snapshot_block: int | None = None

    def start(
        self,
        node_http: str,
        node_ws: str,
        *,
        verify_state_view: str | None = None,
    ) -> int:
        """Run the pre-pump startup ritual and stop BEFORE production starts.

        The ritual is this shell's composition of two core facts: ``connect``
        (the ``Detached -> Subscribed`` move — the WS handshake plus the first
        complete block, which carries no configuration) and the verify home's
        own configuration (ADR-093 D1); the Python side keeps only the snapshot
        seed ``S`` read-back.
        Production starts at the session consumer's ``resume`` — the claim's one
        use — so the caller moves the engine's event hand-off into that consumer
        first. Attaching late risks backlog and stale-batch dispatch, and the
        driver-owned move also runs the auto-backfill that closes the
        snapshot→WS gap.

        DB snapshot (Shape 2): the V3+V4 DB snapshot is eagerly loaded
        into the core ``BotState`` at ``Bot.__init__`` time via
        ``Bot.load_snapshot_from_db`` — so the DB path needs NO snapshot
        kwargs here. The snapshot seed block ``S`` stays on the shared
        ``BotState``; the per-pool two-step verify (step-1) reads the stashed
        ``_verify_snapshot_block`` (set below from the same source), and the
        snapshot→WS backfill runs automatically inside ``resume()``
        (``BlockPump::start_from_snapshot``) using the pump's own HTTP provider.

        There is no injected-snapshot kwargs seam: a bot is born with the DB
        snapshot (core ``SnapshotStore``, ``config.database.path``) or
        cold-start. On the DB path ``S`` is already on the shared ``BotState``
        (``Bot.load_snapshot_from_db``); on a cold start it is ``None``. Either
        way ``start()`` only reads it back for the per-pool step-1 verify seed.

        Returns:
            The first observed WS block from ``subscribe`` (the resume live-loop
            anchor).

        """
        # The snapshot seed block `S` is recorded on the shared `BotState` by
        # `Bot.load_snapshot_from_db` at construction (the DB path) and is
        # `None` on a cold start. Read it back here so the per-pool step-1
        # verify seed and the core auto-backfill inside the consumer's
        # `resume` (which closes the snapshot→WS gap) both see it. `S` is
        # already on `BotState` before `connect` on the DB path, so the
        # driver-owned backfill anchors on it (the pump phase is `subscribed`
        # there; no phase depends on the snapshot).
        snapshot_block = self.engine.snapshot_seed_block
        self._verify_snapshot_block = snapshot_block

        # The one-call startup ritual (this shell's adapter): connect(ws) ->
        # verify-config(http, view), consumer-safe (it stops before production,
        # so nothing emits yet). `S` is already on the shared `BotState` above;
        # the driver reads it internally while connecting. Intentionally NOT
        # starting production — the caller moves the hand-off into its consumer
        # next, and that consumer's `resume` is the single batch-flow gate.
        return self.engine.start(node_http, node_ws, verify_state_view)

    @staticmethod
    def register_v2_pool(pool: UniswapV2Pool) -> int:
        """Return the shared-core ``pool_id`` of a V2 pool.

        The engine shares the bot's BotState, so the V2 pool is ALREADY
        registered there by the build path (the construction door registers
        through the core and hands back the `Pool` handle), and re-registering
        via `engine.register_v2_pool` would panic on the duplicate address. The
        id is read off the pool's own core handle — the state owner's answer, not
        a Python cache — and orientation is decided at register_path time (no
        `fwd_key + 1` shim).

        Returns:
            The pool's engine ``pool_id``.

        """
        # Note: _fee_token0/_fee_token1 asymmetry warning retained for
        # diagnostics — the engine reads fees from the shared BotState now, so
        # no engine.register_v2_pool call carries a fee here.
        if pool._fee_token0 != pool._fee_token1:  # ruff:ignore[private-member-access]
            bot_logger.warning(
                f"Asymmetric V2 fees detected for {pool.address} "
                f"(fee_token0={pool._fee_token0}, fee_token1={pool._fee_token1}).",  # ruff:ignore[private-member-access]
            )
        return pool.engine_pool_id

    @staticmethod
    def register_aerodrome_pool(pool: AerodromeV2Pool) -> int:
        """Return the shared-core ``pool_id`` of an Aerodrome V2 pool.

        The V2 twin of :meth:`register_v2_pool` — the pool is already
        registered in the shared ``BotState`` by the delegated
        ``build_aerodrome_v2`` path's call to ``py_bot.register_aerodrome_pool``,
        and the engine derives the Solidly hop family from that ``BotState``
        identity at ``register_path`` time, so no engine-side pre-registration
        carries a family tag.

        Returns:
            The registered pool's engine ``pool_id``.

        """
        return pool.engine_pool_id

    async def register_v3_pool(
        self,
        pool: UniswapV3Pool,
    ) -> int:
        """Run a V3 pool's core-owned verify lifecycle and return its ``pool_id``.

        Tick data is resolved by the Rust engine from the DB snapshot loaded
        at ``Bot`` construction (``Bot.load_snapshot_from_db``). The engine
        applies buffered events on top of stale snapshot data.

        ADR-006 D1: the engine shares the Bot's BotState, so the V3
        pool is ALREADY registered there by `bot.build_pool` (the V3 builder
        calls `py_bot.register_v3_pool` + hands back the Pool
        handle). Re-registering via `engine.register_v3_pool` would PANIC the
        Rust core on the duplicate address — taking the process down — so this
        reads the shared-core pool_id off the handle and runs the lifecycle.

        The at-most-once claim window and the durable verified fact both live
        in the CORE: the lifecycle call enters the driver's session claim
        (ADR-022 D1), so N concurrent workers registering one pool share one
        claim window and one choreography run, each receiving its outcome. The
        fact is not a skip authority — the core's verify duty decides: it
        excuses the work only while the current registered entry is
        ``Live``, a registered non-``Live`` entry owes verification again, and
        an absent entry owes nothing. Only the core can make that call, so a
        completed lifecycle never makes every later registration a no-op.
        There is deliberately no Python claim table or verified-pool set here —
        a caller that raced on its own map would have re-run the verify.

        Returns:
            The registered pool's engine ``pool_id``.

        """
        await self.run_registration_lifecycle_async(
            RegistrationLifecycle(
                family="v3",
                mode="async",
                address=pool.address,
                snapshot_block=self._verify_snapshot_block,
            )
        )
        return pool.engine_pool_id

    async def register_v4_pool(
        self,
        pool: UniswapV4Pool,
    ) -> int:
        """Run a V4 pool's core-owned verify lifecycle and return its ``pool_id``.

        Tick data is resolved by the Rust engine from the DB snapshot loaded
        at ``Bot`` construction (``Bot.load_snapshot_from_db``). The engine
        applies buffered events on top of stale snapshot data.

        Pool admission (amount-modifying hooks / dynamic fees) is enforced
        by the Rust core as a *correctness floor* — the solver's
        V3 concentrated-liquidity math assumes no hook intervention + a
        fixed fee. A rejection surfaces as a
        typed ``HookedPoolRejectedError`` / ``DynamicFeePoolRejectedError``
        (both subclass ``ValueError``); ``build_paths`` classifies by type.

        ADR-006 D1: the pool is ALREADY registered in the shared
        ``BotState`` by `bot.build_managed_pool`; re-registering would raise
        ``ValueError("v4 pool already registered")`` for every V4 hop in every
        discovered path. V4 hook/dynamic-fee admission is enforced at
        `bot.build_managed_pool` time — BEFORE this method is ever called — so
        it surfaces from the builder, not here. As with V3, the at-most-once
        verify claim is the driver's (ADR-022 D1), keyed by the
        ``(PoolManager, pool_id)`` pair.

        Returns:
            The registered pool's engine ``pool_id``.

        """
        await self.run_registration_lifecycle_async(
            RegistrationLifecycle(
                family="v4",
                mode="async",
                pool_manager=pool.address,
                pool_id_hex=to_0x_hex(pool.pool_id),
                snapshot_block=self._verify_snapshot_block,
            )
        )
        return pool.engine_pool_id

    def pool_id(self, pool: UniswapV2Pool | AerodromeV2Pool | UniswapV3Pool | UniswapV4Pool) -> int:
        """Resolve the engine ``pool_id`` of a pool from its canonical identity.

        The read is asked of the shared ``BotState``: a family tag plus the
        pool's own address for the address-keyed families, and the
        ``(PoolManager, pool_id)`` pair for V4. Identity is the key, so a pool
        object and the core can never disagree about which id a hop means.

        Returns:
            The pool's engine ``pool_id``.

        Raises:
            ValueError: If no pool with that identity is registered in the
                shared ``BotState``.
            DegenbotTypeError: If the object is not one of the supported pool
                families.

        """
        if isinstance(pool, UniswapV4Pool):
            key = self.engine.pool_id_for_v4_pool(pool.address, to_0x_hex(pool.pool_id))
        elif isinstance(pool, AerodromeV2Pool):
            # Aerodrome registers under its own family tag; the engine derives
            # the Solidly hop family from the same `BotState` identity at
            # `register_path` time.
            key = self.engine.pool_id_for_pool(_AERODROME_FAMILY, pool.address)
        elif isinstance(pool, UniswapV2Pool):
            key = self.engine.pool_id_for_pool(_V2_FAMILY, pool.address)
        elif isinstance(pool, UniswapV3Pool):
            key = self.engine.pool_id_for_pool(_V3_FAMILY, pool.address)
        else:
            msg = f"Unsupported pool family: {type(pool).__name__}"
            raise DegenbotTypeError(message=msg)
        if key is None:
            msg = f"Pool not registered: {pool}"
            raise ValueError(msg)
        return key

    def knows_pool(self, address: str) -> bool:
        """Return whether a V2 or V3 pool with `address` is registered.

        The core-derived question ("does the shared ``BotState`` hold a pool
        with this address in this family?") — no Python map answers it.

        Returns:
            True if registered.

        """
        return (
            self.engine.pool_id_for_pool(_V2_FAMILY, address) is not None
            or self.engine.pool_id_for_pool(_V3_FAMILY, address) is not None
        )

    @property
    def verify_snapshot_block(self) -> int | None:
        """The snapshot seed block the startup ritual stashed.

        The per-pool verify lifecycle is seeded at this block; `None` when the
        start ritual resolved no snapshot.
        """
        return self._verify_snapshot_block

    async def run_registration_lifecycle_async(
        self,
        lifecycle: RegistrationLifecycle,
    ) -> None:
        """Run one async-mode pool registration verify-lifecycle.

        The method, not runtime data, states that the caller must await: a
        blocking-mode value is refused here before the seam is touched, and a
        seam that answers a non-awaitable is refused instead of silently
        dropped.

        Raises:
            ValueError: If ``lifecycle.mode`` is not ``"async"``.
            RuntimeError: If the seam does not return an awaitable.

        """
        if lifecycle.mode != "async":
            msg = (
                "run_registration_lifecycle_async requires mode='async', got "
                f"mode={lifecycle.mode!r}; use run_registration_lifecycle_blocking"
            )
            raise ValueError(msg)
        result = self.engine.run_registration_lifecycle(lifecycle)
        if not inspect.isawaitable(result):
            msg = "the async registration lifecycle seam did not return an awaitable"
            raise RuntimeError(msg)
        await result

    def run_registration_lifecycle_blocking(
        self,
        lifecycle: RegistrationLifecycle,
    ) -> None:
        """Run one blocking-mode pool registration verify-lifecycle.

        The blocking modes run to completion and answer None; an async value
        is refused here so it can never be handed to this synchronous door.

        Raises:
            ValueError: If ``lifecycle.mode`` is ``"async"``.
            RuntimeError: If the seam unexpectedly returns an awaitable.

        """
        if lifecycle.mode == "async":
            msg = (
                "run_registration_lifecycle_blocking refuses mode='async'; "
                "await run_registration_lifecycle_async instead"
            )
            raise ValueError(msg)
        result = self.engine.run_registration_lifecycle(lifecycle)
        if inspect.isawaitable(result):
            msg = "the blocking registration lifecycle seam returned an awaitable"
            raise RuntimeError(msg)

    def register_path(
        self,
        pools_and_zfos: Sequence[tuple[UniswapV2Pool | UniswapV3Pool | UniswapV4Pool, bool]],
    ) -> tuple[int, bool]:
        """Register a path from concrete pool objects + per-hop directions.

        Each pool's engine key is DERIVED from the shared ``BotState`` by
        canonical identity (family + address, or the V4
        ``(PoolManager, pool_id)`` pair) and dispatched as a
        ``(key, zero_for_one)`` tuple to the engine's
        ``register_and_solve_path`` (eager solve — the path is immediately
        included in the next result batch). The batch executor's enqueue path
        resolves the seam's ``PathInfo`` from the returned ``path_id`` via
        ``PyArbitrageEngine.path_info_for_core``, and the ``[profit]`` hop-detail
        render reads ``outcome.path_infos`` (Rust→Py, no stored Python copy).

        A hop whose pool is not registered in the shared ``BotState`` is
        refused by :meth:`pool_id` with a ``ValueError`` before the engine is
        reached.

        Returns:
            ``(path_id, created)`` — `created` is `False` when the engine's
            own signature dedup answered with an existing `path_id` (PRG-4:
            dedup is by construction core-side; the Python dedup set
            retired).

        A path-composition policy rejection (when a predicate is injected)
        surfaces as a typed ``PathRejectedError`` subtype (e.g.
        ``TokenDenylistedError``, ``HopCountExceededError``,
        ``DuplicatePoolError``) BEFORE hop building + engine dispatch —
        distinct from the Rust core's pool-admission floor
        (``HookedPoolRejectedError`` / ``DynamicFeePoolRejectedError``).

        """
        # Enforce deployment policy before any work. A rejection
        # raises a PathRejectedError subtype and never reaches the engine —
        # mirrors how V4 admission (HookedPoolRejectedError) is typed.
        self.path_predicate.evaluate(pools_and_zfos)
        engine_hops: list[tuple[int, bool]] = []
        for pool, zfo in pools_and_zfos:
            # ADR-006 D3: register_path takes (pool_id, zero_for_one) — the
            # engine derives the hop family from the shared `BotState`
            # identity, so the key is resolved BY IDENTITY here rather than
            # from a per-family Python map. One pool_id per pool; orientation
            # is zero_for_one (the old `fwd_key + 1` reverse-id shim is gone —
            # Bot is 1-id-per-pool post-ADR-003).
            engine_hops.append((self.pool_id(pool), zfo))

        return self.engine.register_and_solve_path(engine_hops)
