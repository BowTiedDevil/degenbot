use degenbot_core::errors::ProviderError;

/// The class of one failed delivery attempt.
///
/// The transport and refusal classes are the provider's own taxonomy
/// ([`ProviderError`]) plus the vocabulary the bundle arms' channels answer
/// with. A class says what the failure is *evidence of*, which is what the
/// policy reads: [`is_liveness_signal`](Self::is_liveness_signal),
/// [`is_definitive`](Self::is_definitive), or
/// [`is_ambiguous`](Self::is_ambiguous) — every class is exactly one of the
/// three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryFailureClass {
    /// The node already holds these exact signed bytes. A live-transaction
    /// signal, not a rejection: the submission exists on the wire.
    AlreadyKnown,
    /// The node refused the nonce because a lower nonce is still unmined: the
    /// bytes can never be included at that nonce.
    NonceTooLow,
    /// The signer's account cannot cover gas plus value: the bytes can never be
    /// included by that account as it stands.
    InsufficientFunds,
    /// The nonce is held by a live transaction whose fees these fees do not
    /// dominate. The bytes are admissible only as a replacement, which this
    /// submission is not.
    ReplacementUnderpriced,
    /// The node could not accept the signed payload's own encoding: the bytes
    /// can never be included as they stand.
    Malformed,
    /// A delivery channel refused to admit the submission for the slot it was
    /// pinned to, so no channel holds it. This is the bundle arms' definitive
    /// class: a bid is valid for exactly the block it was pinned to, and the
    /// auction books a bid only by acknowledging it — so a round trip that ends
    /// without an acknowledgement leaves no bid for that block, and no later
    /// block can include a bid pinned to a passed one. The pin is the bid's
    /// whole liveness window, which is why these failures are non-liveness
    /// rather than transport ambiguity. The bundle arms construct it directly;
    /// the `RpcError` classifier never does — an unnamed node answer is
    /// [`Self::Unclassified`], because a JSON-RPC code cannot make an answer
    /// this taxonomy never understood into evidence.
    NotAdmitted,
    /// The attempt timed out: the body may have reached the channel.
    Timeout,
    /// The connection failed: the body may have reached the channel.
    Connection,
    /// The caller's retry budget ran out before the attempt resolved: the last
    /// attempt's fate is unknown.
    RetryBudget,
    /// The channel rate-limited the request. The endpoint refused to serve it,
    /// but a fan-out's other attempts and the provider's own retry loop may
    /// still have delivered the body, so the submission's fate is unknown.
    RateLimited,
    /// A failure this taxonomy does not name. It is evidence of nothing about
    /// the submission's liveness, so it reads as ambiguity: a wrongly held
    /// lease costs time, a wrongly released one can double-issue a nonce.
    Unclassified,
}

