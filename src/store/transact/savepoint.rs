/// A point in the writes of a [Transaction](crate::transact::Transaction) to roll back to.
///
/// # Note
/// - The store that makes a savepoint chooses its id.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct Savepoint {
    id: u64,
}

impl Savepoint {
    //! Construction

    /// Creates the [Savepoint] with the `id`.
    pub fn new(id: u64) -> Self {
        Self { id }
    }
}

impl Savepoint {
    //! Properties

    /// Gets the id.
    pub fn id(&self) -> u64 {
        self.id
    }
}
