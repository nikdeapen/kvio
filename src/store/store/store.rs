use crate::transact::{Isolation, Transaction};
use crate::{Delete, DeleteRange, Error, Read, Set, SetStamped, Snapshot};
use std::ops::Bound;

/// A key-value store.
///
/// # Note
/// - A key can be any bytes, and so can a value. Both can be empty.
/// - Keys are ordered by their bytes as unsigned numbers. A key comes before the longer keys that
///   start with it.
/// - Its [Read](crate::Read) operations run on a snapshot, and its [Write](crate::Write)
///   operations each run in their own transaction.
pub trait Store: Read + Sync {
    type Transaction<'a>: Transaction
    where
        Self: 'a;

    /// A view of the store as it was at one moment.
    type Snapshot<'a>: Snapshot
    where
        Self: 'a;

    /// Begins a transaction with `Serializable` isolation.
    fn begin(&self) -> Self::Transaction<'_> {
        self.begin_with_isolation(Isolation::Serializable)
    }

    /// Begins a transaction with the `isolation`.
    fn begin_with_isolation(&self, isolation: Isolation) -> Self::Transaction<'_>;

    /// Takes a snapshot of the store as it is now.
    ///
    /// # Note
    /// - It sees every commit that ended before it was taken, and none that started after.
    /// - It never conflicts with a commit.
    fn snapshot(&self) -> Self::Snapshot<'_>;

    /// Gets the sequence number of the last commit.
    fn sequence(&self) -> u64;

    /// Makes every commit that ended before it started durable.
    fn sync(&self) -> impl Future<Output = Result<(), Error>> + Send;
}

impl<S: Store> Set for S {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.set(key, value).await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn set_many(&self, entries: &[(&[u8], &[u8])]) -> Result<(), Error> {
        if entries.is_empty() {
            return Ok(());
        }
        let transaction: S::Transaction<'_> = self.begin();
        for (key, value) in entries {
            transaction.set(key, value).await?;
        }
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> SetStamped for S {
    type Output = u64;

    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<u64, Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.set_stamped(prefix, suffix, value).await?;
        transaction.commit().await
    }
}

impl<S: Store> Delete for S {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.delete(key).await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn delete_many(&self, keys: &[&[u8]]) -> Result<(), Error> {
        if keys.is_empty() {
            return Ok(());
        }
        let transaction: S::Transaction<'_> = self.begin();
        for key in keys {
            transaction.delete(key).await?;
        }
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> DeleteRange for S {
    async fn delete_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.delete_range(start, end).await?;
        transaction.commit().await?;
        Ok(())
    }
}
