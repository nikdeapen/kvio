use crate::transact::{Durability, Isolation};
use crate::{Error, Read, Write};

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
pub trait Transaction: Read + Write + Send + Sync {
    /// Gets the transaction's isolation level.
    fn isolation(&self) -> Isolation;

    /// Gets the sequence number of the last commit it saw.
    fn sequence(&self) -> u64;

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