impl DeliveryFailureClass {
    /// Every class, in declaration order.
    ///
    /// Exhaustive on purpose: the classifier's tests walk this list, so a new
    /// class cannot land without a truth-table verdict.
    pub const ALL: &'static [Self] = &[
        Self::AlreadyKnown,
        Self::NonceTooLow,
        Self::InsufficientFunds,
        Self::ReplacementUnderpriced,
        Self::Malformed,
        Self::NotAdmitted,
        Self::Timeout,
        Self::Connection,
        Self::RetryBudget,
        Self::RateLimited,
        Self::Unclassified,
    ];

    /// The class's census label: the closed value set the delivery telemetry
    /// counts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyKnown => "already_known",
            Self::NonceTooLow => "nonce_too_low",
            Self::InsufficientFunds => "insufficient_funds",
            Self::ReplacementUnderpriced => "replacement_underpriced",
            Self::Malformed => "malformed",
            Self::NotAdmitted => "not_admitted",
            Self::Timeout => "timeout",
            Self::Connection => "connection",
            Self::RetryBudget => "retry_budget",
            Self::RateLimited => "rate_limited",
            Self::Unclassified => "unclassified",
        }
    }

    /// Whether the class proves the signed bytes are already live.
    #[must_use]
    pub const fn is_liveness_signal(self) -> bool {
        matches!(self, Self::AlreadyKnown)
    }

    /// Whether the class is a definitive verdict on the signed bytes: a channel
    /// examined them and refused to admit them, so they can never be included.
    #[must_use]
    pub const fn is_definitive(self) -> bool {
        matches!(
            self,
            Self::NonceTooLow
                | Self::InsufficientFunds
                | Self::ReplacementUnderpriced
                | Self::Malformed
                | Self::NotAdmitted
        )
    }

    /// Whether the class is a failed attempt whose outcome is unknown: the body
    /// may or may not have reached a channel that could include it.
    #[must_use]
    pub const fn is_ambiguous(self) -> bool {
        matches!(
            self,
            Self::Timeout
                | Self::Connection
                | Self::RetryBudget
                | Self::RateLimited
                | Self::Unclassified
        )
    }

    /// The class of one failed [`AlloyProvider::eth_send_raw_transaction`]
    /// attempt.
    ///
    /// One arm is a typed exception to "an unmatched message holds":
    /// [`ProviderError::InvalidParams`] is the transport refusing the REQUEST —
    /// the node returned a JSON-RPC invalid-params error before any mempool
    /// admission, so the signed bytes provably never went live. That is positive
    /// evidence in its own right, which is why it reads as [`Self::Malformed`]
    /// (definitive, so the nonce is released) whatever the message says. Every
    /// [`ProviderError::RpcError`] answer is judged by its phrasing alone.
    ///
    /// [`AlloyProvider::eth_send_raw_transaction`]:
    /// degenbot_rpc::provider::AlloyProvider::eth_send_raw_transaction
    #[must_use]
    pub fn from_provider_error(error: &ProviderError) -> Self {
        match error {
            ProviderError::Timeout { .. } => Self::Timeout,
            ProviderError::ConnectionFailed { .. } => Self::Connection,
            ProviderError::RetryBudgetExhausted { .. } => Self::RetryBudget,
            ProviderError::RateLimited { .. } => Self::RateLimited,
            ProviderError::InvalidParams { .. } => Self::Malformed,
            ProviderError::RpcError { message, .. } => Self::from_rpc_error(message),
            // A failure outside the taxonomy: it proves nothing about whether
            // the bytes are live, which is ambiguity, not a refusal.
            _ => Self::Unclassified,
        }
    }

    /// The class of one node-side JSON-RPC error object.
    ///
    /// ONE piece of evidence decides it: the marker table. A client's phrasing
    /// names a class only when the phrase IS a whole clause of the message; any
    /// other answer — whatever the JSON-RPC code says (`-32000`, `-32602`,
    /// `-32603`, `-1`, a provider-specific code) — reads as
    /// [`Self::Unclassified`], which is ambiguity and HOLDS the lease.
    ///
    /// The code used to promote an unnamed refusal to a definitive class, and
    /// that was the false-release path three review rounds landed on: "unnamed"
    /// is precisely the case where the node's answer was never understood, so
    /// the code cannot make it evidence. The one typed exception is
    /// [`ProviderError::InvalidParams`], which never reaches this function: it
    /// is a request the node refused BEFORE admission (see
    /// [`Self::from_provider_error`]). The asymmetry is the trade the taxonomy
    /// wants — a wrongly held lease costs time, a wrongly released one can
    /// double-issue a nonce — so a phrasing the table does not know holds until
    /// it is learned (the table is the growth path).
    fn from_rpc_error(message: &str) -> Self {
        Self::named_class(message).unwrap_or(Self::Unclassified)
    }

    /// The class a client's phrasing names, or `None` when no marker IS one of
    /// the message's own phrases.
    ///
    /// The markers are the phrasings the mainstream clients (geth, reth,
    /// erigon, Nethermind) answer `eth_sendRawTransaction` with, so a sibling
    /// client's wording joins this table rather than opening a second path —
    /// that table is the growth path for every phrasing this taxonomy does not
    /// know yet.
    ///
    /// A marker must BE a whole clause (see `clauses_of`): `already known but
    /// subsequently evicted from the mempool` opens with a marker and says the
    /// opposite, so trailing prose is a miss.
    ///
    /// Two further rules keep the evidence honest, both of them on the Promote
    /// side where a wrong answer spends a nonce:
    ///
    /// - A LIVENESS phrase stands only on itself or on a recognized ARGUMENT
    ///   after it (`known transaction: 0x…`). Any other suffix is prose that
    ///   can retract the claim (`already known: the tx was evicted from the
    ///   mempool`), so the phrase names nothing and the message holds. A
    ///   rejection phrase is the node's own judgment on the bytes and trailing
    ///   prose explains it (`nonce too low: next nonce 8, tx nonce 7`), so it
    ///   still names its class.
    /// - The message is read WHOLE: every clause match is collected, and a
    ///   message naming both a liveness class and a definitive rejection — or
    ///   two different rejection classes — is contradictory evidence, which
    ///   holds. Repeats of one class are one class.
    fn named_class(message: &str) -> Option<Self> {
        let clauses = clauses_of(message);
        let markers: &[(&[&str], Self)] = &[
            (
                &[
                    "already known",
                    "alreadyknown",
                    "transaction already known",
                    "known transaction",
                    "transaction already exists",
                ],
                Self::AlreadyKnown,
            ),
            (&["nonce too low"], Self::NonceTooLow),
            (
                &[
                    "insufficient funds",
                    "insufficient funds for gas * price + value",
                    "lack of funds",
                ],
                Self::InsufficientFunds,
            ),
            (
                &[
                    "replacement transaction underpriced",
                    "replacement underpriced",
                ],
                Self::ReplacementUnderpriced,
            ),
            (
                &[
                    "malformed",
                    "malformed transaction",
                    "rlp",
                    "failed to decode",
                    "transaction type not supported",
                ],
                Self::Malformed,
            ),
        ];
        // Every clause match is collected: reading only the first would let one
        // message's rejection be overruled by its liveness phrase, or the
        // reverse.
        let mut admissible: Vec<Self> = Vec::new();
        let mut rejection_seen: Vec<Self> = Vec::new();
        let mut liveness_seen = false;
        for (index, clause) in clauses.iter().enumerate() {
            for (candidates, class) in markers {
                if !candidates.iter().any(|marker| marker == clause) {
                    continue;
                }
                if class.is_liveness_signal() {
                    liveness_seen = true;
                    if !suffix_is_argument(&clauses[index + 1..]) {
                        // Qualified by prose: present, but not evidence.
                        continue;
                    }
                } else if !rejection_seen.contains(class) {
                    rejection_seen.push(*class);
                }
                admissible.push(*class);
            }
        }
        // Contradictory evidence holds: a message naming liveness AND a
        // rejection, or two different rejections, cannot be concluded from.
        if liveness_seen && !rejection_seen.is_empty() || rejection_seen.len() > 1 {
            return None;
        }
        match admissible.first() {
            Some(first) if admissible.iter().all(|class| class == first) => Some(*first),
            // No admissible class at all: ambiguity, which holds the lease.
            _ => None,
        }
    }
}

