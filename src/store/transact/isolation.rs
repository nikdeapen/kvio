/// A level of isolation for a transaction.
#[must_use]
#[non_exhaustive]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug, Default)]
pub enum Isolation {
    /// Committed transactions act as if they ran one at a time.
    #[default]
    Serializable,

    /// Reads see a consistent snapshot at start, and concurrent writes to the same keys conflict.
    Snapshot,
}
