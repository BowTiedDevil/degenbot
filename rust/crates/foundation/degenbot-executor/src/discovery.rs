//! On-chain release discovery: the four metadata getters, and what a failed
//! read means.
//!
//! ADR-098 D5 makes discovery an optional built-in policy: a `cmd_executor`
//! deployment declares its own release identity through four pure getters, and
//! the built-in adapter validates that declaration against a release manifest
//! before it encodes anything. Nothing here reaches the generic execution seam
//! — a foreign execution contract exposes no getters and takes part in none of
//! this.
//!
//! # Absence is a classification, not an inference
//!
//! A getter that answers nothing is *absence of evidence*: a deployment
//! compiled before the getters existed has no such function, so an `eth_call`
//! to its selector reverts or returns no data. That is a fact about the
//! deployment, and [`classify_getter`] records it as
//! [`GetterOutcome::Absent`].
//!
//! A node failure is **not** that fact. A timeout, a dropped connection, a
//! rate-limit response, or an unresolvable host proves nothing about the
//! deployment; turning any of them into [`GetterOutcome::Absent`] would let a
//! broken RPC endpoint silently push a metadata-declaring deployment into the
//! legacy path, where an operator mapping — or a refusal — is all that is left.
//! [`DiscoveryError::Node`] is therefore a hard error, and the classification
//! is deliberate:
//!
//! | `eth_call` outcome | classification | why |
//! |--------------------|----------------|-----|
//! | return data, non-empty | [`GetterOutcome::Answered`] | the deployment declared something |
//! | return data, empty (`0x`) | [`GetterOutcome::Absent`] | no code / a fallback that returns nothing declares nothing |
//! | EVM revert (`execution reverted`) | [`GetterOutcome::Absent`] | an unknown selector reverts: the deployment has no such getter |
//! | transport / node failure | [`DiscoveryError::Node`] | proves nothing about the deployment |

use alloy::primitives::Bytes;

use crate::release::{GetterObservations, GetterOutcome};

/// Which declared metadata getter a [`MetadataGetter`] is — the typed
/// identity `GetterAnswers` records under, so a getter's name text is never
/// the dispatch key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetadataGetterKind {
    /// `release_id()`.
    ReleaseId,
    /// `protocol_major()`.
    ProtocolMajor,
    /// `call_encoding_version()`.
    CallEncodingVersion,
    /// `capabilities_hash()`.
    CapabilitiesHash,
}

/// One metadata getter as the deployment declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataGetter {
    /// The getter's typed identity.
    pub kind: MetadataGetterKind,
    /// The getter's name (the manifest and the error messages use it).
    pub name: &'static str,
    /// Its canonical signature, whose keccak selector an `eth_call` carries.
    pub signature: &'static str,
    /// The 4-byte selector, `keccak256(signature)[0..4]`.
    pub selector: [u8; 4],
}

/// The four metadata getters, in declaration order.
pub const METADATA_GETTERS: [MetadataGetter; 4] = [
    MetadataGetter {
        kind: MetadataGetterKind::ReleaseId,
        name: "release_id",
        signature: "release_id()",
        selector: [0x43, 0x64, 0x36, 0x76],
    },
    MetadataGetter {
        kind: MetadataGetterKind::ProtocolMajor,
        name: "protocol_major",
        signature: "protocol_major()",
        selector: [0x07, 0x41, 0x73, 0x56],
    },
    MetadataGetter {
        kind: MetadataGetterKind::CallEncodingVersion,
        name: "call_encoding_version",
        signature: "call_encoding_version()",
        selector: [0x76, 0xc4, 0x34, 0x5b],
    },
    MetadataGetter {
        kind: MetadataGetterKind::CapabilitiesHash,
        name: "capabilities_hash",
        signature: "capabilities_hash()",
        selector: [0xb8, 0xca, 0x45, 0x9e],
    },
];

/// One getter's `eth_call` result, before classification.
///
/// A transport carries its own error type; the caller maps that to one of these
/// three arms *deliberately*, which is where "the node failed" stays distinct
/// from "the deployment does not have this getter".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetterCall<'a> {
    /// The call succeeded and returned `data` (possibly empty).
    Returned(&'a [u8]),
    /// The EVM reverted the call: an unknown selector on a contract without a
    /// fallback answers exactly this way.
    Reverted,
    /// The call never reached the EVM — a transport, node, or provider failure.
    Failed {
        /// What failed, in the transport's own words.
        detail: &'a str,
    },
}

/// Why a deployment's metadata could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiscoveryError {
    /// The getter could not be read at all: a node failure, never an absence.
    #[error("{getter}() could not be read ({detail}): a node failure is not an absent getter")]
    Node {
        /// The getter whose read failed.
        getter: &'static str,
        /// The transport's own account of the failure.
        detail: String,
    },
}

