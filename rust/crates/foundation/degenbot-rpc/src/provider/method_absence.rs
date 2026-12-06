//! What a refusal says about the METHOD — the crate's ONE answer, asked by the
//! BAL representation negotiation (which method may the endpoint serve?) and by
//! `degenbot-strategy`'s envelope negotiation (was the method itself refused?):
//! the JSON-RPC code EIP-1474 assigns decides alone, and only a code carrying no
//! disposition reaches the free-form text fallback.

use degenbot_core::errors::ProviderError;

/// `-32601`: "method not found" (EIP-1474).
const METHOD_NOT_FOUND: i64 = -32_601;

/// `-32004`: "method not supported" (EIP-1474).
///
/// The endpoint classification claims this code for `QuickNode`'s rate-limit
/// response, so a wire refusal normally arrives already wrapped as
/// [`ProviderError::RateLimited`] — which stays closed — and this branch serves
/// a node that answers it as a plain JSON-RPC error instead.
const METHOD_NOT_SUPPORTED: i64 = -32_004;

/// Absence phrases that can continue the word "method" and still mean the
/// method itself is missing.
const METHOD_ABSENCE_PHRASES: [&[&str]; 8] = [
    &["not", "found"],
    &["not", "supported"],
    &["not", "available"],
    &["does", "not", "exist"],
    &["missing"],
    &["unknown"],
    &["unsupported"],
    &["unavailable"],
];

/// Absence words that can precede "method" ("unknown method").
const METHOD_ABSENCE_WORDS: [&str; 4] = ["unknown", "unsupported", "unavailable", "missing"];

/// EIP-1474's REQUEST dispositions: `-32700` parse error, `-32600` invalid
/// request, `-32602` invalid params, `-32603` internal error.
///
/// A node answering one of these has assigned the refusal to the REQUEST, so
/// its message is never read as a claim about the method: an `invalid params`
/// refusal that names `debug_getRawBlockAccessList` as missing says THIS call
/// was malformed, not that the endpoint lacks the method. Adding a code is one
/// line here — not a match-arm edit.
const REQUEST_DISPOSITION_CODES: [i64; 4] = [-32_700, -32_600, -32_602, -32_603];

/// What a refusal says about the METHOD — the one question the BAL negotiation
/// asks of every failed raw acquisition.
///
/// The arms are ordered by the trust the protocol earns the evidence. A JSON-RPC
/// code EIP-1474 assigns is the node's whole disposition, so it decides alone;
/// only a code EIP-1474 leaves to the implementation reaches
/// [`free_form_names_a_missing_method`], the NAMED FALLBACK for nodes that
/// answer an unknown method in prose with a generic or non-standard code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodAbsence {
    /// The node's own code says it does not serve the method: `-32601`
    /// (EIP-1474) or `-32004` where the endpoint answers it as a plain
    /// JSON-RPC error. The code wins whatever its message is about.
    Code,
    /// A code carrying no disposition of its own, read by the text fallback.
    FreeFormText,
    /// The refusal is about this request or this answer, never about serving
    /// the method.
    PerRequest,
}

/// Whether this refusal says the node does not serve the method, as opposed to
/// failing to serve ONE answer.
///
/// The verdict is [`MethodAbsence`]'s, and this predicate only collapses it:
/// the two method-absence codes mean exactly that, the four request
/// dispositions mean exactly that is not the question being answered, and a
/// code with no protocol disposition of its own is read by the fallback — which
/// demands that the absence phrase continue the word "method" (a method's own
/// qualified name or a copula may sit in between), so "invalid method
/// parameter: block not found" and "method handler failed: unknown block" stay
/// per-answer failures. Widening it to those would turn every pruning/reorg
/// outage into a second BAL request.
#[must_use]
pub fn is_unsupported_method(error: &ProviderError) -> bool {
    match classify_method_absence(error) {
        MethodAbsence::Code | MethodAbsence::FreeFormText => true,
        MethodAbsence::PerRequest => false,
    }
}

