"""The construction request vocabulary (ADR-085 D2/D3).

`PoolConstructionRequest` is the seam's ONE construction input: the resolved
`(family, variant)` identity plus the family's hints, as a value. It is
re-exported from the Rust core verbatim — the request has no Python twin to
translate to, and a wrapper class would only give the same value two names.

`request_for` is the one place the resolved identity picks a family constructor:
the pyclass exposes a sealed constructor per family (so a family's required hints
are arguments rather than runtime checks), and this module maps the identity the
resolver answered onto the matching one.

The variant arrives CLASSIFIED (`PoolVariant | None`, the answer of
`classify_pool_variant`) and every arm matches it exhaustively: a spelling the
family cannot build refuses loudly instead of taking the family's default arm,
which is how a misspelled Aerodrome or Balancer identity used to build the wrong
request silently.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from degenbot._ffi import PoolConstructionRequest
from degenbot.exceptions import DegenbotValueError
from degenbot.types.pool_type import PoolFamily, PoolVariant

if TYPE_CHECKING:
    from collections.abc import Iterable
    from typing import NoReturn

__all__ = ["PoolConstructionRequest", "request_for"]


def request_for(  # ruff: ignore[too-many-arguments, too-many-return-statements] - one arm per sealed family; each family's required hints are arguments by design
    address: str,
    *,
    family: PoolFamily,
    variant: PoolVariant | None,
    block: int | None,
    db: bool,
    factories: Iterable[str] = (),
    registries: Iterable[str] = (),
    vault: str | None = None,
    invariant_version: int | None = None,
    factory: str | None = None,
) -> PoolConstructionRequest:
    """Build the family-tagged request for a resolved identity.

    The `(family, variant)` pair is the resolver's answer, never a subclass test:
    this maps it onto the constructor whose signature carries that family's
    required hints. `factory` is the resolved identity's factory — the route
    and the build consume it instead of issuing a second `factory()` read.

    Args:
        address: The pool address to construct.
        family: The resolved pricing family.
        variant: The CLASSIFIED variant (`classify_pool_variant`'s answer), or
            `None` for the canonical no-variant identity.
        block: The snapshot block, or `None` for the current head.
        db: Whether a DB liquidity map may seed the construction.
        factories: The V3 route's factory rungs.
        registries: The Curve registries the LP-token and metapool lookups
            consult.
        vault: The Balancer Vault address the Vault-settled families require.
        invariant_version: The Balancer stable invariant version, when pinned.
        factory: The resolved identity's factory.

    Returns:
        The request the one construction verb consumes.

    Raises:
        DegenbotValueError: If the family needs a hint the caller did not supply,
            the family has no construction arm, or the variant is one the family
            cannot build.

    """
    if family is PoolFamily.UNMODELED:
        # The refusal-only identity: the request reaches the seam so the
        # refusal names this family, never another arm's builder failure.
        return PoolConstructionRequest.unmodeled(address, block=block, db=db)

    if family is PoolFamily.CONSTANT_PRODUCT:
        match variant:
            case PoolVariant.AERODROME:
                return PoolConstructionRequest.aerodrome_v2(
                    address, factory=factory, block=block, db=db
                )
            case (
                None
                | PoolVariant.CAMELOT
                | PoolVariant.PANCAKESWAP
                | PoolVariant.SUSHISWAP
                | PoolVariant.SWAPBASED
                | PoolVariant.UNRECOGNIZED
            ):
                # The generic constant-product arm is variant-agnostic: the DEX
                # spelling refines the registered identity core-side, and the
                # open-set case is the third-party `<variant>_v2` fork the kind
                # grammar admits (ADR-085). Naming every member here is what
                # keeps a new spelling from silently inheriting this arm.
                return PoolConstructionRequest.v2(address, factory=factory, block=block, db=db)
            case _:
                return _refuse_variant(family, variant)

    if family is PoolFamily.CONCENTRATED_LIQUIDITY:
        return PoolConstructionRequest.concentrated_liquidity(
            address,
            factories=list(factories) or None,
            invariant_version=invariant_version,
            factory=factory,
            block=block,
            db=db,
        )

    if family is PoolFamily.WEIGHTED:
        return PoolConstructionRequest.weighted(
            address, _required_vault(family, vault), block=block, db=db
        )

    if family is PoolFamily.STABLESWAP:
        match variant:
            case PoolVariant.BALANCER_STABLE:
                return PoolConstructionRequest.balancer_stable(
                    address, _required_vault(family, vault), block=block, db=db
                )
            case None:
                return PoolConstructionRequest.curve(address, [*registries], block=block, db=db)
            case _:
                # The family default is ONE protocol's math (Curve's), so an
                # identity this process cannot classify must refuse rather than
                # masquerade as generic Curve (ADR-021: classify or raise).
                return _refuse_variant(family, variant)

    msg = f"construct_pool: the {family.value!r} family has no construction arm"
    raise DegenbotValueError(message=msg)  # pragma: no cover - exhaustiveness guard


def _refuse_variant(family: PoolFamily, variant: PoolVariant | None) -> NoReturn:
    """Refuse a variant the family has no construction arm for.

    Raises:
        DegenbotValueError: Always. The spelling is named, so the caller can
            tell a typo from a spelling this build does not model.

    """
    spelling = variant.value if isinstance(variant, PoolVariant) else variant
    if variant is PoolVariant.UNRECOGNIZED:
        msg = (
            f"construct_pool: the {family.value!r} family cannot classify variant "
            f"{spelling!r}; refusing the family's default construction arm"
        )
    else:
        msg = (
            f"construct_pool: the {family.value!r} family has no construction arm "
            f"for variant {spelling!r}"
        )
    raise DegenbotValueError(message=msg)


def _required_vault(family: PoolFamily, vault: str | None) -> str:
    """Resolve the Vault hint shared by the Vault-settled families.

    Returns:
        The configured Vault address.

    Raises:
        DegenbotValueError: If the family requires a Vault and none was supplied.

    """
    if vault is None:
        msg = f"construct_pool: the {family.value!r} family requires a Vault address"
        raise DegenbotValueError(message=msg)
    return vault