/// Classify ONE getter's call into a declaration outcome.
///
/// # Errors
///
/// [`DiscoveryError::Node`] when the transport failed — the one arm that must
/// never become [`GetterOutcome::Absent`].
pub fn classify_getter<'a>(
    getter: &'static str,
    call: GetterCall<'a>,
) -> Result<GetterOutcome<'a>, DiscoveryError> {
    match call {
        GetterCall::Returned([]) | GetterCall::Reverted => Ok(GetterOutcome::Absent),
        GetterCall::Returned(data) => Ok(GetterOutcome::Answered(data)),
        GetterCall::Failed { detail } => Err(DiscoveryError::Node {
            getter,
            detail: detail.to_owned(),
        }),
    }
}

/// The four getters' answers, as a transport returned them.
///
/// `None` is [`GetterOutcome::Absent`]; the borrowed
/// [`GetterObservations`](crate::release::GetterObservations) the strict
/// decoders consume is derived from this value rather than copied out of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetterAnswers {
    release_id: Option<Bytes>,
    protocol_major: Option<Bytes>,
    call_encoding_version: Option<Bytes>,
    capabilities_hash: Option<Bytes>,
}

impl GetterAnswers {
    /// A deployment that answered nothing (every getter absent).
    #[must_use]
    pub fn all_absent() -> Self {
        Self::default()
    }

    /// Build answers from optional return data (`None` = the getter is absent).
    #[must_use]
    pub fn from_parts(
        release_id: Option<Bytes>,
        protocol_major: Option<Bytes>,
        call_encoding_version: Option<Bytes>,
        capabilities_hash: Option<Bytes>,
    ) -> Self {
        Self {
            release_id,
            protocol_major,
            call_encoding_version,
            capabilities_hash,
        }
    }

    /// Record one getter's classified outcome.
    pub fn record(&mut self, getter: &MetadataGetter, outcome: GetterOutcome<'_>) {
        self.set(getter.kind, outcome.data().map(Bytes::copy_from_slice));
    }

    fn set(&mut self, kind: MetadataGetterKind, data: Option<Bytes>) {
        match kind {
            MetadataGetterKind::ReleaseId => self.release_id = data,
            MetadataGetterKind::ProtocolMajor => self.protocol_major = data,
            MetadataGetterKind::CallEncodingVersion => self.call_encoding_version = data,
            MetadataGetterKind::CapabilitiesHash => self.capabilities_hash = data,
        }
    }

    /// The borrowed observations the strict decoders consume.
    #[must_use]
    pub fn observations(&self) -> GetterObservations<'_> {
        GetterObservations::from_parts(
            self.release_id.as_deref().map(|data| &**data),
            self.protocol_major.as_deref().map(|data| &**data),
            self.call_encoding_version.as_deref().map(|data| &**data),
            self.capabilities_hash.as_deref().map(|data| &**data),
        )
    }

    /// How many of the four getters answered.
    #[must_use]
    pub fn answered_count(&self) -> usize {
        self.observations().answered_count()
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_declared_getter_kind_is_distinct() {
        let kinds: Vec<MetadataGetterKind> =
            METADATA_GETTERS.iter().map(|getter| getter.kind).collect();
        for (i, kind) in kinds.iter().enumerate() {
            assert!(
                !kinds[..i].contains(kind),
                "getter kind {kind:?} appears twice; each declaration owns one slot"
            );
        }
        assert_eq!(kinds.len(), 4, "four metadata getters are declared");
    }

    #[test]
    fn recording_each_declared_getter_fills_its_own_observation_slot() {
        let mut answers = GetterAnswers::all_absent();
        let data = [
            Bytes::from_static(&[0x01]),
            Bytes::from_static(&[0x02]),
            Bytes::from_static(&[0x03]),
            Bytes::from_static(&[0x04]),
        ];
        for (getter, bytes) in METADATA_GETTERS.iter().zip(&data) {
            answers.record(getter, GetterOutcome::Answered(bytes));
        }
        assert_eq!(answers.answered_count(), 4);
        let observations = answers.observations();
        assert_eq!(observations.release_id, GetterOutcome::Answered(&data[0]));
        assert_eq!(
            observations.protocol_major,
            GetterOutcome::Answered(&data[1])
        );
        assert_eq!(
            observations.call_encoding_version,
            GetterOutcome::Answered(&data[2])
        );
        assert_eq!(
            observations.capabilities_hash,
            GetterOutcome::Answered(&data[3])
        );
    }
}
