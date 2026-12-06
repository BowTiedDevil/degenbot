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
    KNOWN_VARIANT_SPELLINGS,
    PoolVariant,
    VariantTypoRelation,
    _verified_variant_members,
    classify_pool_variant,
    near_miss_variant_spelling,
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


# --- Near-miss spellings: the intake's suggestion source ---


@pytest.mark.parametrize(
    ("raw", "intended", "relation"),
    [
        # A known spelling with the wrong case or format.
        ("Aerodrome", "aerodrome", "case"),
        ("SushiSwap", "sushiswap", "case"),
        ("  aerodrome  ", "aerodrome", "case"),
        ("aerodrome-v2", "aerodrome", "family-suffix"),
        ("Aerodrome_V3", "aerodrome", "family-suffix"),
        ("Pancakeswap-v2", "pancakeswap", "family-suffix"),
        # A near-miss one edit off a known spelling.
        ("aerodrom", "aerodrome", "one-edit"),
        ("camelto", "camelot", "one-edit"),
        ("swapased", "swapbased", "one-edit"),
        ("sushiswaps", "sushiswap", "one-edit"),
        ("ballancer_stable", "balancer_stable", "one-edit"),
    ],
)
def test_a_near_miss_spelling_names_the_intended_variant(
    raw: str, intended: str, relation: str
) -> None:
    typo = near_miss_variant_spelling(raw)
    assert typo is not None
    assert typo.intended == intended
    assert typo.relation is VariantTypoRelation(relation)


@pytest.mark.parametrize("raw", list(KNOWN_VARIANT_SPELLINGS))
def test_a_known_spelling_is_never_a_near_miss(raw: str) -> None:
    # The suggestion source answers for typos only: the vocabulary's own
    # spellings are their own answer, and the suggestion table IS that
    # vocabulary (one owner, no second list).
    assert near_miss_variant_spelling(raw) is None


@pytest.mark.parametrize(
    "raw",
    ["mycustom", "unknown-dex", "my_dex_v2", "curve", "uniswap", "", "aerodromeswap"],
)
def test_an_open_set_spelling_carries_no_suggestion(raw: str) -> None:
    # The variant set is OPEN (ADR-085's <variant>_v2 kind grammar): a
    # third-party spelling no known variant is close to is data, and intake
    # admits it. Only a near-miss of a KNOWN spelling is a typo.
    assert near_miss_variant_spelling(raw) is None