/// Classify a refusal: the JSON-RPC code first, the free-form text only where
/// the code says nothing.
///
/// [# The code is the node's disposition]
///
/// `-32601` and `-32004` answer this question outright, so their message is
/// never consulted — a `-32601` whose text is about a missing block is still a
/// missing method. EIP-1474's request dispositions are equally final in the
/// other direction: `-32602`, `-32603`, `-32600` and `-32700` assign the
/// refusal to the request, so a message that happens to name a missing method
/// is that request's own failure.
///
/// [# The fallback is only for codes with no disposition]
///
/// Every other code — the reserved `-32000`..`-32099` server-error band, a
/// provider's own non-standard code — leaves the protocol's vocabulary
/// silent, so the node's message is the only evidence there is.
#[must_use]
pub fn classify_method_absence(error: &ProviderError) -> MethodAbsence {
    let ProviderError::RpcError { code, message } = error else {
        return MethodAbsence::PerRequest;
    };
    match *code {
        METHOD_NOT_FOUND | METHOD_NOT_SUPPORTED => MethodAbsence::Code,
        code if REQUEST_DISPOSITION_CODES.contains(&code) => MethodAbsence::PerRequest,
        _ => {
            if free_form_names_a_missing_method(message) {
                MethodAbsence::FreeFormText
            } else {
                MethodAbsence::PerRequest
            }
        }
    }
}

/// THE NAMED FALLBACK: whether `message` names the method as absent, never the
/// block, slot or state it was asked about.
///
/// Reached only from [`classify_method_absence`]'s code-with-no-disposition
/// arm: a node that answers a code has already been read by that code.
fn free_form_names_a_missing_method(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    let tokens: Vec<&str> = lowered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().enumerate().any(|(index, token)| {
        *token == "method"
            && (preceded_by_absence_word(&tokens, index)
                || continues_with_absence_phrase(&tokens, index + 1))
    })
}

/// "unknown method", "unsupported method": an absence word immediately before
/// the word "method", with the phrase ending there or naming the method itself.
fn preceded_by_absence_word(tokens: &[&str], index: usize) -> bool {
    index > 0
        && METHOD_ABSENCE_WORDS.contains(&tokens[index - 1])
        && tokens.get(index + 1).is_none_or(|next| intervenes(next))
}

/// "method not found", "method <name> does not exist", "method is not
/// supported". One ordinary word between "method" and the absence phrase means
/// the sentence is about something else ("method parameter: block not found").
fn continues_with_absence_phrase(tokens: &[&str], mut index: usize) -> bool {
    let mut skipped = 0;
    while index < tokens.len() && skipped < 2 && intervenes(tokens[index]) {
        index += 1;
        skipped += 1;
    }
    index < tokens.len()
        && METHOD_ABSENCE_PHRASES
            .iter()
            .any(|phrase| tokens[index..].starts_with(phrase))
}

