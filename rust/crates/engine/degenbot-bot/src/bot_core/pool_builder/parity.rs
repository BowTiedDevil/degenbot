//! The construction identity-parity guard.
//!
//! A fresh construction MINTS an identity at the build site and echoes it to
//! the driver, which wraps the registered handle. The two must agree: the echo
//! is what the driver trusts, and the registered identity is what every later
//! read observes. This module is the guard's core-side home — the enforcement
//! lives where the identity is minted, so a mismatched construction is refused
//! before the echo ever crosses the FFI seam. The driver's return-surface
//! checks stay as a redundant cross-seam assertion, never the sole protection.
//!
//! A divergence is a core/driver seam bug (the echoed handle would disagree
//! with shared state), refused LOUD rather than silently returned.
//!
//! The module also owns the shared `CREATE2` / EIP-1167 identity verify the
//! register path and the build path both consume (ADR-077 D3), so an
//! identity mismatch has one verdict and one shape whichever door reached it.

use alloy::primitives::Address;
use degenbot_substrate::state_lock::LockSite;
use degenbot_substrate::BotState;
use degenbot_uniswap::deployments::{AddressMismatch, AddressRefusal, Unverifiable};

pub use degenbot_uniswap::deployments::IdentityStanding;

use crate::bot_core::Bot;

/// The construction identity-parity refusal — the ONE verdict the register
/// path and the build path both consume (ADR-077 D3).
///
/// A recomputed, minted, or echoed identity that disagrees with the declared
/// or registered one is the SAME fact whichever entry raised it: the register
/// path's `CREATE2` recomputation, the builder's `CREATE2` check, and the
/// minted-vs-registered guard below all answer with this type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityDivergence {
    /// A `CREATE2` / EIP-1167 recomputation disagreed with the declared
    /// address. Display is the source rendering verbatim, so the register
    /// path's historical `ValueError` text is unchanged.
    #[error(transparent)]
    Create2(AddressMismatch),
    /// The deployment table holds no derivation for this `(chain, factory)`, so
    /// the declared address could not be checked at all. The guard refuses
    /// rather than reporting a verification it never performed.
    #[error(transparent)]
    Unverifiable(Unverifiable),
    /// A freshly minted construction identity disagreed with the identity the
    /// registry of record holds for the just-registered pool.
    #[error("construction identity parity violated for {address}: {detail}")]
    MintedVsRegistered {
        /// The pool the divergence concerns (the minted echo's address).
        address: Address,
        /// The field-by-field divergence, for the shell's diagnostic message.
        detail: String,
    },
}

impl IdentityDivergence {
    /// The one translation from a deployment-table refusal to the parity
    /// verdict the register path and the build path both consume.
    #[must_use]
    pub fn from_refusal(refusal: AddressRefusal) -> Self {
        match refusal {
            AddressRefusal::Mismatch(mismatch) => Self::Create2(mismatch),
            AddressRefusal::Unverifiable(unverifiable) => Self::Unverifiable(unverifiable),
        }
    }
}

// ── The shared `CREATE2` identity verify ────────────────────────────────────
//
// The register path (`Bot::register_v2/v3/aerodrome_pool`) and the build path
// (`builder::build_v2/v3/aerodrome_v2`) both recompute a pool's `CREATE2` /
// EIP-1167 identity against the shipped deployment row and refuse a
// divergence. The recompute itself lives in the deployment tables, and the
// standing crosses from the table's own guard — this module holds NO admission
// policy and mints no standing. These wrappers are the ONE verdict both entries
// consume (ADR-077 D3): the ONE translation of a guard's refusal into the
// parity vocabulary, so an identity mismatch has one shape whichever door
// reached it.

/// Recompute the V2 `CREATE2` address and refuse a divergence.
///
/// # Errors
///
/// [`IdentityDivergence::Create2`] when the declared address disagrees with
/// the recomputed one. A `(chain_id, factory)` whose resolution answers an
/// unverified init-hash provenance (no shipped row, or a row with no
/// address-derived identity) has nothing to check the declared address against:
/// the guard itself answers ASSUMED where the declaration is admitted as an
/// assumed identity (the documented mainnet default on the chains it is
/// truthful on, and the offline placeholder) and the refusal everywhere else.
/// An EIP-1167 clone row is checked by its own guard
/// (`verify_aerodrome_*_pool_address`), not this one.
pub fn verify_v2_create2(
    chain_id: u64,
    factory: Address,
    address: Address,
    token0: Address,
    token1: Address,
) -> Result<IdentityStanding, IdentityDivergence> {
    degenbot_uniswap::deployments::verify_v2_pool_address(
        chain_id, factory, address, token0, token1,
    )
    .map_err(IdentityDivergence::from_refusal)
}

