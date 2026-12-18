"""Unified pool type registry.

Identity (family, variant, kind) is auto-derived from the class hierarchy
and class attributes. Deployment data (chain_id, factory, deployer, init_hash)
is carried by the registration call.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING, cast

from degenbot.checksum_cache import get_checksum_address
from degenbot.exceptions.base import DegenbotValueError
from degenbot.types.pool_type import (
    PoolFamily,
    PoolTypeDescriptor,
    derive_kind,
    near_miss_variant_spelling,
)

if TYPE_CHECKING:
    from degenbot.types import DexIdentity
    from degenbot.types.abstract.liquidity_pool import AbstractLiquidityPool
    from degenbot.types.aliases import ChainId
    from degenbot.types.chain import ChecksummedAddress
    from degenbot.types.pool_protocols import ConcentratedLiquidityPool, ConstantProductPool


@dataclass(frozen=True)
class PoolDeploymentData:
    """Per-chain deployment data for a pool factory."""

    factory_address: ChecksummedAddress
    deployer: str
    pool_init_hash: str | None
    implementation_address: str | None = None


def _refuse_near_miss_variant(
    variant: str | None,
    *,
    family: PoolFamily,
    chain_id: ChainId,
    factory_address: str,
) -> None:
    """Refuse a variant spelling that is a near-miss of a KNOWN one.

    Registration is the ONE intake every naming path shares — the request
    field, the pool class's ``variant`` ClassVar, and a deployments.json
    overlay row — and it is the last place the raw spelling exists: by
    construction time the descriptor carries ``UNRECOGNIZED``, whose value has
    already discarded the input. A near-miss therefore refuses here, naming
    the spelling and the known variant it was meant to be, instead of minting
    a DB ``kind`` from it (a wrong-request class the engine would honour
    forever). An open-set spelling no known variant is close to registers as
    it always has.

    Args:
        variant: The resolved variant spelling (request field or class
            attribute), or ``None`` for the canonical no-variant identity.
        family: The family the registration resolved, used to render the kind
            the refused spelling would have carried.
        chain_id: The registration's chain.
        factory_address: The registration's factory.

    Raises:
        DegenbotValueError: When the spelling is a near-miss of a known
            variant spelling.

    """
    if variant is None:
        return
    typo = near_miss_variant_spelling(variant)
    if typo is None:
        return
    msg = (
        f"register: pool variant {variant!r} on chain {chain_id} for factory "
        f"{factory_address} is a {typo.relation} near-miss of the known variant "
        f"{typo.intended!r}; refusing the spelling at intake instead of minting the "
        f"kind {derive_kind(family, variant)!r} the open set would carry"
    )
    raise DegenbotValueError(message=msg)


def _derive_family(pool_class: type[AbstractLiquidityPool]) -> PoolFamily:
    """Derive the pool family from the class's structural shape.

    Uses duck-typing checks on the class's annotation/attribute signatures
    rather than ABC inheritance. This works with issubclass() which
    runtime-checkable protocols with @property don't support.

    Checking strategy:
    - ConcentratedLiquidityPool shape: has sqrt_price_x96, tick, tick_spacing, liquidity
    - ConstantProductPool shape: has reserves_token0, reserves_token1, fee_token0, fee_token1
    - StableswapPool shape: has tokens (multi-token)

    Returns:
        The derived PoolFamily enum value.

    Raises:
        ValueError: If the class does not satisfy any known pool protocol.

    """
    # Check for concentrated liquidity attributes (V3/V4)
    if all(
        hasattr(pool_class, attr)
        for attr in ("sqrt_price_x96", "tick", "tick_spacing", "liquidity")
    ):
        return PoolFamily.CONCENTRATED_LIQUIDITY

    # Check for constant product attributes (V2/Aerodrome)
    if all(
        hasattr(pool_class, attr)
        for attr in ("reserves_token0", "reserves_token1", "fee_token0", "fee_token1")
    ):
        return PoolFamily.CONSTANT_PRODUCT

    # Check for StableSwap attributes (Curve)
    if hasattr(pool_class, "tokens") and not hasattr(pool_class, "fee_token0"):
        return PoolFamily.STABLESWAP

    msg = (
        f"Cannot derive pool family for {pool_class.__name__}. "
        f"The class must satisfy ConstantProductPool, "
        f"ConcentratedLiquidityPool, or StableswapPool protocol."
    )
    raise ValueError(msg)


@dataclass(frozen=True, kw_only=True)
class PoolRegistration:
    """Typed registration request for :meth:`PoolTypeRegistry.register`.

    ``family`` / ``variant`` override the class-derived identity when the class
    shape misleads :func:`_derive_family` (Balancer) or a collapsed subclass
    hierarchy needs an explicit DB ``kind``.
    ``dex_identity`` carries the canonical DEX preset when one exists.
    ``implementation_address`` is the EIP-1167 clone master for factories that
    use one.
    """

    pool_class: type[AbstractLiquidityPool]
    chain_id: ChainId
    factory_address: str
    pool_init_hash: str | None = None
    deployer: str | None = None
    family: PoolFamily | None = None
    variant: str | None = None
    dex_identity: DexIdentity | None = None
    implementation_address: str | None = None


class PoolTypeRegistry:
    """Unified registry mapping (chain_id, factory_address) → pool type identity.

    Each DEX module registers its pool subclass at import time via register().
    Builders consult this registry to select the concrete class and its
    deployment data.

    Family, variant, and kind are auto-derived from the class hierarchy
    and the class's `variant` attribute.

    Public API for external callers
    --------------------------------
    Library users who want to register a custom DEX pool class should:

    1. Subclass a pool shape protocol (``ConstantProductPool``,
       ``ConcentratedLiquidityPool``, or ``StableswapPool``). This is
       typically done by inheriting from an existing pool class that
       already satisfies the protocol (e.g., ``UniswapV2Pool``).

    2. Add a ``variant: ClassVar[str | None] = "your_dex_name"`` class
       attribute. Use the bare DEX name without a ``_v2``/``_v3`` suffix
       — the suffix is derived automatically from the family.

    3. If the pool has a non-standard constructor (e.g. requires
       chain fetches for extra parameters), add a builder method
       (e.g. ``_build_aerodrome_v2``, ``_build_camelot``) on the
       appropriate pool builder class. The builder will be dispatched
       via ``issubclass`` checks in the ``build()`` method.

    4. Call ``pool_type_registry.register()`` with the class, chain ID,
       factory address, and optional deployment data.

    Example::

        from degenbot.registry import pool_type_registry
        from degenbot.uniswap.v2_liquidity_pool import UniswapV2Pool


        class MyCustomPool(UniswapV2Pool):
            variant: ClassVar[str | None] = "my_dex"


        pool_type_registry.register(
            PoolRegistration(
                pool_class=MyCustomPool,
                chain_id=1,
                factory_address="0x...",
                pool_init_hash="0x...",
            )
        )

    After registration, ``Bot.build_pool()`` will automatically select
    ``MyCustomPool`` for any pool whose ``factory()`` returns the registered
    address on the given chain.
    """

    def __init__(self, *, load_shipped_deployments: bool = False) -> None:
        """Initialize the instance.

        Args:
            load_shipped_deployments: When true, the singleton lazily loads the
                shipped deployment records on first use (the registry owns the
                population, so a direct submodule import cannot leave it empty).

        """
        self._entries: dict[tuple[int, str], _RegistryEntry] = {}
        self._kind_index: dict[str, PoolTypeDescriptor] = {}
        self._default_v2_class: type[ConstantProductPool] | None = None
        self._default_v3_class: type[ConcentratedLiquidityPool] | None = None
        self._load_shipped_deployments = load_shipped_deployments
        self._shipped_deployments_loaded = not load_shipped_deployments

    def _ensure_shipped_deployments(self) -> None:
        """Populate the singleton from the shipped deployments on first use."""
        if self._shipped_deployments_loaded:
            return
        self._shipped_deployments_loaded = True
        from degenbot.registry.deployment_loader import (  # ruff: ignore[import-outside-top-level]
            load_deployments,
            register_from_deployments,
        )

        register_from_deployments(load_deployments(), self)

    # --- Registration ---

    def register(self, registration: PoolRegistration) -> None:
        """Register a pool class for a specific (chain_id, factory) deployment.

        Identity (family, variant, kind) is auto-derived from the class unless
        overridden on the request. Deployment data (chain_id, factory,
        deployer, init_hash) is stored alongside for lookup.

        Args:
            registration: The typed registration request; see
                :class:`PoolRegistration` for field semantics.

        Raises:
            ValueError: If the factory is already registered for the given chain.

        """
        self._ensure_shipped_deployments()
        pool_class = registration.pool_class
        chain_id = registration.chain_id
        factory_address = registration.factory_address
        checksummed_factory = get_checksum_address(factory_address)

        key = (chain_id, factory_address)
        if key in self._entries:
            msg = f"Factory {factory_address} on chain {chain_id} is already registered."
            raise ValueError(msg)

        family = (
            registration.family if registration.family is not None else _derive_family(pool_class)
        )
        variant = (
            registration.variant
            if registration.variant is not None
            else getattr(pool_class, "variant", None)
        )
        _refuse_near_miss_variant(
            variant, family=family, chain_id=chain_id, factory_address=factory_address
        )
        kind = derive_kind(family, variant)

        self._entries[key] = _RegistryEntry(
            pool_class=pool_class,
            family=family,
            variant=variant,
            kind=kind,
            deployment=PoolDeploymentData(
                factory_address=checksummed_factory,
                deployer=(
                    registration.deployer if registration.deployer is not None else factory_address
                ),
                pool_init_hash=registration.pool_init_hash,
                implementation_address=registration.implementation_address,
            ),
            dex_identity=registration.dex_identity,
        )

        # Update reverse index: kind → descriptor. When multiple deployments
        # share the same kind (e.g. SushiswapV2 on multiple chains), the last
        # registration wins.
        self._kind_index[kind] = PoolTypeDescriptor(
            family=family,
            variant=variant,
            kind=kind,
            factory=checksummed_factory,
        )

    def unregister(self, *, chain_id: ChainId, factory_address: str) -> None:
        """Remove a previously-registered (chain_id, factory) entry.

        Used by tests to clean up after calling ``register()`` so the
        module-level singleton is not permanently polluted.

        Raises:
            KeyError: If no registration exists for the given key.

        """
        self._ensure_shipped_deployments()
        key = (chain_id, factory_address)
        removed = self._entries.pop(key, None)
        if removed is None:
            msg = f"No registration for factory {factory_address} on chain {chain_id}."
            raise KeyError(msg)
        # The kind index is last-wins: rebuild this kind's entry from the
        # remaining entries with the same kind, or drop it if none remain.
        if self._kind_index.get(removed.kind) is not None:
            same_kind = [e for e in self._entries.values() if e.kind == removed.kind]
            if same_kind:
                last = same_kind[-1]
                self._kind_index[removed.kind] = PoolTypeDescriptor(
                    family=last.family,
                    variant=last.variant,
                    kind=last.kind,
                    factory=last.deployment.factory_address,
                )
            else:
                del self._kind_index[removed.kind]

    def set_default_v2_class(self, pool_class: type[ConstantProductPool]) -> None:
        """Set the default V2 pool class when no factory-specific mapping exists."""
        self._default_v2_class = pool_class

    def set_default_v3_class(self, pool_class: type[ConcentratedLiquidityPool]) -> None:
        """Set the default V3 pool class when no factory-specific mapping exists."""
        self._default_v3_class = pool_class

    # --- Lookup ---

    def has_registration(self, chain_id: ChainId, factory_address: str) -> bool:
        """Whether a pool class is registered for (chain_id, factory).

        Returns:
            True if a registration exists, False otherwise.

        """
        self._ensure_shipped_deployments()
        return (chain_id, factory_address) in self._entries

    def get_class(
        self,
        chain_id: ChainId,
        factory_address: str,
    ) -> type[AbstractLiquidityPool] | None:
        """Get the pool class for (chain_id, factory).

        Returns None if no specific registration exists.

        Returns:
            The pool class, or None if not found.

        """
        self._ensure_shipped_deployments()
        entry = self._entries.get((chain_id, factory_address))
        if entry is not None:
            return entry.pool_class
        return None

    def get_v2_class(
        self,
        chain_id: ChainId,
        factory_address: str,
    ) -> type[ConstantProductPool] | None:
        """Get the V2 pool class for (chain_id, factory), with default fallback.

        Returns:
            The V2 pool class, or None if not found.

        """
        self._ensure_shipped_deployments()
        entry = self._entries.get((chain_id, factory_address))
        if entry is not None:
            # Entry's pool class satisfies ConstantProductPool structurally
            # (_derive_family validated the shape at registration), but the
            # registry stores it as `type[AbstractLiquidityPool]` because the
            # `family` override can be supplied independently of the class
            # shape. Cast to the narrowed protocol the caller expects.
            return cast("type[ConstantProductPool]", entry.pool_class)
        return self._default_v2_class

    def get_v3_class(
        self,
        chain_id: ChainId,
        factory_address: str,
    ) -> type[ConcentratedLiquidityPool] | None:
        """Get the V3 pool class for (chain_id, factory), with default fallback.

        Returns:
            The V3 pool class, or None if not found.

        """
        self._ensure_shipped_deployments()
        entry = self._entries.get((chain_id, factory_address))
        if entry is not None:
            # Entry's pool class satisfies ConcentratedLiquidityPool structurally
            # (_derive_family validated the shape at registration), but the
            # registry stores it as `type[AbstractLiquidityPool]` because the
            # `family` override can be supplied independently of the class
            # shape. Cast to the narrowed protocol the caller expects.
            return cast("type[ConcentratedLiquidityPool]", entry.pool_class)
        return self._default_v3_class

    def get_descriptor(self, chain_id: ChainId, factory_address: str) -> PoolTypeDescriptor | None:
        """Get the PoolTypeDescriptor for (chain_id, factory).

        Returns:
            The descriptor, or None if not found.

        """
        self._ensure_shipped_deployments()
        entry = self._entries.get((chain_id, factory_address))
        if entry is None:
            return None
        return PoolTypeDescriptor(
            family=entry.family,
            variant=entry.variant,
            kind=entry.kind,
            factory=entry.deployment.factory_address,
        )

    def get_v2_identity(self, chain_id: ChainId, factory_address: str) -> DexIdentity | None:
        """Get the DexIdentity preset for (chain_id, factory), or None.

        Returns None if no registration exists OR if the registration was made
        without a ``dex_identity`` (e.g. Aerodrome V2, not modelled yet).

        Returns:
            The DexIdentity preset, or None if not found / not set.

        """
        self._ensure_shipped_deployments()
        entry = self._entries.get((chain_id, factory_address))
        if entry is None:
            return None
        return entry.dex_identity

    def get_deployment(self, chain_id: ChainId, factory_address: str) -> PoolDeploymentData | None:
        """Get the deployment data for (chain_id, factory).

        Returns:
            The deployment data, or None if not found.

        """
        self._ensure_shipped_deployments()
        entry = self._entries.get((chain_id, factory_address))
        if entry is None:
            return None
        return entry.deployment

    def get_descriptor_by_kind(self, kind: str) -> PoolTypeDescriptor | None:
        """Get a PoolTypeDescriptor by its kind string.

        Used for DB lookups where the kind is known but the factory
        address is not. When multiple deployments share a kind, returns
        the descriptor from the last registration.

        Returns:
            The descriptor, or None if not found.

        """
        self._ensure_shipped_deployments()
        return self._kind_index.get(kind)

    # --- Introspection ---

    @property
    def registrations(
        self,
    ) -> dict[
        tuple[ChainId, str],
        tuple[type[AbstractLiquidityPool], PoolTypeDescriptor, PoolDeploymentData],
    ]:
        """A copy of all registrations."""
        self._ensure_shipped_deployments()
        return {
            key: (entry.pool_class, entry.descriptor, entry.deployment)
            for key, entry in self._entries.items()
        }


@dataclass(frozen=True)
class _RegistryEntry:
    """Internal storage for a single registration."""

    pool_class: type[AbstractLiquidityPool]
    family: PoolFamily
    variant: str | None
    kind: str
    deployment: PoolDeploymentData
    dex_identity: DexIdentity | None = None

    @property
    def descriptor(self) -> PoolTypeDescriptor:
        return PoolTypeDescriptor(
            family=self.family,
            variant=self.variant,
            kind=self.kind,
            factory=self.deployment.factory_address,
        )


# Module-level singleton
pool_type_registry = PoolTypeRegistry(load_shipped_deployments=True)
