//! The one conversion from a Rust `u64` fact into a SQLite `INTEGER` column.
//! SQLite's `INTEGER` is a signed 64-bit value, so a fact above `i64::MAX` has
//! no column value at all, and two named answers exist: [`integer_column`]
//! REFUSES (the fact is load-bearing, so a substitute would be a different
//! number) and [`integer_column_absent`] stores SQL `NULL` for a column that is
//! itself optional. There is no numeric stand-in for either.

use std::fmt;

/// A `u64` fact with no SQLite `INTEGER` representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntegerColumnRange;

impl fmt::Display for IntegerColumnRange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "the value has no SQLite INTEGER representation (the column is a signed 64-bit value)",
        )
    }
}

impl std::error::Error for IntegerColumnRange {}

/// Store `value` in an `INTEGER` column, or refuse it.
///
/// # Errors
///
/// [`IntegerColumnRange`] when `value` exceeds `i64::MAX`.
pub fn integer_column<T>(value: T) -> Result<i64, IntegerColumnRange>
where
    T: TryInto<i64>,
{
    value.try_into().map_err(|_| IntegerColumnRange)
}

/// Store `value` in an OPTIONAL `INTEGER` column: a value with no column
/// representation stores SQL `NULL`, the column's own absence, so no reader ever
/// sees a number the writer never held.
#[must_use]
pub fn integer_column_absent<T>(value: T) -> Option<i64>
where
    T: TryInto<i64>,
{
    value.try_into().ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{integer_column, integer_column_absent, IntegerColumnRange};

    /// The first value with no column representation.
    const BEYOND: u64 = i64::MAX as u64 + 1;

    #[test]
    fn a_fact_beyond_the_column_domain_is_refused() {
        assert_eq!(integer_column(0), Ok(0));
        assert_eq!(integer_column(u64::MAX), Err(IntegerColumnRange));
        assert_eq!(integer_column(BEYOND), Err(IntegerColumnRange));
    }

    #[test]
    fn an_optional_column_stores_absence_rather_than_a_sentinel() {
        assert_eq!(integer_column_absent(7u64), Some(7));
        assert_eq!(integer_column_absent(i64::MAX as u64), Some(i64::MAX));
        assert_eq!(integer_column_absent(BEYOND), None);
        assert_eq!(integer_column_absent(u64::MAX), None);
    }

    /// The three historical behaviours — a `try_from` cast, a saturating
    /// `unwrap_or`, and a panicking `unwrap` — no longer appear anywhere in the
    /// crate: every column conversion names one of the two shapes here.
    #[test]
    fn no_site_spells_its_own_column_conversion() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        collect_offenders(&root, &mut offenders);
        offenders.sort();
        assert!(
            offenders.is_empty(),
            "column conversions outside this module: {offenders:?}"
        );
    }

    fn collect_offenders(dir: &Path, offenders: &mut Vec<String>) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => unreachable!("unreadable source tree at {}: {e}", dir.display()),
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                collect_offenders(&path, offenders);
                continue;
            }
            let Ok(source) = fs::read_to_string(&path) else {
                unreachable!("unreadable source file at {}", path.display());
            };
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let test_only =
                name.contains("test") || path.components().any(|part| part.as_os_str() == "tests");
            if path.extension().is_some_and(|ext| ext == "rs")
                && name != "integer_column.rs"
                && !test_only
            {
                let production = source
                    .split("#[cfg(test)]")
                    .next()
                    .unwrap_or(source.as_str());
                for needle in ["i64::try_from(", "unwrap_or(i64::MAX)"] {
                    if production.contains(needle) {
                        offenders.push(format!("{}: {needle}", path.display()));
                    }
                }
            }
        }
    }
}