/// Whether everything after a liveness phrase is a recognized ARGUMENT: one
/// clause in an argument form and nothing else.
///
/// `known transaction: 0xdeadbeef` names the auction/hash the client is echoing,
/// so the phrase still stands. `already known: the tx was evicted from the
/// mempool` appends a RETRACTION, and a retraction is prose, not an argument —
/// the phrase's evidence is qualified and must not promote a dead tx.
fn suffix_is_argument(suffix: &[String]) -> bool {
    match suffix {
        [] => true,
        [only] => is_argument(only),
        _ => false,
    }
}

/// Whether a clause is a plain value a client echoes after its phrase: a
/// `0x`-prefixed hex hash/address, or a decimal number.
fn is_argument(clause: &str) -> bool {
    let hex = clause
        .strip_prefix("0x")
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit()));
    hex || (!clause.is_empty() && clause.chars().all(|c| c.is_ascii_digit()))
}

/// The message's clauses, normalized for a whole-phrase comparison.
///
/// A client's answer is one phrase wrapped in framing: `eth_sendRawTransaction
/// failed: error code -32000: already known`, `[already known]`, `"already
/// known"`, `known transaction: 0x…`. Lowercasing, stripping the quote and
/// bracket characters a provider wraps the phrase in, collapsing whitespace and
/// splitting at `:` leaves the phrase itself as one clause and the client's
/// framing — and any trailing argument — as others, so a marker can be compared
/// for EQUALITY instead of searched for as a substring. Trailing punctuation is
/// trimmed, never interior text: `already known but subsequently evicted from
/// the mempool` is one clause and stays one.
fn clauses_of(message: &str) -> Vec<String> {
    message
        .to_ascii_lowercase()
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '"' | '\'' | '`' | '[' | ']' | '(' | ')' | '{' | '}' | '<' | '>'
            )
        })
        .collect::<String>()
        .split(':')
        .filter_map(|clause| {
            let clause = clause.split_whitespace().collect::<Vec<_>>().join(" ");
            let clause = clause
                .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | '!' | '?'))
                .trim_end()
                .to_owned();
            (!clause.is_empty()).then_some(clause)
        })
        .collect()
}