/// Recompute the V3 `CREATE2` address (the salt includes the fee) and refuse
/// a divergence. The V3 twin of [`verify_v2_create2`], including its assumed
/// admission of the documented mainnet default.
///
/// # Errors
///
/// [`IdentityDivergence::Create2`] on a verified mismatch,
/// [`IdentityDivergence::Unverifiable`] when the row cannot derive one and the
/// chain admits no assumed default.
pub fn verify_v3_create2(
    chain_id: u64,
    factory: Address,
    address: Address,
    token0: Address,
    token1: Address,
    fee: u32,
) -> Result<IdentityStanding, IdentityDivergence> {
    degenbot_uniswap::deployments::verify_v3_pool_address(
        chain_id, factory, address, token0, token1, fee,
    )
    .map_err(IdentityDivergence::from_refusal)
}

/// Recompute the Aerodrome V2 EIP-1167 address (deployer + implementation +
/// the `stable` flag's salt) and refuse a divergence.
///
/// The clone families carry NO assumed derivation on any chain: the shipping
/// row is what names the implementation to clone, so an unshipped
/// `(chain, factory)` has nothing to derive the declared address from, and the
/// declaration is refused — never admitted as an assumed identity, the offline
/// placeholder included.
///
/// # Errors
///
/// [`IdentityDivergence::Create2`] on a verified mismatch,
/// [`IdentityDivergence::Unverifiable`] when no shipped row names the
/// `(chain, factory)` or the row names no clone implementation.
pub fn verify_aerodrome_v2_create2(
    chain_id: u64,
    factory: Address,
    address: Address,
    token0: Address,
    token1: Address,
    stable: bool,
) -> Result<IdentityStanding, IdentityDivergence> {
    degenbot_uniswap::deployments::verify_aerodrome_v2_pool_address(
        chain_id, factory, address, token0, token1, stable,
    )
    .map_err(IdentityDivergence::from_refusal)
}

/// Recompute the V3 EIP-1167 clone address (the `implementation_address` +
/// `tick_spacing` salt the Aerodrome Slipstream rows deploy) and refuse a
/// divergence.
///
/// The V3 twin of [`verify_aerodrome_v2_create2`]: a clone identity no
/// shipped row can derive is refused, never assumed.
///
/// # Errors
///
/// [`IdentityDivergence::Create2`] on a verified mismatch,
/// [`IdentityDivergence::Unverifiable`] when no shipped row names the
/// `(chain, factory)` or the row names no clone implementation.
pub fn verify_aerodrome_v3_create2(
    chain_id: u64,
    factory: Address,
    address: Address,
    token0: Address,
    token1: Address,
    tick_spacing: i32,
) -> Result<IdentityStanding, IdentityDivergence> {
    degenbot_uniswap::deployments::verify_aerodrome_v3_pool_address(
        chain_id,
        factory,
        address,
        token0,
        token1,
        tick_spacing,
    )
    .map_err(IdentityDivergence::from_refusal)
}

/// The V3 identity check that picks the derivation the row itself names: a
/// standard CREATE2 row verifies against the token + fee salt, an EIP-1167
/// clone row (the Aerodrome Slipstream deployments) against its implementation
/// + tick-spacing derivation. One entry, so a clone pool is never handed to a
///   salt its row cannot produce.
///
/// # Errors
///
/// [`IdentityDivergence`] for a verified mismatch, or when neither derivation
/// can check the declaration.
pub fn verify_v3_or_clone_create2(
    chain_id: u64,
    factory: Address,
    address: Address,
    token0: Address,
    token1: Address,
    fee: u32,
    tick_spacing: i32,
) -> Result<IdentityStanding, IdentityDivergence> {
    if degenbot_uniswap::deployments::implementation_address(chain_id, factory).is_some() {
        verify_aerodrome_v3_create2(chain_id, factory, address, token0, token1, tick_spacing)
    } else {
        verify_v3_create2(chain_id, factory, address, token0, token1, fee)
    }
}

/// The address-keyed construction identity `(token0, token1, address)` — the
/// echo shape of the V2 / V3 / Aerodrome families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressIdentity {
    /// The pool's first token.
    pub token0: Address,
    /// The pool's second token.
    pub token1: Address,
    /// The pool contract address.
    pub address: Address,
}

