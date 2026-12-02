use crate::{Direction, IndexEntry, KeyRange, KeyWrites};
use std::ops::Bound;

/// The committed entries of a store, by key.
///
/// # Note
/// - Each entry has the version of the commit that wrote it last.
pub(crate) trait Index: Send + Sync {
    /// Gets the version of the last commit.
    fn version(&self) -> u64;

    /// Gets the entry of the `key`.
    fn get(&self, key: &[u8]) -> Option<IndexEntry<'_>>;

    /// Gets the entries between the `start` and the `end` with their keys, in the `direction`.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    fn range<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
    ) -> impl Iterator<Item = (&'a [u8], IndexEntry<'a>)>;

    /// Applies a commit at the `sequence` number. It deletes the `ranges`, then writes the `keys`.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    fn apply(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites);
}