/// What a failed delivery attempt implies for the nonce its bytes were signed
/// against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryVerdict {
    /// Definitive non-liveness: no channel admitted the bytes and none can, so
    /// the lease goes back and the nonce is reusable.
    Release,
    /// Ambiguity: the bytes may be live. The lease stays held and the ledger
    /// record moves to `DeliveryUnknown` until chain evidence or the bounded
    /// hold settles it.
    Hold,
    /// Liveness: a channel already holds these exact bytes. The submission is
    /// tracked as a broadcast, exactly as an acknowledged delivery is.
    Promote,
}

impl DeliveryVerdict {
    /// The verdict's census label: the closed value set the delivery telemetry
    /// counts, in the join's own vocabulary.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Hold => "hold",
            Self::Promote => "promote",
        }
    }

    /// The rank the join orders by: definitive non-liveness below ambiguity
    /// below liveness.
    const fn rank(self) -> u8 {
        match self {
            Self::Release => 0,
            Self::Hold => 1,
            Self::Promote => 2,
        }
    }

    /// The least upper bound of two verdicts — the more evidential one.
    const fn join(self, other: Self) -> Self {
        if self.rank() >= other.rank() {
            self
        } else {
            other
        }
    }
}

/// What one failure class is evidence of.
const fn evidence_of(failure: DeliveryFailureClass) -> DeliveryVerdict {
    if failure.is_liveness_signal() {
        DeliveryVerdict::Promote
    } else if failure.is_ambiguous() {
        DeliveryVerdict::Hold
    } else {
        DeliveryVerdict::Release
    }
}

/// The one delivery-failure policy: what a set of failed attempts implies for
/// the lease.
///
/// Every attempt's class is recorded, and the set's verdict is their join: a
/// liveness signal anywhere wins (`already known` means the bytes are on the
/// wire), ambiguity beats a definitive refusal (one transport failure leaves
/// the submission's fate open even next to a node that refused it), and only a
/// unanimously definitive set releases the lease.
///
/// The join is monotone — adding evidence can raise a verdict but never lower
/// it — so an arm that gains a new failure class cannot silently turn a hold
/// into a release.
#[must_use]
pub fn classify_delivery_failure(failures: &[DeliveryFailureClass]) -> DeliveryVerdict {
    let mut verdict = DeliveryVerdict::Release;
    for failure in failures {
        verdict = verdict.join(evidence_of(*failure));
    }
    verdict
}

/// The class that decided the verdict: the most evidential member of the set,
/// in the join's ranking (liveness above ambiguity above a definite refusal).
///
/// Telemetry reads it so a verdict is attributable — "which attempt told us" —
/// without a second policy helper. `None` for an empty set, whose verdict is the
/// join's identity rather than any attempt's evidence.
#[must_use]
pub fn deciding_failure(failures: &[DeliveryFailureClass]) -> Option<DeliveryFailureClass> {
    failures
        .iter()
        .copied()
        .max_by_key(|class| evidence_of(*class).rank())
}

#[cfg(test)]
mod tests {
    use degenbot_core::errors::ProviderError;
    use proptest::prelude::*;

    use super::*;

    /// The hand-written truth table: every class, and the verdict that class
    /// alone must produce. Deliberately independent of the classifier's own
    /// predicates so a mis-signed predicate cannot license itself.
    const TRUTH_TABLE: &[(DeliveryFailureClass, DeliveryVerdict)] = &[
        (DeliveryFailureClass::AlreadyKnown, DeliveryVerdict::Promote),
        (DeliveryFailureClass::NonceTooLow, DeliveryVerdict::Release),
        (
            DeliveryFailureClass::InsufficientFunds,
            DeliveryVerdict::Release,
        ),
        (
            DeliveryFailureClass::ReplacementUnderpriced,
            DeliveryVerdict::Release,
        ),
        (DeliveryFailureClass::Malformed, DeliveryVerdict::Release),
        (DeliveryFailureClass::NotAdmitted, DeliveryVerdict::Release),
        (DeliveryFailureClass::Timeout, DeliveryVerdict::Hold),
        (DeliveryFailureClass::Connection, DeliveryVerdict::Hold),
        (DeliveryFailureClass::RetryBudget, DeliveryVerdict::Hold),
        (DeliveryFailureClass::RateLimited, DeliveryVerdict::Hold),
        (DeliveryFailureClass::Unclassified, DeliveryVerdict::Hold),
    ];

