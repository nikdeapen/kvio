use crate::store::suite::{Model, Operation};

/// What one transaction did, and how it ended.
#[derive(Clone, Debug)]
pub(crate) struct Record {
    operations: Vec<Operation>,
    sequence: Option<u64>,

    /// The store sequence observed before the transaction began.
    min_sequence: u64,

    /// The store sequence observed after the transaction finished.
    max_sequence: u64,
}

impl Record {
    //! Construction

    /// Creates the [Record] of a transaction that did the `operations`.
    ///
    /// # Note
    /// - The `sequence` is the number that its commit gave. A transaction that conflicted has none.
    #[cfg(test)]
    pub(crate) fn new(operations: Vec<Operation>, sequence: Option<u64>) -> Self {
        Self::with_bounds(operations, sequence, 0, u64::MAX)
    }

    /// Creates the [Record] with real-time sequence bounds observed before begin and after end.
    pub(crate) fn with_bounds(
        operations: Vec<Operation>,
        sequence: Option<u64>,
        min_sequence: u64,
        max_sequence: u64,
    ) -> Self {
        Self {
            operations,
            sequence,
            min_sequence,
            max_sequence,
        }
    }
}

impl Record {
    //! Properties

    /// Gets the sequence number that the commit gave.
    pub(crate) fn sequence(&self) -> Option<u64> {
        self.sequence
    }

    /// Gets the sequence number observed before the transaction began.
    pub(crate) fn min_sequence(&self) -> u64 {
        self.min_sequence
    }

    /// Gets the sequence number observed after the transaction finished.
    pub(crate) fn max_sequence(&self) -> u64 {
        self.max_sequence
    }

    /// Checks whether the transaction wrote.
    pub(crate) fn is_write(&self) -> bool {
        self.operations.iter().any(Operation::is_write)
    }
}

impl Record {
    //! Replay

    /// Does the operations on the `model`, in order.
    ///
    /// # Note
    /// - It gives whether every read gave what the `model` gives. It stops at the first that
    ///   doesn't.
    pub(crate) fn replay(&self, model: &mut Model) -> bool {
        self.operations
            .iter()
            .all(|operation| operation.replay(model))
    }
}
