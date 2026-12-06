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
from degenbot.types.pool_type import PoolFamily, PoolVariant, near_miss_variant_spelling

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
    spelling: str | None = None,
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
        spelling: The identity's RAW variant override, carried so a refusal can
            name what reached the boundary (the classified variant's value
            cannot: ``UNRECOGNIZED`` is the same value for every spelling this
            process does not know). ``None`` when the caller has no override.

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
                | PoolVariant.UNISWAP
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
                # keeps a new spelling from silently inheriting this arm; the
                # canonical sentinel sits beside `None` because it IS that
                # identity, spelled. An unclassified identity carries its RAW
                # spelling to the seam, and a spelling that is a miss of a KNOWN
                # one is a typo: it refuses here instead of taking this arm.
                return PoolConstructionRequest.v2(
                    address,
                    factory=factory,
                    block=block,
                    db=db,
                    variant=(
                        _unclassified_spelling(spelling, family)
                        if variant is PoolVariant.UNRECOGNIZED
                        else None
                    ),
                )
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
                return _refuse_variant(family, variant, spelling=spelling)

    msg = f"construct_pool: the {family.value!r} family has no construction arm"
    raise DegenbotValueError(message=msg)  # pragma: no cover - exhaustiveness guard


def _refuse_variant(
    family: PoolFamily,
    variant: PoolVariant | None,
    *,
    spelling: str | None = None,
) -> NoReturn:
    """Refuse a variant the family has no construction arm for.

    Args:
        family: The family the request would have built.
        variant: The CLASSIFIED variant the resolver answered.
        spelling: The identity's RAW variant override, when the caller has one.

    Raises:
        DegenbotValueError: Always. The spelling is named, so the caller can
            tell a typo from a spelling this build does not model.

    """
    if variant is PoolVariant.UNRECOGNIZED:
        # The classified value discarded the input, so the RAW spelling is the
        # only thing that can name what reached the boundary.
        named = variant.value if spelling is None else spelling
        msg = (
            f"construct_pool: the {family.value!r} family cannot classify variant "
            f"{named!r}; refusing the family's default construction arm"
        )
        raise DegenbotValueError(message=msg)
    named = variant.value if isinstance(variant, PoolVariant) else variant
    msg = f"construct_pool: {family.value!r} has no construction arm for variant {named!r}"
    raise DegenbotValueError(message=msg)


def _unclassified_spelling(spelling: str | None, family: PoolFamily) -> str | None:
    """Answer the raw spelling an unclassified identity carries to the seam.

    A spelling no known variant is close to is data (the open set), so it rides
    the request verbatim. One close enough to be a miss of a KNOWN variant is a
    typo, and it refuses here — naming itself and the variant it was meant to be
    — instead of taking the family's generic construction arm.

    Args:
        spelling: The identity's RAW variant override.
        family: The family the request would have built.

    Returns:
        The spelling to carry, or ``None`` when the boundary was given none.

    Raises:
        DegenbotValueError: When the spelling is a near-miss of a known one.

    """
    if spelling is None:
        return None
    typo = near_miss_variant_spelling(spelling)
    if typo is None:
        return spelling
    msg = (
        f"construct_pool: the {family.value!r} family was handed the variant spelling "
        f"{spelling!r}, a {typo.relation} near-miss of the known variant "
        f"{typo.intended!r}; refusing the family's generic construction arm"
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
