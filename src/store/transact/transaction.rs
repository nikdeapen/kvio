use crate::transact::{Durability, Isolation, Savepoint};
use crate::{Error, Read, SetStamped, Write};

/// A transaction on a [Store](crate::Store).
///
/// # Contract
/// These rules apply to all isolation levels.
///
/// - Reads see the transaction's own writes.
/// - Other transactions see its writes only after it commits.
/// - Dropping it without committing discards its writes.
/// - A commit that writes gets a higher sequence number than every commit before it.
/// - A commit that wrote nothing gets the sequence number of the last commit it saw.
pub trait Transaction: Read + Write + SetStamped<Output = ()> + Send + Sync {
    /// Gets the transaction's isolation level.
    fn isolation(&self) -> Isolation;

    /// Gets the sequence number of the last commit it saw.
    fn sequence(&self) -> u64;

    /// Makes a savepoint of the writes so far.
    fn savepoint(&self) -> impl Future<Output = Result<Savepoint, Error>> + Send;

    /// Discards the writes made after the `savepoint`.
    ///
    /// # Note
    /// - The savepoints made after it are gone. It stays, and can be rolled back to again.
    /// - The reads made after it still count: a change to what they read still conflicts.
    ///
    /// # Errors
    /// - [Error::UnknownSavepoint] if the savepoint isn't in the transaction.
    fn rollback_to(&self, savepoint: Savepoint) -> impl Future<Output = Result<(), Error>> + Send;

    /// Commits the transaction with `Immediate` durability and gives its sequence number.
    ///
    /// # Errors
    /// - [Error::Conflict] if it conflicts with another transaction.
    fn commit(self) -> impl Future<Output = Result<u64, Error>> + Send
    where
        Self: Sized,
    {
        self.commit_with_durability(Durability::Immediate)
    }

    /// Commits the transaction with the `durability` and gives its sequence number.
    ///
    /// # Errors
    /// - [Error::Conflict] if it conflicts with another transaction.
    fn commit_with_durability(
        self,
        durability: Durability,
    ) -> impl Future<Output = Result<u64, Error>> + Send;
}
