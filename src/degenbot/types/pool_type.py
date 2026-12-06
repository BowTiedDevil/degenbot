"""PoolFamily and kind enums for pool type resolution.

The pool-variant vocabulary has ONE owner: :func:`degenbot._ffi.pool_variant_spellings`
(the core's `KNOWN_POOL_VARIANTS`). :class:`PoolVariant`'s members are declared
here because the type checker reads a class body, never a runtime mint, and this
module REFUSES to import unless those members are exactly the core's exported
table plus the local `UNRECOGNIZED` sentinel — the parity is live, so a
hand-kept twin cannot drift.
"""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum, StrEnum
from typing import TYPE_CHECKING

from degenbot._ffi import pool_variant_spellings

if TYPE_CHECKING:
    from collections.abc import Iterable

    from degenbot.types.chain import ChecksummedAddress


class PoolFamily(Enum):
    """The mathematical family governing swap pricing.

    Used for pool type identification (build_pool dispatch, DB kind derivation).
    Each DEX pool class belongs to exactly one family.
    """

    CONSTANT_PRODUCT = "constant_product"  # V2-family
    CONCENTRATED_LIQUIDITY = "concentrated_liquidity"  # V3-family
    STABLESWAP = "stableswap"  # Curve V1-family
    WEIGHTED = "weighted"  # Balancer weighted
    # A positively identified DEX identity whose pricing family the engine does
    # not model: a Balancer Vault pool (`getPoolId()` answered) that is neither
    # weighted nor stable — a linear pool, a boosted pool's linear constituent,
    # a gyro/quant-amm shape. The family exists so the identity reaches the
    # construction switchboard, which refuses it under its own name; no pool
    # class and no registered pool ever belong to it.
    UNMODELED = "unmodeled"


#: The KNOWN variant spellings, in the core's order — READ from the one owner
#: (:func:`degenbot._ffi.pool_variant_spellings`), never re-declared here.
KNOWN_VARIANT_SPELLINGS: tuple[str, ...] = tuple(pool_variant_spellings())


class PoolVariant(StrEnum):
    """The KNOWN pool-variant vocabulary — an intentionally OPEN set.

    The variant is the DEX identity string carried on
    :class:`PoolTypeDescriptor` and persisted into the DB ``kind`` (via
    :func:`derive_kind`). Third-party DEXes register their own spellings
    (``PoolRegistration.variant``, the ``variant`` key of deployments.json
    overlays), so the set cannot be closed: unknown strings surface as
    ``UNRECOGNIZED`` at the conversion point
    (:func:`classify_pool_variant`) and raise loudly at the decision points
    that must act on variant semantics — never silently guessed. A spelling
    close enough to a KNOWN one to be a miss of it never gets that far: the
    registration intake refuses it by name through
    :func:`near_miss_variant_spelling`, so a typo cannot mint a DB kind of its
    own.

    Members enumerate the variants shipped in this repository; the spelling
    table itself is owned by the core and checked against it at import (see
    :data:`KNOWN_VARIANT_SPELLINGS`).
    """

    #: The canonical Uniswap identity, spelled. A SENTINEL, not a DEX override:
    #: it names the identity ``variant = None`` already carries, so both render
    #: one kind (``derive_kind``) and both take the one canonical construction
    #: arm. Listing it in the vocabulary is what makes a case drift or a one-edit
    #: miss of it a refused typo instead of an open-set spelling that mints a
    #: kind of its own.
    UNISWAP = "uniswap"
    BALANCER_STABLE = "balancer_stable"
    BALANCER_WEIGHTED = "balancer_weighted"
    BALANCER_UNMODELED = "balancer_unmodeled"
    AERODROME = "aerodrome"
    CAMELOT = "camelot"
    PANCAKESWAP = "pancakeswap"
    SUSHISWAP = "sushiswap"
    SWAPBASED = "swapbased"
    UNRECOGNIZED = "unrecognized"


