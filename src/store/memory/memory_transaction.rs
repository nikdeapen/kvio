use crate::memory::MemoryIndex;
use crate::transact::{Durability, Isolation, Savepoint, Transaction};
use crate::{
    CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany, IndexTransaction,
    KeyValue, Scan, ScanKeys, Set, SetStamped,
};
use std::ops::Bound;

/// A transaction on a [MemoryStore](crate::memory::MemoryStore).
///
/// # Note
/// - Each read checks that the earlier reads still match.
#[derive(Debug)]
pub struct MemoryTransaction<'a> {
    transaction: IndexTransaction<'a, MemoryIndex>,
}

impl<'a> MemoryTransaction<'a> {
    //! Construction

    /// Creates the [MemoryTransaction] of the `transaction` on the store's entries.
    pub(super) fn new(transaction: IndexTransaction<'a, MemoryIndex>) -> Self {
        Self { transaction }
    }
}

impl Get for MemoryTransaction<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.transaction.get_into(key, value).await
    }
}

impl GetMany for MemoryTransaction<'_> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        self.transaction.get_many_into(keys, values).await
    }
}

impl Exists for MemoryTransaction<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.transaction.exists(key).await
    }
}

impl Set for MemoryTransaction<'_> {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.transaction.set(key, value).await
    }
}

impl SetStamped for MemoryTransaction<'_> {
    type Output = ();

    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<(), Error> {
        self.transaction.set_stamped(prefix, suffix, value).await
    }
}

impl Delete for MemoryTransaction<'_> {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.transaction.delete(key).await
    }
}

impl DeleteRange for MemoryTransaction<'_> {
    async fn delete_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<(), Error> {
        self.transaction.delete_range(start, end).await
    }
}

impl Scan for MemoryTransaction<'_> {
    async fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> Result<(), Error> {
        self.transaction
            .scan_into(start, end, direction, limit, entries)
            .await
    }
}

impl ScanKeys for MemoryTransaction<'_> {
    async fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        self.transaction
            .scan_keys_into(start, end, direction, limit, keys)
            .await
    }
}

impl CountRange for MemoryTransaction<'_> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        self.transaction.count_range(start, end).await
    }
}

impl Transaction for MemoryTransaction<'_> {
    fn isolation(&self) -> Isolation {
        self.transaction.isolation()
    }

    fn sequence(&self) -> u64 {
        self.transaction.sequence()
    }

    async fn savepoint(&self) -> Result<Savepoint, Error> {
        Ok(self.transaction.savepoint())
    }

    async fn rollback_to(&self, savepoint: Savepoint) -> Result<(), Error> {
        self.transaction.rollback_to(savepoint)
    }

    async fn commit_with_durability(self, _durability: Durability) -> Result<u64, Error> {
        self.transaction
            .commit_logged(|_, _| (), |_, ()| Ok(()))
            .await
    }
}
