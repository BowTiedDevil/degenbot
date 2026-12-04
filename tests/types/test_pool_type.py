"""degenbot.types.pool_type — the pool-variant taxonomy conversion.

Pins :func:`classify_pool_variant`, the ONE raw-string → :class:`PoolVariant`
conversion point: ``None`` passes through (the canonical Uniswap identity),
every shipped spelling maps to its member, and the open-set contract surfaces
an unknown spelling (e.g. a third-party overlay registration) as
``UNRECOGNIZED`` rather than guessing.
"""

from __future__ import annotations

import pytest

from degenbot.types.pool_type import (
    BALANCER_VARIANTS,
    PoolVariant,
    _verified_variant_members,
    classify_pool_variant,
)
from tests.helpers.seam import pool_variant_spellings


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        (None, None),
        ("balancer_stable", PoolVariant.BALANCER_STABLE),
        ("balancer_weighted", PoolVariant.BALANCER_WEIGHTED),
        ("balancer_unmodeled", PoolVariant.BALANCER_UNMODELED),
        ("aerodrome", PoolVariant.AERODROME),
        ("camelot", PoolVariant.CAMELOT),
        ("pancakeswap", PoolVariant.PANCAKESWAP),
        ("sushiswap", PoolVariant.SUSHISWAP),
        ("swapbased", PoolVariant.SWAPBASED),
    ],
)
def test_classify_passes_none_through_and_maps_known_spellings(
    raw: str | None, expected: PoolVariant | None
) -> None:
    assert classify_pool_variant(raw) is expected


@pytest.mark.parametrize("raw", ["mycustom", "unknown-dex", "SushiSwap", ""])
def test_classify_surfaces_unknown_spellings_as_unrecognized(raw: str) -> None:
    # The set is intentionally OPEN: an unregistered spelling (a third-party
    # overlay variant, a case drift) is UNRECOGNIZED, not an error and not a
    # guess. Decision points that must act on variant semantics raise on it.
    assert classify_pool_variant(raw) is PoolVariant.UNRECOGNIZED


def test_the_known_spellings_are_the_core_export() -> None:
    # One owner: the core's exported spelling table. The members are declared
    # here for the type checker, and the module refuses to import unless they
    # are exactly that table plus the local `UNRECOGNIZED` sentinel — a
    # silent hand-kept twin cannot ship.
    exported = tuple(pool_variant_spellings())
    assert exported
    assert len(set(exported)) == len(exported)
    assert "unrecognized" not in exported
    assert {member.value for member in PoolVariant} - {"unrecognized"} == set(exported)


def test_a_divergent_spelling_table_refuses_at_import() -> None:
    # The parity check is a gate, not a vacuous assert: a table the declared
    # members do not match raises instead of letting the twin drift.
    with pytest.raises(RuntimeError, match="drifted"):
        _verified_variant_members(("aerodrome", "a_spelling_no_member_declares"))
    with pytest.raises(RuntimeError, match="drifted"):
        _verified_variant_members(())


def test_balancer_variants_are_exactly_the_vault_dependent_pair() -> None:
    # The variants that REQUIRE a factory registration (no default class).
    assert (
        frozenset({
            PoolVariant.BALANCER_STABLE,
            PoolVariant.BALANCER_WEIGHTED,
        })
        == BALANCER_VARIANTS
    )


def test_the_unmodeled_variant_is_not_a_registerable_balancer_variant() -> None:
    # No construction arm models an unmodeled Balancer pool, so it never
    # reaches a factory registration: the construction switchboard refuses it
    # under its own name. It must therefore stay outside the vault-dependent
    # set, whose members require a factory row and have no default class.
    assert PoolVariant.BALANCER_UNMODELED not in BALANCER_VARIANTS


def test_unrecognized_is_not_vault_dependent() -> None:
    # UNRECOGNIZED must fall into the loud unknown-variant arm at the decision
    # points, never the Balancer-registration arm.
    assert PoolVariant.UNRECOGNIZED not in BALANCER_VARIANTS
