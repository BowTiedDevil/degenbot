//! The GHO discount pre-pass's one classification: which supported path answers a
//! user's transaction-start discount (ADR-105 D8).
//!
//! The live pre-pass is handed three values at transaction start — the linked GHO
//! vToken, the revision that selects the discount rule, and the user's settled
//! discount — and nothing else. Classification is pure over those inputs, so the
//! resolution path and any test that restates them cannot disagree about which
//! path a user takes.

use alloy::primitives::Address;

/// Which path of the GHO discount pre-pass answers a user, given the three
/// inputs a transaction start states (ADR-105 D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscountPath {
    /// No GHO vToken is linked yet: the pre-pass has nothing to read.
    NoGhoToken,
    /// The vToken's revision is unresolved: the pre-pass has nothing to read.
    UnresolvedRevision,
    /// Path #1: the user's settled row answers the transaction-start discount.
    Settled(i64),
    /// Path #3: the vToken's revision is at or past the deprecation revision.
    Deprecated,
    /// Path #2: the transaction-start discount must be read from the chain.
    ChainRead,
}

/// The one classification the GHO discount pre-pass makes per user: which of its
/// supported paths answers this user's transaction-start discount.
#[must_use]
pub fn classify_discount_prepass(inputs: DiscountPrepassInputs) -> DiscountPath {
    if inputs.vtoken.is_none() {
        return DiscountPath::NoGhoToken;
    }
    let Some(revision) = inputs.revision else {
        return DiscountPath::UnresolvedRevision;
    };
    if let Some(settled) = inputs.settled {
        return DiscountPath::Settled(settled);
    }
    if crate::updater::revision::gho_discount_retired(revision) {
        DiscountPath::Deprecated
    } else {
        DiscountPath::ChainRead
    }
}

/// The three values the live GHO discount pre-pass is handed at transaction
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscountPrepassInputs {
    /// The linked GHO vToken address, once the reserve is initialized.
    pub vtoken: Option<Address>,
    /// The vToken's revision (the discount rule selector).
    pub revision: Option<u32>,
    /// The user's settled transaction-start discount.
    pub settled: Option<i64>,
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::{classify_discount_prepass, DiscountPath, DiscountPrepassInputs};

    const GHO_VTOKEN: &str = "0x00000000000000000000000000000000000000BB";

    fn inputs(
        vtoken: Option<&str>,
        revision: Option<u32>,
        settled: Option<i64>,
    ) -> DiscountPrepassInputs {
        DiscountPrepassInputs {
            vtoken: vtoken.map(|address| address.parse().unwrap()),
            revision,
            settled,
        }
    }

    #[test]
    fn an_unlinked_vtoken_answers_with_no_gho_token() {
        assert_eq!(
            classify_discount_prepass(inputs(None, Some(3), None)),
            DiscountPath::NoGhoToken
        );
    }

    #[test]
    fn an_unresolved_revision_answers_with_no_path() {
        assert_eq!(
            classify_discount_prepass(inputs(Some(GHO_VTOKEN), None, Some(7))),
            DiscountPath::UnresolvedRevision
        );
    }

    #[test]
    fn a_settled_discount_answers_from_the_row() {
        assert_eq!(
            classify_discount_prepass(inputs(Some(GHO_VTOKEN), Some(1), Some(7))),
            DiscountPath::Settled(7)
        );
    }

    #[test]
    fn a_retired_revision_answers_deprecated_without_a_row() {
        let retired =
            crate::updater::revision::RevisionChange::GhoDiscountRetirement.introduced_at();
        assert_eq!(
            classify_discount_prepass(inputs(Some(GHO_VTOKEN), Some(retired), None)),
            DiscountPath::Deprecated
        );
    }

    #[test]
    fn a_live_revision_answers_with_a_chain_read() {
        assert_eq!(
            classify_discount_prepass(inputs(Some(GHO_VTOKEN), Some(1), None)),
            DiscountPath::ChainRead
        );
    }
}