def _verified_variant_members(exported: Iterable[str]) -> None:
    """Refuse a variant table the declared members do not match.

    Args:
        exported: The core's spelling table, as exported.

    Raises:
        RuntimeError: If the table and the declared members disagree — a stale
            binding, a spelling added on one side only, or a duplicated
            spelling. Never guesses which side is right.

    """
    spellings = tuple(exported)
    core = set(spellings)
    declared = {member.value for member in PoolVariant} - {PoolVariant.UNRECOGNIZED.value}
    if core == declared and len(core) == len(spellings):
        return
    msg = (
        "PoolVariant has drifted from the core's pool_variant_spellings: "
        f"declared-only {sorted(declared - core)}, core-only {sorted(core - declared)}"
    )
    raise RuntimeError(msg)


_verified_variant_members(KNOWN_VARIANT_SPELLINGS)


#: The vault-dependent variants: they REQUIRE a factory registration and have
#: no default pool class.
BALANCER_VARIANTS = frozenset(
    {PoolVariant.BALANCER_STABLE, PoolVariant.BALANCER_WEIGHTED},
)


def classify_pool_variant(variant: VariantOverride) -> PoolVariant | None:
    """Classify one raw variant string into the variant taxonomy — the ONE conversion point.

    Args:
        variant: The descriptor's raw variant string, or ``None`` for the
            canonical Uniswap / no-variant identity.

    Returns:
        ``None`` for ``None`` input, the matching :class:`PoolVariant` member
        for a known spelling (including ``PoolVariant.UNISWAP``, the canonical
        identity's sentinel), or ``PoolVariant.UNRECOGNIZED`` for an open-set
        string this process does not know.

    """
    if variant is None:
        return None
    try:
        return PoolVariant(variant)
    except ValueError:
        return PoolVariant.UNRECOGNIZED


class VariantTypoRelation(StrEnum):
    """How a rejected variant spelling is close to a known one.

    The relation is part of the refusal, so an operator reads *why* the
    spelling was read as a miss instead of as an open-set name.
    """

    CASE = "case"
    FAMILY_SUFFIX = "family-suffix"
    ONE_EDIT = "one-edit"


@dataclass(frozen=True, slots=True)
class VariantSpellingTypo:
    """A raw spelling that is a near-miss of a KNOWN variant spelling."""

    intended: str
    relation: VariantTypoRelation


#: The suffixes :func:`derive_kind` appends to a variant, so a spelling that
#: carries one names the bare variant it was meant to be.
_FAMILY_SUFFIXES: tuple[str, ...] = ("_v2", "-v2", "_v3", "-v3")


def _strip_family_suffix(spelling: str) -> str:
    for suffix in _FAMILY_SUFFIXES:
        if spelling.endswith(suffix):
            return spelling[: -len(suffix)]
    return spelling


#: A transposition is one adjacent pair swapped, i.e. two mismatched sites.
_SWAPPED_PAIR = 2


def _one_edit_apart(candidate: str, known: str) -> bool:
    """Whether exactly one edit separates two spellings.

    Returns:
        True when a single insertion, deletion, substitution, or adjacent swap
        separates them, False otherwise.

    """
    if abs(len(candidate) - len(known)) > 1:
        return False
    if len(candidate) == len(known):
        differing = [
            index
            for index, (one, other) in enumerate(zip(candidate, known, strict=True))
            if one != other
        ]
        if len(differing) == 1:
            return True
        if len(differing) != _SWAPPED_PAIR:
            return False
        first, second = differing
        return (
            second == first + 1
            and candidate[first] == known[second]
            and candidate[second] == known[first]
        )
    shorter, longer = sorted((candidate, known), key=len)
    skipped = False
    i = j = 0
    while i < len(shorter) and j < len(longer):
        if shorter[i] != longer[j]:
            if skipped:
                return False
            skipped = True
            j += 1
            continue
        i += 1
        j += 1
    return True


