"""The one construction request: a resolved identity picks the family arm.

``request_for`` maps the resolver's ``(family, variant)`` answer onto the sealed
per-family constructor whose signature carries that family's required hints.
The unmodeled identity (a positively identified pool no construction arm
models) reaches the seam under its OWN name, so its refusal never lands on
another family's builder failure — the measured mislabel this vocabulary
exists to prevent.
"""

from __future__ import annotations

import inspect

import pytest

from degenbot.builders.construction import request_for
from degenbot.exceptions import DegenbotValueError
from degenbot.types.pool_type import PoolFamily, PoolVariant

_ADDRESS = "0x" + "11" * 20
_VAULT = "0x" + "33" * 20
_REGISTRIES = ["0x" + "44" * 20]


def test_unmodeled_identity_reaches_the_seam_under_its_own_name() -> None:
    request = request_for(
        _ADDRESS,
        family=PoolFamily.UNMODELED,
        variant=PoolVariant.UNRECOGNIZED,
        block=1,
        db=True,
        vault=_VAULT,
    )
    assert request.family == "unmodeled"


def test_resolved_identity_picks_the_family_constructor() -> None:
    v2 = request_for(_ADDRESS, family=PoolFamily.CONSTANT_PRODUCT, variant=None, block=1, db=True)
    assert (v2.family, v2.variant) == ("constant_product", None)

    # A third-party `<variant>_v2` fork (the kind grammar's open set) is the
    # generic constant-product arm's own case, not a fall-through.
    third_party = request_for(
        _ADDRESS,
        family=PoolFamily.CONSTANT_PRODUCT,
        variant=PoolVariant.UNRECOGNIZED,
        block=1,
        db=True,
    )
    assert (third_party.family, third_party.variant) == ("constant_product", None)

    # The canonical identity's SPELLED form is the same identity: the sentinel
    # takes the canonical arm rather than a fork's, and the request it builds is
    # the one `variant=None` builds.
    canonical_spelled = request_for(
        _ADDRESS,
        family=PoolFamily.CONSTANT_PRODUCT,
        variant=PoolVariant.UNISWAP,
        block=1,
        db=True,
    )
    assert (canonical_spelled.family, canonical_spelled.variant) == (v2.family, v2.variant)

    aerodrome = request_for(
        _ADDRESS,
        family=PoolFamily.CONSTANT_PRODUCT,
        variant=PoolVariant.AERODROME,
        block=1,
        db=True,
    )
    assert (aerodrome.family, aerodrome.variant) == ("constant_product", "aerodrome")

    cl = request_for(
        _ADDRESS,
        family=PoolFamily.CONCENTRATED_LIQUIDITY,
        variant=None,
        block=1,
        db=True,
        factories=["0x" + "22" * 20],
        invariant_version=2,
    )
    assert (cl.family, cl.factories, cl.invariant_version) == (
        "concentrated_liquidity",
        ["0x" + "22" * 20],
        2,
    )

    weighted = request_for(
        _ADDRESS, family=PoolFamily.WEIGHTED, variant=None, block=1, db=True, vault=_VAULT
    )
    assert (weighted.family, weighted.variant, weighted.vault) == (
        "weighted",
        "balancer_weighted",
        _VAULT,
    )

    stable = request_for(
        _ADDRESS,
        family=PoolFamily.STABLESWAP,
        variant=PoolVariant.BALANCER_STABLE,
        block=1,
        db=True,
        vault=_VAULT,
    )
    assert (stable.family, stable.variant, stable.vault) == (
        "stableswap",
        "balancer_stable",
        _VAULT,
    )

    curve = request_for(
        _ADDRESS,
        family=PoolFamily.STABLESWAP,
        variant=None,
        block=1,
        db=True,
        registries=["0x" + "44" * 20],
    )
    assert (curve.family, curve.registries) == ("stableswap", ["0x" + "44" * 20])


def test_an_open_set_spelling_rides_the_request_under_its_own_name() -> None:
    """The boundary keeps the identity a DB row typed, not just its class.

    A `<variant>_v2` kind the grammar admits is an identity, so the request
    carries that spelling to the seam instead of replacing it with the
    canonical null - otherwise the one place that could name the pool cannot.
    """
    request = request_for(
        _ADDRESS,
        family=PoolFamily.CONSTANT_PRODUCT,
        variant=PoolVariant.UNRECOGNIZED,
        block=1,
        db=True,
        spelling="mycustom",
    )

    assert (request.family, request.variant) == ("constant_product", "mycustom")


