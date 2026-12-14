use crate::disk::{DiskStore, EncodedRecord, Log, StoreFile, Tree};
use crate::transact::{Durability, Isolation, Savepoint, Transaction};
use crate::{
    CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany, IndexTransaction,
    KeyRange, KeyValue, KeyWrites, Scan, ScanKeys, Set, SetStamped,
};
use std::ops::Bound;

/// A transaction on a [DiskStore](crate::disk::DiskStore).
///
/// # Note
/// - Its commit appends its writes to the store's log before it applies them.
/// - Then it writes changed pages early, if they count for more bytes than the store keeps.
#[derive(Debug)]
pub struct DiskTransaction<'a> {
    transaction: IndexTransaction<'a, Tree>,
    store: &'a DiskStore,
}

impl<'a> DiskTransaction<'a> {
    //! Construction

    /// Creates the [DiskTransaction] of the `transaction` on the entries of the `store`.
    pub(super) fn new(transaction: IndexTransaction<'a, Tree>, store: &'a DiskStore) -> Self {
        Self { transaction, store }
    }
}

impl Get for DiskTransaction<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.transaction.get_into(key, value).await
    }
}

impl GetMany for DiskTransaction<'_> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        self.transaction.get_many_into(keys, values).await
    }
}

impl Exists for DiskTransaction<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.transaction.exists(key).await
    }
}

impl Set for DiskTransaction<'_> {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.transaction.set(key, value).await
    }
}

impl SetStamped for DiskTransaction<'_> {
    type Output = ();

    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<(), Error> {
        self.transaction.set_stamped(prefix, suffix, value).await
    }
}

impl Delete for DiskTransaction<'_> {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.transaction.delete(key).await
    }
}

impl DeleteRange for DiskTransaction<'_> {
    async fn delete_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<(), Error> {
        self.transaction.delete_range(start, end).await
    }
}

impl Scan for DiskTransaction<'_> {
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

impl ScanKeys for DiskTransaction<'_> {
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

impl CountRange for DiskTransaction<'_> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        self.transaction.count_range(start, end).await
    }
}

impl Transaction for DiskTransaction<'_> {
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

    async fn commit_with_durability(self, durability: Durability) -> Result<u64, Error> {
        let (store, log): (&DiskStore, &Log<StoreFile>) = (self.store, self.store.log());
        let mut logged: bool = false;
        let encode = |ranges: &[KeyRange], keys: &KeyWrites| EncodedRecord::new(ranges, keys);
        let commit = self.transaction.commit_logged(encode, |sequence, record| {
            logged = true;
            log.append_encoded(sequence, record)
        });
        let sequence: u64 = commit.await?;
        if logged && durability == Durability::Immediate {
            log.flush_to(sequence).await?;
        }
        if logged {
            store.write_early().await;
        }
        Ok(sequence)
    }
}