def near_miss_variant_spelling(variant: str) -> VariantSpellingTypo | None:
    """Name the known variant a raw spelling is a near-miss of — the ONE suggestion source.

    The suggestion table IS :data:`KNOWN_VARIANT_SPELLINGS` (the core's export),
    so a suggestion can never name a spelling this process does not model, and
    the vocabulary has no second hand-kept list to drift from. Three relations
    are close enough to be a miss of a known spelling, checked in this order:

    - ``case`` — the spelling is a known one after trimming and lowercasing.
    - ``family-suffix`` — … and after dropping the ``_v2`` / ``_v3`` suffix
      :func:`derive_kind` appends anyway.
    - ``one-edit`` — … and one insertion, deletion, substitution, or adjacent
      swap away from a known one (the known spellings are pairwise two or more
      edits apart, so the answer is unambiguous).

    Args:
        variant: The raw spelling as a human or config wrote it.

    Returns:
        The intended known spelling and the relation that exposed the miss, or
        ``None`` for a known spelling and for an open-set spelling no known
        variant is close to — those are structured data, not typos.

    """
    if variant in KNOWN_VARIANT_SPELLINGS:
        return None
    normalized = variant.strip().lower()
    for known in KNOWN_VARIANT_SPELLINGS:
        if normalized == known:
            return VariantSpellingTypo(intended=known, relation=VariantTypoRelation.CASE)
    bare = _strip_family_suffix(normalized)
    for known in KNOWN_VARIANT_SPELLINGS:
        if bare == known:
            return VariantSpellingTypo(intended=known, relation=VariantTypoRelation.FAMILY_SUFFIX)
    for known in KNOWN_VARIANT_SPELLINGS:
        if _one_edit_apart(normalized, known):
            return VariantSpellingTypo(intended=known, relation=VariantTypoRelation.ONE_EDIT)
    return None


#: A descriptor's DEX-identity override, carried verbatim from the registration
#: or ``deployments.json`` row.
#:
#: ``None`` is the **canonical Uniswap identity** — no DEX override to apply —
#: and ``derive_kind`` renders it as ``uniswap_v2`` / ``uniswap_v3``. The string
#: ``"uniswap"`` is that identity's SPELLED form: a stored override a config may
#: carry verbatim, classified as ``PoolVariant.UNISWAP`` (the sentinel), deriving
#: the same kind and taking the same construction arm — one identity with two
#: spellings, never two species. Read it through :func:`classify_pool_variant`,
#: the one conversion point, instead of comparing raw strings.
type VariantOverride = str | None


@dataclass(frozen=True)
class PoolTypeDescriptor:
    """Describes the resolved type of a pool.

    Produced by the type resolver, consumed by the dispatch in build_pool.
    """

    family: PoolFamily
    #: ``"sushiswap"``, ``"camelot"``, ``"aerodrome"``, …; ``None`` is the
    #: canonical Uniswap identity (see :data:`VariantOverride`).
    variant: VariantOverride
    kind: str  # DB polymorphic type: "uniswap_v2", "sushiswap_v3", etc.
    factory: ChecksummedAddress | None


def derive_kind(family: PoolFamily, variant: VariantOverride) -> str:
    """Derive the DB kind string from family + variant.

    Examples:
        CONSTANT_PRODUCT + None → "uniswap_v2"
        CONCENTRATED_LIQUIDITY + "sushiswap" → "sushiswap_v3"
        CONSTANT_PRODUCT + "camelot" → "camelot_v2"
        STABLESWAP + None → "stableswap"

    Returns:
        The computed value.

    """
    if family == PoolFamily.STABLESWAP:
        return variant if variant is not None else "stableswap"
    if family == PoolFamily.WEIGHTED:
        return variant if variant is not None else "weighted"
    if family == PoolFamily.UNMODELED:
        # The identity's own spelling is the only kind an unmodeled family can
        # carry; nothing registers under it.
        return variant if variant is not None else "unmodeled"
    suffix = "v2" if family == PoolFamily.CONSTANT_PRODUCT else "v3"
    if variant is None:
        return f"uniswap_{suffix}"
    return f"{variant}_{suffix}"