    /// The oracle join: liveness beats ambiguity, ambiguity beats a definitive
    /// refusal. Written as a match so it cannot borrow the implementation's
    /// ranking.
    fn oracle_join(left: DeliveryVerdict, right: DeliveryVerdict) -> DeliveryVerdict {
        use DeliveryVerdict::{Hold, Promote, Release};
        match (left, right) {
            (Promote, _) | (_, Promote) => Promote,
            (Hold, _) | (_, Hold) => Hold,
            (Release, Release) => Release,
        }
    }

    fn rank(verdict: DeliveryVerdict) -> u8 {
        match verdict {
            DeliveryVerdict::Release => 0,
            DeliveryVerdict::Hold => 1,
            DeliveryVerdict::Promote => 2,
        }
    }

    fn each_class() -> impl Strategy<Value = DeliveryFailureClass> {
        proptest::sample::select(DeliveryFailureClass::ALL)
    }

    #[test]
    fn the_truth_table_covers_every_class_exactly_once() {
        let listed: Vec<DeliveryFailureClass> =
            TRUTH_TABLE.iter().map(|(class, _)| *class).collect();
        assert_eq!(listed.len(), DeliveryFailureClass::ALL.len());
        for class in DeliveryFailureClass::ALL {
            assert_eq!(
                listed.iter().filter(|other| *other == class).count(),
                1,
                "{class:?} needs exactly one truth-table row"
            );
        }
    }

    #[test]
    fn a_unanimous_set_takes_its_one_class_verdict() {
        for &(class, expected) in TRUTH_TABLE {
            assert_eq!(
                classify_delivery_failure(&[class]),
                expected,
                "a unanimous {class:?} set"
            );
            assert_eq!(
                classify_delivery_failure(&[class, class, class]),
                expected,
                "repetition cannot change a verdict"
            );
        }
    }

    #[test]
    fn a_mixed_set_takes_its_most_evidential_member() {
        for &(left, left_verdict) in TRUTH_TABLE {
            for &(right, right_verdict) in TRUTH_TABLE {
                let expected = oracle_join(left_verdict, right_verdict);
                assert_eq!(
                    classify_delivery_failure(&[left, right]),
                    expected,
                    "{left:?} + {right:?}"
                );
                assert_eq!(
                    classify_delivery_failure(&[right, left]),
                    expected,
                    "attempt order cannot change a verdict ({right:?} + {left:?})"
                );
            }
        }
    }

    #[test]
    fn an_already_known_attempt_promotes_whatever_else_failed() {
        for &(class, _) in TRUTH_TABLE {
            let already = DeliveryFailureClass::AlreadyKnown;
            assert_eq!(
                classify_delivery_failure(&[class, already]),
                DeliveryVerdict::Promote,
                "{class:?} alongside a liveness signal"
            );
            assert_eq!(
                classify_delivery_failure(&[already, class]),
                DeliveryVerdict::Promote,
                "the liveness signal short-circuits in either position ({class:?})"
            );
        }
    }

    #[test]
    fn an_ambiguous_failure_holds_a_fully_definitive_set() {
        for &(definitive, _) in TRUTH_TABLE {
            if definitive.is_ambiguous() || definitive.is_liveness_signal() {
                continue;
            }
            for &(transport, _) in TRUTH_TABLE {
                if !transport.is_ambiguous() {
                    continue;
                }
                assert_eq!(
                    classify_delivery_failure(&[definitive, transport]),
                    DeliveryVerdict::Hold,
                    "ambiguity wins over definitiveness ({definitive:?} + {transport:?})"
                );
            }
        }
    }

    #[test]
    fn no_recorded_failure_is_the_lattice_identity() {
        // The arms reach the classifier only after a failed attempt and always
        // record what failed; an empty set is the join's identity, not a fourth
        // policy.
        assert_eq!(classify_delivery_failure(&[]), DeliveryVerdict::Release);
    }

    #[test]
    fn every_class_is_exactly_one_kind_of_evidence() {
        for class in DeliveryFailureClass::ALL {
            let kinds = [
                class.is_liveness_signal(),
                class.is_definitive(),
                class.is_ambiguous(),
            ];
            assert_eq!(
                kinds.iter().filter(|kind| **kind).count(),
                1,
                "{class:?} must be exactly one of liveness, definitive, or ambiguous"
            );
        }
    }

