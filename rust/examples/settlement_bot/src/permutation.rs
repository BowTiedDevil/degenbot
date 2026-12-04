//! The driver's permutation filter — an enumeration input, not a policy.
//!
//! Mirrors `src/degenbot/runner/build_paths.py`'s `_parse_permutation_filter` /
//! `_pool_types_from_filter`: a set of per-depth family permutations narrows
//! which pool kinds the graph build requests and which kind each depth admits.
//!
//! Path-composition RULES (hop bounds, token allow/deny, the duplicate-pool
//! guard, the liquidity floor) are the core's and are never restated here: this
//! driver builds the core's `PathCompositionView` from its own hop facts and
//! asks `CrawlPathPolicy` for the verdict (`crate::pipeline`).

use std::collections::BTreeSet;

use degenbot::pathfinding::PoolKind;

/// The parsed permutation filter (`{'V3-V4-V3'}` → per-depth allowed sets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermutationFilter {
    /// Allowed pool kinds at each depth; `None` = any kind at that depth.
    pub per_depth: Vec<Option<Vec<PoolKind>>>,
    /// The pool kinds mentioned anywhere in the filter (the discovery
    /// `pool_types` analogue — `_pool_types_from_filter`).
    pub pool_kinds: Vec<PoolKind>,
}

/// Parse a set of permutation strings (`V2`/`V3`/`V4` joined by `-`) into a
/// [`PermutationFilter`].
///
/// Mirrors `_parse_permutation_filter` + `_pool_types_from_filter`: every
/// permutation must have the same depth; a depth where all permutations
/// allow every kind collapses to `None`; the pool-kind set is every kind
/// mentioned.
///
/// # Errors
///
/// Returns a human-readable error for an unknown version tag or mixed depths
/// (the Python `ValueError` messages).
pub fn parse_permutation_filter<S: AsRef<str>>(
    perms: &BTreeSet<S>,
) -> Result<Option<PermutationFilter>, String> {
    if perms.is_empty() {
        return Ok(None);
    }
    let mut parsed: Vec<Vec<PoolKind>> = Vec::with_capacity(perms.len());
    for perm in perms {
        let parts: Vec<&str> = perm.as_ref().split('-').collect();
        let mut kinds: Vec<PoolKind> = Vec::with_capacity(parts.len());
        for part in &parts {
            let kind = match *part {
                "V2" => PoolKind::V2,
                "V3" => PoolKind::V3,
                "V4" => PoolKind::V4,
                other => {
                    return Err(format!(
                        "Invalid permutation '{}': unknown version tag {other}",
                        perm.as_ref()
                    ));
                }
            };
            kinds.push(kind);
        }
        parsed.push(kinds);
    }
    let depth = parsed[0].len();
    if parsed.iter().any(|p| p.len() != depth) {
        let rendered: Vec<&str> = perms.iter().map(AsRef::as_ref).collect();
        return Err(format!(
            "All permutations must have the same depth, got: {rendered:?}"
        ));
    }

    let all_kinds = [PoolKind::V2, PoolKind::V3, PoolKind::V4];
    let mut per_depth: Vec<Option<Vec<PoolKind>>> = Vec::with_capacity(depth);
    for d in 0..depth {
        let mut allowed: Vec<PoolKind> = Vec::new();
        for perm in &parsed {
            if !allowed.contains(&perm[d]) {
                allowed.push(perm[d]);
            }
        }
        if allowed.len() == all_kinds.len() {
            per_depth.push(None);
        } else {
            per_depth.push(Some(allowed));
        }
    }

    let mut pool_kinds: Vec<PoolKind> = Vec::new();
    for perm in &parsed {
        for kind in perm {
            if !pool_kinds.contains(kind) {
                pool_kinds.push(*kind);
            }
        }
    }

    Ok(Some(PermutationFilter {
        per_depth,
        pool_kinds,
    }))
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests assert on known-valid inputs")]
mod tests {
    use super::*;

    #[test]
    fn permutation_parse_single_per_depth() {
        let perms: BTreeSet<String> = BTreeSet::from(["V3-V4-V3".to_string()]);
        let filter = parse_permutation_filter(&perms).unwrap().unwrap();
        assert_eq!(
            filter.per_depth,
            vec![
                Some(vec![PoolKind::V3]),
                Some(vec![PoolKind::V4]),
                Some(vec![PoolKind::V3]),
            ]
        );
        assert_eq!(filter.pool_kinds, vec![PoolKind::V3, PoolKind::V4]);
    }

    #[test]
    fn permutation_parse_union_and_collapse() {
        let perms: BTreeSet<String> = BTreeSet::from(["V2-V3".to_string(), "V3-V4".to_string()]);
        let filter = parse_permutation_filter(&perms).unwrap().unwrap();
        assert_eq!(
            filter.per_depth,
            vec![
                Some(vec![PoolKind::V2, PoolKind::V3]),
                Some(vec![PoolKind::V3, PoolKind::V4]),
            ]
        );
        // Witness the None collapse: all three kinds at a depth is
        // indistinguishable from no filter, so the implementation stores None.
        let all_perms: BTreeSet<String> = BTreeSet::from([
            "V2-V3-V4".to_string(),
            "V3-V4-V2".to_string(),
            "V4-V2-V3".to_string(),
        ]);
        let all = parse_permutation_filter(&all_perms).unwrap().unwrap();
        assert_eq!(all.per_depth.len(), 3);
        assert!(all.per_depth.iter().all(Option::is_none));
    }

    #[test]
    fn permutation_unknown_tag_and_mixed_depth_error() {
        let bad: BTreeSet<String> = BTreeSet::from(["V9-V3".to_string()]);
        assert!(parse_permutation_filter(&bad).is_err());
        let mixed: BTreeSet<String> = BTreeSet::from(["V2-V3".to_string(), "V3".to_string()]);
        assert!(parse_permutation_filter(&mixed)
            .unwrap_err()
            .contains("same depth"));
    }
}
