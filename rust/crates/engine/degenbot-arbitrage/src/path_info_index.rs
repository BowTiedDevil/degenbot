//! The one path-id -> [`PathInfo`] join index shared by the dispatch leaf and
//! the batch executor's assembly/merge stages. Entries keep first-appearance
//! order for the render source while lookups stay keyed by path id.

use std::collections::HashMap;

use degenbot_execution::PathInfo;

/// Ordered, keyed path-info index: one owner for the join fact carried across
/// the dispatch fan-out, the assembled batch, and the merged payload outcome.
#[derive(Clone, Debug, Default)]
pub struct PathInfoIndex {
    entries: Vec<(u64, PathInfo)>,
    positions: HashMap<u64, usize>,
}

impl PathInfoIndex {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or replace) one path's info; first-appearance order is kept.
    pub fn insert(&mut self, path_id: u64, path_info: PathInfo) -> Option<PathInfo> {
        if let Some(&position) = self.positions.get(&path_id) {
            return Some(std::mem::replace(&mut self.entries[position].1, path_info));
        }
        self.positions.insert(path_id, self.entries.len());
        self.entries.push((path_id, path_info));
        None
    }

    /// Absorb another index's entries, preserving each entry's first-seen slot.
    pub fn extend(&mut self, other: Self) {
        for (path_id, path_info) in other.entries {
            self.insert(path_id, path_info);
        }
    }

    /// Look up the resolved path info for `path_id`.
    #[must_use]
    pub fn get(&self, path_id: u64) -> Option<&PathInfo> {
        self.positions
            .get(&path_id)
            .map(|&position| &self.entries[position].1)
    }

    /// Iterate entries in first-appearance order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &PathInfo)> {
        self.entries.iter().map(|(path_id, info)| (*path_id, info))
    }

    /// Number of distinct path ids.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index holds no path info.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl FromIterator<(u64, PathInfo)> for PathInfoIndex {
    fn from_iter<I: IntoIterator<Item = (u64, PathInfo)>>(iter: I) -> Self {
        let mut index = Self::new();
        for (path_id, path_info) in iter {
            index.insert(path_id, path_info);
        }
        index
    }
}