/// Refuse an address-keyed identity that diverges from the registered one.
///
/// # Errors
///
/// [`IdentityDivergence`] when any field differs.
pub fn verify_address_identity(
    minted: AddressIdentity,
    registered: AddressIdentity,
) -> Result<(), IdentityDivergence> {
    if minted == registered {
        return Ok(());
    }
    Err(IdentityDivergence::MintedVsRegistered {
        address: minted.address,
        detail: format!("minted {minted:?} != registered {registered:?}"),
    })
}

/// The V4 construction identity echo `(currency0, currency1, fee,
/// tick_spacing)` — the immutable-key fields the resolver and the builder must
/// agree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4Identity {
    /// The pool key's first currency.
    pub currency0: Address,
    /// The pool key's second currency.
    pub currency1: Address,
    /// The pool key's fee.
    pub fee: u32,
    /// The pool key's tick spacing.
    pub tick_spacing: i32,
}

/// Refuse a V4 identity that diverges from the registered one.
///
/// The identity is the pool key's immutable fields, compared STRICTLY:
/// a dynamic-fee pool's mint carries the sentinel exactly as its key does
/// (`V4_DYNAMIC_FEE_FLAG` is the key's fee field, not an absence). The
/// hook-charged fee is not an identity field and never belongs in one -
/// a minted fee that disagrees with the registered fee is a divergence,
/// sentinel or not.
///
/// # Errors
///
/// [`IdentityDivergence`] when any field differs.
pub fn verify_v4_identity(
    minted: V4Identity,
    registered: V4Identity,
) -> Result<(), IdentityDivergence> {
    if minted == registered {
        return Ok(());
    }
    Err(IdentityDivergence::MintedVsRegistered {
        address: minted.currency0,
        detail: format!("minted {minted:?} != registered {registered:?}"),
    })
}

/// Read the registered V4 identity (the pool key's immutable fields) for
/// `pool_id`. `None` when the id names no registered V4 pool — an address-keyed
/// pool has no key to compare.
#[must_use]
pub fn registered_v4_identity(bot: &Bot, pool_id: u64) -> Option<V4Identity> {
    let core = bot.state_arc();
    let state = core.read_at(LockSite::Core);
    state
        .pool_slice::<degenbot_pools::V4PoolIdentity>(pool_id)
        .map(|identity| V4Identity {
            currency0: identity.pool_key.currency0,
            currency1: identity.pool_key.currency1,
            fee: identity.pool_key.fee,
            tick_spacing: identity.pool_key.tick_spacing,
        })
}

/// Read the registered address-keyed identity for `pool_id` off the shared
/// state (the V2 or V3 identity, whichever the pool registered as). `None` when
/// no address-keyed identity is registered for the id.
#[must_use]
pub fn registered_address_identity(bot: &Bot, pool_id: u64) -> Option<AddressIdentity> {
    let core = bot.state_arc();
    let state = core.read_at(LockSite::Core);
    if let Some(i) = state.pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id) {
        return Some(AddressIdentity {
            token0: i.token0,
            token1: i.token1,
            address: i.address,
        });
    }
    state
        .pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id)
        .map(|i| AddressIdentity {
            token0: i.token0,
            token1: i.token1,
            address: i.address,
        })
}

