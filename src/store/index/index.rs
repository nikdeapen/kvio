use crate::{Direction, Error, IndexEntry, KeyRange, KeyWrites};
use std::ops::Bound;

/// A committed entry with its key, unless the index is missing the part it's in.
///
/// # Note
/// - `S` is where a value in the index's file is. `M` is a part of the index to load.
pub(crate) type Committed<'a, S, M> = Result<(&'a [u8], IndexEntry<'a, S>), M>;

/// The committed entries of a store, by key.
///
/// # Note
/// - Each entry has the version of the commit that wrote it last.
/// - Parts of it can be in a file and yet to be loaded. A read that needs one stops at it.
/// - A part is loaded without a lock on the index, then added to it.
/// - A value can be in the file only. It's read from there without a lock, under a pin.
/// - Parts can be dropped from memory. A read that loads a part holds the others it used.
pub(crate) trait Index: Send + Sync {
    /// The file that the parts of the index are loaded from.
    type File: Sync;

    /// A part of the index that is yet to be loaded, which a read stopped at.
    type Missing: Send;

    /// A part of the index that was loaded, to add to it.
    type Loaded: Send;

    /// Where a value that is in the file only is.
    type Stored: Copy + Send + Sync;

    /// Gets the version of the last commit.
    fn version(&self) -> u64;

    /// Gets the entry of the `key`.
    ///
    /// # Errors
    /// - The part of the index that the key is in, if it's yet to be loaded.
    fn get(&self, key: &[u8]) -> Result<Option<IndexEntry<'_, Self::Stored>>, Self::Missing> {
        self.get_at(key, self.version())
    }

    /// Gets the entry of the `key` as of the `version`.
    ///
    /// # Note
    /// - The `version` is the current one or a pinned one.
    ///
    /// # Errors
    /// - The part of the index that the key is in, if it's yet to be loaded.
    fn get_at(
        &self,
        key: &[u8],
        version: u64,
    ) -> Result<Option<IndexEntry<'_, Self::Stored>>, Self::Missing>;

    /// Gets the entries between the `start` and the `end` with their keys, in the `direction`.
    ///
    /// # Note
    /// - It stops at a part of the index that is yet to be loaded, and gives it as an error.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    fn range<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
    ) -> impl Iterator<Item = Committed<'a, Self::Stored, Self::Missing>> {
        self.range_at(start, end, direction, self.version())
    }

    /// Gets the entries between the `start` and the `end` as of the `version`, in the `direction`.
    ///
    /// # Note
    /// - The `version` is the current one or a pinned one.
    /// - It stops at a part of the index that is yet to be loaded, and gives it as an error.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    fn range_at<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
        version: u64,
    ) -> impl Iterator<Item = Committed<'a, Self::Stored, Self::Missing>>;

    /// Gets a part of the index that is yet to be loaded, which a commit of the writes needs.
    ///
    /// # Note
    /// - The commit deletes the `ranges`, then writes the `keys`.
    fn missing<'k>(
        &self,
        ranges: &[KeyRange],
        keys: impl Iterator<Item = &'k [u8]>,
    ) -> Option<Self::Missing>;

    /// Loads the `missing` part of the index from the `file`.
    ///
    /// # Errors
    /// - An I/O error if the part can't be read, or [Error::Corrupt] if it isn't whole.
    fn load(
        file: &Self::File,
        missing: Self::Missing,
    ) -> impl Future<Output = Result<Self::Loaded, Error>> + Send;

    /// Adds the `loaded` part, unless the index changed since the part was missing.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the loaded part violates the index invariants.
    fn add_loaded(&mut self, loaded: Self::Loaded) -> Result<(), Error>;

    /// Gets the time that the read which stopped at the `missing` part marked its uses with.
    ///
    /// # Note
    /// - A hold from the time keeps the parts that the read used. See [Index::hold].
    fn use_time(missing: &Self::Missing) -> u64;

    /// Holds the parts used at the `time` or later in memory, until the hold is released.
    ///
    /// # Note
    /// - A part loaded after the hold counts as used after it.
    fn hold(&self, time: u64);

    /// Releases a hold of the parts used at the `time` or later.
    ///
    /// # Note
    /// - It gives whether the index has parts over its budget that [Index::trim] can drop.
    ///
    /// # Panics
    /// - If there is no such hold.
    fn release(&self, time: u64) -> bool;

    /// Drops unheld parts from memory down to the index's budget.
    fn trim(&mut self);

    /// Pins the current version, so the index keeps the values that a read as of it sees.
    ///
    /// # Note
    /// - It gives the version. Unpin it once its reads are done.
    /// - A value that is in the file stays there while a version that sees it is pinned.
    fn pin(&self) -> u64;

    /// Unpins the `version`, after a pin of it.
    ///
    /// # Panics
    /// - If the `version` isn't pinned.
    fn unpin(&self, version: u64);

    /// Reads the `stored` value from the `file` into the `buffer`.
    ///
    /// # Note
    /// - A version that sees the value must be pinned while it's read.
    ///
    /// # Errors
    /// - An I/O error if the value can't be read, or [Error::Corrupt] if it isn't whole.
    fn read_value(
        file: &Self::File,
        stored: Self::Stored,
        buffer: &mut Vec<u8>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Applies a commit at the `sequence` number. It deletes the `ranges`, then writes the `keys`.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    /// - If a part that the commit needs is yet to be loaded. See [Index::missing].
    fn apply(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites);
}