    #[test]
    fn provider_transport_failures_read_as_ambiguity() {
        let cases = [
            (
                ProviderError::Timeout {
                    message: "read timeout".to_string(),
                },
                DeliveryFailureClass::Timeout,
            ),
            (
                ProviderError::ConnectionFailed {
                    message: "connection reset".to_string(),
                },
                DeliveryFailureClass::Connection,
            ),
            (
                ProviderError::RetryBudgetExhausted {
                    attempt: 3,
                    elapsed_ms: 900,
                    budget_ms: 800,
                    last_error: "timeout".to_string(),
                },
                DeliveryFailureClass::RetryBudget,
            ),
            (
                ProviderError::RateLimited {
                    message: "429 Too Many Requests".to_string(),
                },
                DeliveryFailureClass::RateLimited,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(
                DeliveryFailureClass::from_provider_error(&error),
                expected,
                "{error:?}"
            );
            assert!(expected.is_ambiguous(), "{expected:?}");
        }
    }

    #[test]
    fn node_refusal_messages_take_their_named_class() {
        let cases = [
            (
                "eth_sendRawTransaction failed: error code -32000: already known",
                DeliveryFailureClass::AlreadyKnown,
            ),
            (
                "eth_sendRawTransaction failed: error code -32000: nonce too low: next nonce 8, tx nonce 7",
                DeliveryFailureClass::NonceTooLow,
            ),
            (
                "eth_sendRawTransaction failed: error code -32000: insufficient funds for gas * price + value",
                DeliveryFailureClass::InsufficientFunds,
            ),
            (
                "eth_sendRawTransaction failed: error code -32000: replacement transaction underpriced",
                DeliveryFailureClass::ReplacementUnderpriced,
            ),
            (
                "eth_sendRawTransaction failed: error code -32000: malformed transaction: rlp: expected input list",
                DeliveryFailureClass::Malformed,
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(
                DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                    code: -32000,
                    message: message.to_string(),
                }),
                expected,
                "{message}"
            );
        }
    }

    /// Only a clause-INITIAL marker names the class, asserted from both sides
    /// and with the verdict each time — class and verdict can disagree, and the
    /// Promote side is the one that spends the nonce.
    #[test]
    fn only_a_clause_initial_marker_names_already_known() {
        // Each of these CONTAINS a retained marker and each says the node has
        // not seen the tx, so promoting would be the sharpest possible
        // mis-classification: the evidence says the bytes are gone while the
        // verdict says they are live.
        let negatives = [
            // Nethermind's glued negative.
            "unknown transaction",
            // The same word behind a hyphen.
            "non-known transaction",
            // Whitespace cannot smuggle the marker to the clause start.
            "not  a known transaction",
            // A separated negation.
            "no known transaction",
        ];
        for message in negatives {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_ne!(
                class,
                DeliveryFailureClass::AlreadyKnown,
                "{message} says the node has NOT seen the tx"
            );
            assert_ne!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Promote,
                "{message} must not promote the nonce"
            );
        }

