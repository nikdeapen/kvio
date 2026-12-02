use crate::store::suite::{Model, Operation};

/// What one transaction did, and how it ended.
#[derive(Clone, Debug)]
pub(crate) struct Record {
    operations: Vec<Operation>,
    sequence: Option<u64>,
}

impl Record {
    //! Construction

    /// Creates the [Record] of a transaction that did the `operations`.
    ///
    /// # Note
    /// - The `sequence` is the number that its commit gave. A transaction that conflicted has none.
    pub(crate) fn new(operations: Vec<Operation>, sequence: Option<u64>) -> Self {
        Self {
            operations,
            sequence,
        }
    }
}

impl Record {
    //! Properties

    /// Gets the sequence number that the commit gave.
    pub(crate) fn sequence(&self) -> Option<u64> {
        self.sequence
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