/// Whether this token can sit between "method" and its absence phrase: the
/// method's own qualified name (`debug_getRawBlockAccessList`) or a copula.
fn intervenes(token: &str) -> bool {
    token.contains('_') || matches!(token, "is" | "was")
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The classification itself: the two EIP-1474 method codes and a message
    /// that names the method as absent qualify; a per-answer refusal, a rate
    /// limit, or a transport failure never does.
    #[test]
    fn only_method_absence_refusals_classify_as_unsupported() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        for unsupported in [
            refusal(-32_601, "method not found"),
            refusal(-32_004, "method not supported"),
            refusal(-32_000, "method debug_getRawBlockAccessList not found"),
            refusal(-32_000, "method eth_getBlockAccessList is not supported"),
            refusal(
                -32_000,
                "the method debug_getRawBlockAccessList does not exist",
            ),
            refusal(-32_000, "unknown method: debug_getRawBlockAccessList"),
            refusal(-32_000, "Unsupported method eth_getBlockAccessList"),
            refusal(-32_000, "method unavailable"),
            refusal(-32_000, "Method not found."),
        ] {
            assert!(is_unsupported_method(&unsupported), "{unsupported:?}");
        }
        for closed in [
            refusal(-32_000, "block not found"),
            refusal(-32_000, "invalid method parameter: block not found"),
            refusal(-32_000, "method handler failed: unknown block"),
            refusal(-32_000, "unknown method parameter: block not found"),
            refusal(-32_000, "Method parameter: block not found."),
            refusal(-32_000, "missing trie node"),
            refusal(
                -32_000,
                "method eth_getBlockAccessList returned no accounts",
            ),
            ProviderError::RateLimited {
                message: "rate limit exceeded".to_string(),
            },
            ProviderError::Timeout {
                message: "timed out".to_string(),
            },
        ] {
            assert!(!is_unsupported_method(&closed), "{closed:?}");
        }
    }

    /// THE CODE IS THE NODE'S DISPOSITION: a `-32601`/`-32004` refusal says the
    /// method is absent whatever its own message is about, because the code has
    /// already answered the question the classifier asks.
    #[test]
    fn a_method_absence_code_wins_over_a_message_about_something_else() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        for unsupported in [
            refusal(-32_601, "block not found"),
            refusal(-32_601, "invalid method parameter: block not found"),
            refusal(-32_601, ""),
            refusal(-32_004, "the requested block is unavailable"),
        ] {
            assert!(is_unsupported_method(&unsupported), "{unsupported:?}");
        }
    }

    /// THE CODE WINS THE OTHER WAY TOO: EIP-1474 assigns `-32700`, `-32600`,
    /// `-32602` and `-32603` to the REQUEST, so a message that happens to name a
    /// missing method is that request's own failure — never evidence that the
    /// node does not serve the method.
    #[test]
    fn a_request_disposition_code_wins_over_a_message_naming_a_missing_method() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        for closed in [
            refusal(
                -32_602,
                "invalid params: method debug_getRawBlockAccessList not found",
            ),
            refusal(
                -32_603,
                "internal error: method eth_getBlockAccessList does not exist",
            ),
            refusal(-32_600, "invalid request: unknown method"),
            refusal(-32_700, "parse error: method not found"),
        ] {
            assert!(!is_unsupported_method(&closed), "{closed:?}");
        }
    }

    /// The typed verdict per evidence: an EIP-1474 method code names its own arm,
    /// a code with no disposition plus a message that names the method reaches
    /// the fallback's arm, and every other refusal is per-request.
    #[test]
    fn the_classifier_names_the_evidence_behind_its_verdict() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        assert_eq!(
            classify_method_absence(&refusal(-32_601, "block not found")),
            MethodAbsence::Code
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_004, "")),
            MethodAbsence::Code
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_000, "method not found")),
            MethodAbsence::FreeFormText
        );
        assert_eq!(
            classify_method_absence(&refusal(-3, "unknown method")),
            MethodAbsence::FreeFormText
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_602, "method not found")),
            MethodAbsence::PerRequest
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_000, "block not found")),
            MethodAbsence::PerRequest
        );
        assert_eq!(
            classify_method_absence(&ProviderError::RateLimited {
                message: "rate limit exceeded".to_string(),
            }),
            MethodAbsence::PerRequest
        );
    }

    /// THE NAMED FALLBACK over its own population: the free-form shapes no code
    /// distinguishes, and the per-answer shapes it must refuse to read that way.
    #[test]
    fn the_free_form_fallback_reads_only_a_message_that_names_the_method() {
        for names_it in [
            "method not found",
            "Method not found.",
            "method debug_getRawBlockAccessList not found",
            "method eth_getBlockAccessList is not supported",
            "the method debug_getRawBlockAccessList does not exist",
            "unknown method: debug_getRawBlockAccessList",
            "Unsupported method eth_getBlockAccessList",
            "method unavailable",
        ] {
            assert!(free_form_names_a_missing_method(names_it), "{names_it}");
        }
        for per_answer in [
            "block not found",
            "invalid method parameter: block not found",
            "method handler failed: unknown block",
            "unknown method parameter: block not found",
            "Method parameter: block not found.",
            "missing trie node",
            "method eth_getBlockAccessList returned no accounts",
        ] {
            assert!(
                !free_form_names_a_missing_method(per_answer),
                "{per_answer}"
            );
        }
    }
}