/// The standing the registry of record's identity carries for `pool_id`.
///
/// A family whose identity IS an address derivation answers the standing its
/// own guard recomputes from the registered declaration. The standing is a pure
/// function of that declaration, so asking again cannot mint a different one
/// (the same rule `Bot::register`'s get-or-register arm states). A family whose
/// identity is not address-derived (V4's pool key, Curve's coin set, Balancer's
/// Vault pool) answers `None`: no guard exists to run, so naming a standing
/// would claim a check nobody performed.
///
/// `site` names the acquirer on the read guard, so a GIL-deadlock dump can
/// tell a core-driven read from a Python-facing one.
///
/// # Errors
///
/// [`IdentityDivergence`] when the registered declaration no longer reproduces
/// its own address.
pub fn registered_standing(
    state: &degenbot_substrate::state_lock::StateLock<BotState>,
    chain_id: u64,
    pool_id: u64,
    site: LockSite,
) -> Result<Option<IdentityStanding>, IdentityDivergence> {
    let core = state.read_at(site);
    if let Some(i) = core.pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id) {
        return verify_v2_create2(chain_id, i.factory, i.address, i.token0, i.token1).map(Some);
    }
    if let Some(i) = core.pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id) {
        return verify_v3_or_clone_create2(
            chain_id,
            i.factory,
            i.address,
            i.token0,
            i.token1,
            i.fee,
            i.tick_spacing,
        )
        .map(Some);
    }
    if let Some(i) = core.pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(pool_id) {
        return verify_aerodrome_v2_create2(
            chain_id, i.factory, i.address, i.token0, i.token1, i.stable,
        )
        .map(Some);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::expect_used, clippy::panic)] // test assertions read the refusal directly; the divergence arms assert the variant by construction

    use super::*;

    fn a(b: u8) -> Address {
        Address::new([b; 20])
    }

    #[test]
    fn address_identity_parity_accepts_a_match_and_refuses_a_divergence() {
        let registered = AddressIdentity {
            token0: a(1),
            token1: a(2),
            address: a(3),
        };
        assert!(verify_address_identity(registered, registered).is_ok());

        // Fault injection: a swapped minted identity (the wrong identity) must
        // be refused — this is the address-keyed red path.
        let minted = AddressIdentity {
            token0: a(2),
            token1: a(1),
            address: a(3),
        };
        let err = verify_address_identity(minted, registered).expect_err("divergence refused");
        match err {
            IdentityDivergence::MintedVsRegistered { address, detail } => {
                assert_eq!(address, a(3));
                assert!(detail.contains("minted"), "{detail}");
            }
            other => panic!("a minted-vs-registered divergence: {other:?}"),
        }
    }

    #[test]
    fn v4_identity_parity_accepts_a_match_and_refuses_a_wrong_fee() {
        let registered = V4Identity {
            currency0: a(4),
            currency1: a(5),
            fee: 3000,
            tick_spacing: 60,
        };
        assert!(verify_v4_identity(registered, registered).is_ok());

        // Fault injection: a wrong fee decode (the wrong identity) must be
        // refused — this is the V4 red path.
        let minted = V4Identity {
            fee: 500,
            ..registered
        };
        let err = verify_v4_identity(minted, registered).expect_err("divergence refused");
        match err {
            IdentityDivergence::MintedVsRegistered { address, .. } => assert_eq!(address, a(4)),
            other => panic!("a minted-vs-registered divergence: {other:?}"),
        }
    }

    /// A dynamic-fee key holds the sentinel where a static key holds its fee:
    /// the sentinel IS the key's fee field, so a mint that fabricates a
    /// charged fee where the key carries the sentinel is exactly the
    /// divergence this tripwire exists to refuse (the currencies and spacing
    /// are compared too).
    #[test]
    fn v4_identity_parity_refuses_a_fabricated_fee_on_a_dynamic_key() {
        let registered = V4Identity {
            currency0: a(4),
            currency1: a(5),
            fee: degenbot_pools::V4_DYNAMIC_FEE_FLAG,
            tick_spacing: 60,
        };
        let minted = V4Identity {
            fee: 500,
            ..registered
        };
        assert!(
            verify_v4_identity(minted, registered).is_err(),
            "a fabricated fee where the key carries the sentinel is a divergence, not an incomparable pair"
        );
        // A mint carrying the sentinel exactly matches.
        assert!(verify_v4_identity(registered, registered).is_ok());
        // The other fields are compared regardless.
        let wrong_spacing = V4Identity {
            tick_spacing: 10,
            ..minted
        };
        assert!(
            verify_v4_identity(wrong_spacing, registered).is_err(),
            "the spacing diverges too"
        );
    }

    /// The shared `CREATE2` verdict renders the deployment table's own
    /// mismatch text verbatim, so the register path's historical `ValueError`
    /// is unchanged by the collapse (ADR-077 D3).
    #[test]
    fn create2_divergence_renders_the_source_rendering_verbatim() {
        let mismatch = AddressMismatch {
            chain_id: 1,
            factory: a(1),
            deployer: a(2),
            init_hash: alloy::primitives::B256::ZERO,
            expected: a(3),
            computed: a(4),
        };
        let divergence = IdentityDivergence::Create2(mismatch);
        assert_eq!(divergence.to_string(), mismatch.to_string());
        assert!(divergence.to_string().contains("CREATE2"));
    }

    #[test]
    fn a_v2_registration_that_cannot_be_verified_is_refused() {
        // No shipped row AND no admitted assumed hash (chain 56): no door, so
        // the registration is refused.
        let unshipped_factory = a(0xf0);
        assert!(
            matches!(
                verify_v2_create2(56, unshipped_factory, a(1), a(2), a(3)),
                Err(IdentityDivergence::Unverifiable(_))
            ),
            "a V2 registration with no row and no admitted hash must be refused"
        );
        // On a chain the assumed default is admitted, the same declaration is
        // ASSUMED — registered, never verified.
        let assumed = verify_v2_create2(1, unshipped_factory, a(1), a(2), a(3))
            .expect("the assumed-hash door admits the no-row case on the chains it is truthful on");
        assert!(
            assumed.is_assumed(),
            "the no-row case is ASSUMED, never VERIFIED"
        );
    }

    #[test]
    fn a_v3_clone_registration_that_cannot_be_verified_is_refused() {
        let aerodrome_v3_base_factory: Address =
            alloy::primitives::address!("5e7BB104d84c7CB9B682AaC2F3d509f5F406809A");
        assert!(
            verify_v3_create2(8453, aerodrome_v3_base_factory, a(1), a(2), a(3), 500).is_err(),
            "a clone row reached through the standard-salt guard must be refused"
        );
    }

    /// A clone family has no assumed derivation: the shipping row is what names
    /// the implementation to clone, so an unshipped `(chain, factory)` has
    /// nothing to derive a clone address from — an arbitrary declared address
    /// cannot stand in for a measurement on a real network.
    #[test]
    fn a_clone_identity_that_cannot_be_verified_is_refused_on_a_real_chain() {
        let unshipped_factory = a(0xf1);
        assert!(
            matches!(
                verify_aerodrome_v2_create2(1, unshipped_factory, a(1), a(2), a(3), false),
                Err(IdentityDivergence::Unverifiable(_))
            ),
            "an unshipped Aerodrome V2 clone row has no assumed derivation on chain 1"
        );
        assert!(
            matches!(
                verify_aerodrome_v3_create2(1, unshipped_factory, a(1), a(2), a(3), 1),
                Err(IdentityDivergence::Unverifiable(_))
            ),
            "an unshipped Aerodrome V3 clone row has no assumed derivation on chain 1"
        );
    }

    /// The offline placeholder is NOT a carve-out for the clone families: a
    /// clone identity derives from the implementation its shipping row names,
    /// so a chain no row covers has nothing to derive one from — real network or
    /// synthetic scope alike.
    #[test]
    fn a_clone_identity_is_refused_on_the_offline_placeholder_too() {
        let unshipped_factory = a(0xf1);
        let placeholder = degenbot_uniswap::deployments::PLACEHOLDER_CHAIN_ID;
        assert!(
            matches!(
                verify_aerodrome_v2_create2(
                    placeholder,
                    unshipped_factory,
                    a(1),
                    a(2),
                    a(3),
                    false
                ),
                Err(IdentityDivergence::Unverifiable(_))
            ),
            "the placeholder admits no synthetic V2 clone identity"
        );
        assert!(
            matches!(
                verify_aerodrome_v3_create2(placeholder, unshipped_factory, a(1), a(2), a(3), 1),
                Err(IdentityDivergence::Unverifiable(_))
            ),
            "the placeholder admits no synthetic V3 clone identity"
        );
    }

    /// The standard families' assumed door and the stored init hash are ONE
    /// policy: wherever the wrapper answers ASSUMED the table's admission admits
    /// the resolved default, and wherever the wrapper refuses the admission does
    /// too. Nothing downstream may claim verification either way.
    #[test]
    fn the_standard_assumed_door_agrees_with_the_init_hash_admission() {
        let factory = a(0xf0);
        for chain_id in [1, degenbot_uniswap::deployments::PLACEHOLDER_CHAIN_ID, 56] {
            let standing = verify_v2_create2(chain_id, factory, a(1), a(2), a(3));
            let admitted = degenbot_uniswap::deployments::admit_init_hash(
                chain_id,
                factory,
                degenbot_uniswap::deployments::resolve_v2_init_hash(chain_id, factory),
            );
            assert_eq!(
                standing.is_ok(),
                admitted.is_ok(),
                "chain {chain_id}: the guard's door and the init-hash admission agree"
            );
            if let Ok(standing) = standing {
                assert!(
                    standing.is_assumed(),
                    "chain {chain_id}: an unchecked declaration is ASSUMED, never VERIFIED"
                );
            }
            assert!(
                !degenbot_uniswap::deployments::resolve_v2_init_hash(chain_id, factory)
                    .is_verified(),
                "chain {chain_id}: no resolution of an unshipped factory claims verification"
            );
        }
    }
}
