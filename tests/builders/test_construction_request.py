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