def test_a_typo_spelling_refuses_before_the_generic_arm() -> None:
    """A pre-existing typo kind names itself instead of building silently.

    The classifier answers UNRECOGNIZED for it (its value never carried the
    input), so without the raw spelling the constant-product arm cannot tell a
    typo from a third-party fork and builds the generic pool the typo meant to
    be a miss of.
    """
    with pytest.raises(DegenbotValueError) as excinfo:
        request_for(
            _ADDRESS,
            family=PoolFamily.CONSTANT_PRODUCT,
            variant=PoolVariant.UNRECOGNIZED,
            block=1,
            db=True,
            spelling="aerodrom",
        )

    message = excinfo.value.message or ""
    assert repr("aerodrom") in message
    assert repr("aerodrome") in message
    assert "one-edit" in message


def test_the_stableswap_refusal_names_the_raw_spelling() -> None:
    """The family that already refused now names what it refused.

    The refusal was on UNRECOGNIZED, whose value had discarded the input, so the
    operator read the word unrecognized instead of the spelling that reached the
    boundary.
    """
    with pytest.raises(DegenbotValueError) as excinfo:
        request_for(
            _ADDRESS,
            family=PoolFamily.STABLESWAP,
            variant=PoolVariant.UNRECOGNIZED,
            block=1,
            db=True,
            registries=_REGISTRIES,
            spelling="aerodrom",
        )

    message = excinfo.value.message or ""
    assert repr("aerodrom") in message
    assert "unrecognized" not in message


def test_the_raw_spelling_is_the_unclassified_input() -> None:
    """One classification point: the spelling is the RAW override, not a guess.

    `classify_pool_variant` stays the only raw-string -> variant conversion, so
    the spelling parameter is the verbatim override a descriptor stores; naming
    it is the boundary's job, re-classifying it is not.
    """
    parameters = inspect.signature(request_for).parameters
    assert parameters["spelling"].annotation == "str | None"
    assert parameters["spelling"].default is None


def test_a_required_family_hint_is_checked_where_the_family_is_chosen() -> None:
    with pytest.raises(DegenbotValueError):
        request_for(_ADDRESS, family=PoolFamily.WEIGHTED, variant=None, block=1, db=True)


def test_the_variant_hint_is_the_classified_variant() -> None:
    # `classify_pool_variant` is the ONE raw-string -> variant conversion
    # point, so the request takes its answer: a raw descriptor spelling never
    # reaches this function.
    annotation = inspect.signature(request_for).parameters["variant"].annotation
    assert annotation == "PoolVariant | None"


def test_a_variant_of_another_family_is_refused() -> None:
    # Exhaustive arms: a known spelling the family cannot build is a refusal,
    # never the family's default request.
    with pytest.raises(DegenbotValueError, match="balancer_stable"):
        request_for(
            _ADDRESS,
            family=PoolFamily.CONSTANT_PRODUCT,
            variant=PoolVariant.BALANCER_STABLE,
            block=1,
            db=True,
        )
    with pytest.raises(DegenbotValueError, match="balancer_weighted"):
        request_for(
            _ADDRESS,
            family=PoolFamily.STABLESWAP,
            variant=PoolVariant.BALANCER_WEIGHTED,
            block=1,
            db=True,
            vault=_VAULT,
            registries=_REGISTRIES,
        )
    # The canonical sentinel is a KNOWN spelling, so a family that cannot build
    # it refuses by name instead of defaulting to the family's own arm.
    with pytest.raises(DegenbotValueError, match="uniswap"):
        request_for(
            _ADDRESS,
            family=PoolFamily.STABLESWAP,
            variant=PoolVariant.UNISWAP,
            block=1,
            db=True,
            registries=_REGISTRIES,
        )


def test_an_unrecognized_stableswap_variant_refuses_the_request() -> None:
    # The documented refusal path (ADR-021: classify or raise, never guess): a
    # stableswap identity this process cannot classify must not build the
    # Curve request the family defaults to.
    with pytest.raises(DegenbotValueError, match="unrecognized"):
        request_for(
            _ADDRESS,
            family=PoolFamily.STABLESWAP,
            variant=PoolVariant.UNRECOGNIZED,
            block=1,
            db=True,
            registries=_REGISTRIES,
        )
    with pytest.raises(DegenbotValueError, match="aerodrom"):
        request_for(
            _ADDRESS,
            family=PoolFamily.STABLESWAP,
            variant="aerodrom",
            block=1,
            db=True,
            registries=_REGISTRIES,
        )
