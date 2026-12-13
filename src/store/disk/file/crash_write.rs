/// What happens to an unsynced write when a [MemoryFile](crate::disk::MemoryFile) crashes.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub(crate) enum CrashWrite {
    /// The write never reaches the disk.
    Lost,

    /// The write reaches the disk.
    Kept,

    /// Only the first `usize` bytes of the write reach the disk.
    Torn(usize),
}