        // The reverse case, and the one that would RELEASE a live tx: the
        // negation owns the clause BEFORE the colon, so the marker still opens
        // its own.
        let message = "no error: already known";
        let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
            code: -32000,
            message: message.to_string(),
        });
        assert_eq!(class, DeliveryFailureClass::AlreadyKnown, "{message}");
        assert_eq!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Promote,
            "{message} says the tx is live — releasing would re-issue its nonce"
        );
    }

    /// Every retained positive phrasing still names the class at a clause start,
    /// including behind a wrapper word and behind a client's error frame: the
    /// position rule must not deafen the table it protects.
    #[test]
    fn the_retained_already_known_phrasings_still_name_the_class() {
        let cases = [
            "already known",
            "AlreadyKnown",
            "known transaction: 0xdeadbeef",
            "transaction already exists",
            "error: already known",
            "eth_sendRawTransaction failed: error code -32000: already known",
        ];
        for message in cases {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::AlreadyKnown, "{message}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Promote,
                "{message}"
            );
        }
    }

    /// The liveness side of the contract revision: a marker that IS the phrase
    /// promotes, through whatever quoting or bracketing a provider wraps it in,
    /// and a phrase with trailing prose holds — because "already known but
    /// subsequently evicted" says the opposite of "already known".
    #[test]
    fn a_whole_clause_liveness_marker_promotes_and_trailing_prose_holds() {
        for message in [
            "transaction already known",
            "\"already known\"",
            "[already known]",
            "(already known)",
        ] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::AlreadyKnown, "{message}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Promote,
                "{message} names the bytes as live"
            );
        }

        // The false-liveness case: the marker OPENS this clause and the clause
        // says the mempool dropped the tx. Promoting would track a broadcast the
        // node denies having.
        let message = "already known but subsequently evicted from the mempool";
        let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
            code: -32000,
            message: message.to_string(),
        });
        assert_ne!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Promote,
            "{message} is not liveness"
        );
        assert_eq!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Hold,
            "{message} proves nothing either way"
        );
    }

    /// R4-02: a colon suffix is an ARGUMENT only in a recognized form. A client
    /// that appends prose to a liveness phrase is retracting it, not echoing a
    /// value, so the phrase names nothing and the message holds.
    #[test]
    fn a_liveness_phrase_with_a_prose_suffix_holds() {
        let evicted = "already known: the tx was evicted from the mempool";
        let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
            code: -32000,
            message: evicted.to_string(),
        });
        assert_ne!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Promote,
            "{evicted} retracts its own liveness claim"
        );
        assert_eq!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Hold,
            "{evicted}"
        );

        // The argument form is what makes the suffix harmless: the phrase is
        // still the phrase and the client is echoing the hash it asked about.
        for message in ["known transaction: 0xdeadbeef", "already known: 42"] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::AlreadyKnown, "{message}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Promote,
                "{message}"
            );
        }
    }

    /// R4-03: the message is read WHOLE. One message naming both a liveness
    /// class and a defeat is contradictory evidence, and contradiction holds —
    /// reading only the first matching clause is how a dead tx got promoted.
    #[test]
    fn contradictory_clauses_hold_instead_of_resolving_to_the_first() {
        for message in [
            "nonce too low: already known",
            "already known: nonce too low",
            "nonce too low: insufficient funds",
        ] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::Unclassified, "{message}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Hold,
                "{message} says two incompatible things"
            );
        }

        // The single-class cases stay decisive, and a repeat of one class is one
        // class.
        for (message, expected) in [
            ("already known", DeliveryVerdict::Promote),
            ("nonce too low", DeliveryVerdict::Release),
            (
                "malformed transaction: rlp: expected input list",
                DeliveryVerdict::Release,
            ),
        ] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_eq!(
                classify_delivery_failure(&[class]),
                expected,
                "{message} names exactly one class"
            );
        }
    }

    /// The two exact cases the contract revision names for the hold side, both
    /// under the node's own rejection bucket.
    #[test]
    fn an_unnamed_node_answer_holds_the_lease() {
        for message in [
            "request timed out",
            "eth_sendRawTransaction failed: error code -32000: intrinsic gas too low",
        ] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::Unclassified, "{message}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Hold,
                "{message} names nothing this taxonomy can conclude from"
            );
        }
    }

    /// R4-01, pinned as the one typed exception to "an unmatched message
    /// holds": `InvalidParams` is the transport refusing the REQUEST, so the
    /// bytes provably never reached a mempool and the nonce is safe to reuse.
    /// The invariant this test names is the PREMISE, not the label.
    ///
    /// The arm holds because a JSON-RPC invalid-params error is the node
    /// rejecting the call itself (a bad parameter shape), never a verdict on an
    /// admitted transaction — nothing in that path transmits the signed bytes to
    /// a builder or the public mempool first.
    #[test]
    fn malformed_parameters_are_a_definitive_payload_refusal() {
        let class = DeliveryFailureClass::from_provider_error(&ProviderError::InvalidParams {
            message: "bad nonce field".to_string(),
        });
        assert_eq!(class, DeliveryFailureClass::Malformed);
        assert!(
            class.is_definitive(),
            "a request the node refused before admission can never be included"
        );
        assert_eq!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Release,
            "never admitted is the safe release: the bytes cannot go live later"
        );
    }

    #[test]
    fn a_transport_leftover_code_is_ambiguity_not_a_refusal() {
        // `-1` is the rpc layer's own transport leftover (its fallback code),
        // not a node's verdict on the bytes, and the message names no marker:
        // the class is ambiguity, so the policy holds the lease.
        let error = ProviderError::RpcError {
            code: -1,
            message: "eth_sendRawTransaction failed: transport error".to_string(),
        };
        let class = DeliveryFailureClass::from_provider_error(&error);
        assert_eq!(class, DeliveryFailureClass::Unclassified);
        assert!(class.is_ambiguous());
        assert_eq!(
            classify_delivery_failure(&[class]),
            DeliveryVerdict::Hold,
            "a transport leftover cannot prove the bytes are dead"
        );
    }

    #[test]
    fn an_internal_error_is_ambiguity() {
        // `-32603` means the node failed, not that it judged the payload.
        let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
            code: -32_603,
            message: "internal error".to_string(),
        });
        assert_eq!(class, DeliveryFailureClass::Unclassified);
    }

    /// The contract's asymmetry, from the release side: a RELEASE requires a
    /// listed rejection phrasing. The JSON-RPC code alone never converts an
    /// unnamed answer into evidence, whatever bucket it belongs to.
    #[test]
    fn an_unlisted_phrase_holds_under_every_code_bucket() {
        // A real geth refusal this table does not know. The bounded cost is a
        // held lease (time); the avoided cost is a double-issued nonce, which is
        // why the row — not the code — is the growth path.
        for code in [-32_602, -32_000, -32_099, -1, -32_603] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code,
                message: "intrinsic gas too low".to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::Unclassified, "code {code}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Hold,
                "code {code} must not release an unnamed refusal"
            );
        }

        // The paired half: a listed phrasing releases, and its bucket is
        // irrelevant — the marker is the evidence.
        for code in [-32_000, -32_099, 0, 123] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code,
                message: "nonce too low".to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::NonceTooLow, "code {code}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Release,
                "code {code}"
            );
        }
    }

    #[test]
    fn sibling_client_phrasings_name_already_known() {
        // One marker group, not one client: each phrasing the mainstream nodes
        // use for `AlreadyKnown` reads as the liveness signal it is.
        for message in [
            "AlreadyKnown",
            "alreadyknown",
            "known transaction",
            "transaction already exists",
        ] {
            let class = DeliveryFailureClass::from_provider_error(&ProviderError::RpcError {
                code: -32_000,
                message: message.to_string(),
            });
            assert_eq!(class, DeliveryFailureClass::AlreadyKnown, "{message}");
            assert_eq!(
                classify_delivery_failure(&[class]),
                DeliveryVerdict::Promote,
                "{message}"
            );
        }
    }

    #[test]
    fn a_failure_outside_the_taxonomy_reads_as_ambiguity() {
        let error = ProviderError::InvalidResponse {
            message: "garbled relay answer".to_string(),
        };
        let class = DeliveryFailureClass::from_provider_error(&error);
        assert_eq!(class, DeliveryFailureClass::Unclassified);
        assert!(
            class.is_ambiguous(),
            "nothing about an unclassifiable failure proves the bytes are not live"
        );
    }

    #[test]
    fn the_deciding_class_is_the_most_evidential_member() {
        use DeliveryFailureClass::{AlreadyKnown, NotAdmitted, Timeout};

        assert_eq!(deciding_failure(&[]), None);
        assert_eq!(deciding_failure(&[NotAdmitted]), Some(NotAdmitted));
        assert_eq!(
            deciding_failure(&[NotAdmitted, Timeout]),
            Some(Timeout),
            "ambiguity outranks a refusal"
        );
        assert_eq!(
            deciding_failure(&[Timeout, NotAdmitted, AlreadyKnown]),
            Some(AlreadyKnown),
            "a liveness signal outranks everything"
        );
        // The attribution and the verdict agree on the evidence class.
        for &(class, verdict) in TRUTH_TABLE {
            assert_eq!(
                verdict.as_str(),
                classify_delivery_failure(&[class]).as_str()
            );
            assert_eq!(deciding_failure(&[class]), Some(class));
        }
    }

    #[test]
    fn every_class_and_verdict_has_a_distinct_census_label() {
        let mut labels: Vec<&'static str> = DeliveryFailureClass::ALL
            .iter()
            .map(|class| class.as_str())
            .collect();
        labels.sort_unstable();
        let before = labels.len();
        labels.dedup();
        assert_eq!(before, labels.len(), "class labels must be unique");

        let mut verdict_labels = vec![
            DeliveryVerdict::Release.as_str(),
            DeliveryVerdict::Hold.as_str(),
            DeliveryVerdict::Promote.as_str(),
        ];
        verdict_labels.sort_unstable();
        verdict_labels.dedup();
        assert_eq!(verdict_labels.len(), 3, "verdict labels must be unique");
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(256))]

        /// Monotone by construction: adding evidence to a failed attempt can
        /// raise the verdict, never lower it — so a later arm cannot quietly
        /// downgrade a hold into a release.
        #[test]
        fn adding_evidence_never_lowers_the_verdict(
            base in proptest::collection::vec(each_class(), 1..5),
            extra in each_class(),
        ) {
            let before = classify_delivery_failure(&base);
            let mut extended = base.clone();
            extended.push(extra);
            let after = classify_delivery_failure(&extended);
            prop_assert!(
                rank(after) >= rank(before),
                "{:?} + {:?}: {:?} -> {:?}",
                base,
                extra,
                before,
                after
            );
        }
    }
}
