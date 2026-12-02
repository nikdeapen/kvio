use crate::transact::{Isolation, Transaction};
use crate::{
    CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany, KeyValue, Scan,
    ScanKeys, Set, SetStamped, Snapshot,
};
use std::ops::Bound;

/// A key-value store.
///
/// # Note
/// - A key can be any bytes, and so can a value. Both can be empty.
/// - Keys are ordered by their bytes as unsigned numbers. A key comes before the longer keys that
///   start with it.
/// - Its [Read](crate::Read) and [Write](crate::Write) operations each run in their own
///   transaction.
pub trait Store: Sync {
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

impl<S: Store> Get for S {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        let transaction: S::Transaction<'_> = self.begin();
        let exists: bool = transaction.get_into(key, value).await?;
        transaction.commit().await?;
        Ok(exists)
    }
}

impl<S: Store> GetMany for S {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.get_many_into(keys, values).await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> Exists for S {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        let transaction: S::Transaction<'_> = self.begin();
        let exists: bool = transaction.exists(key).await?;
        transaction.commit().await?;
        Ok(exists)
    }
}

impl<S: Store> Set for S {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.set(key, value).await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> SetStamped for S {
    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.set_stamped(prefix, suffix, value).await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> Delete for S {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction.delete(key).await?;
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

impl<S: Store> Scan for S {
    async fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction
            .scan_into(start, end, direction, limit, entries)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> ScanKeys for S {
    async fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        let transaction: S::Transaction<'_> = self.begin();
        transaction
            .scan_keys_into(start, end, direction, limit, keys)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl<S: Store> CountRange for S {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let transaction: S::Transaction<'_> = self.begin();
        let count: u64 = transaction.count_range(start, end).await?;
        transaction.commit().await?;
        Ok(count)
    }
}
