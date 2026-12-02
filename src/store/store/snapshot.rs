use crate::Read;

/// A view of a [Store](crate::Store) as it was at one moment.
pub trait Snapshot: Read + Send + Sync {
    /// Gets the sequence number of the last commit it sees.
    fn sequence(&self) -> u64;
}
