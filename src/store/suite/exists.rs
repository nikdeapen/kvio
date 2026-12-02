use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{Delete, DeleteRange, Error, Exists, Set, Store};
use std::ops::Bound;

pub(crate) fn missing<S: Store>(store: &S) {
    assert_eq!(block_on(store.exists(b"key")), Ok(false));
}

pub(crate) fn after_set<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.exists(b"key")), Ok(true));
    assert_eq!(block_on(store.exists(b"other")), Ok(false));
}

pub(crate) fn empty_value<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"")), Ok(()));
    assert_eq!(block_on(store.exists(b"key")), Ok(true));
}

pub(crate) fn after_delete<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.delete(b"key")), Ok(()));
    assert_eq!(block_on(store.exists(b"key")), Ok(false));
}

pub(crate) fn own_writes<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"a")), Ok(()));
    assert_eq!(block_on(transaction.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(transaction.exists(b"a")), Ok(false));
    assert_eq!(block_on(transaction.exists(b"b")), Ok(true));
    assert_eq!(block_on(transaction.exists(b"c")), Ok(true));
    assert_eq!(block_on(store.exists(b"a")), Ok(true));
    assert_eq!(block_on(store.exists(b"c")), Ok(false));
}

pub(crate) fn own_delete_range<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Excluded(b"b")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.exists(b"a")), Ok(false));
    assert_eq!(block_on(transaction.exists(b"b")), Ok(true));
}

pub(crate) fn set_conflicts<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.exists(b"key")), Ok(false));
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn delete_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.exists(b"key")), Ok(true));
    assert_eq!(block_on(store.delete(b"key")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn ignores_other_keys<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.exists(b"key")), Ok(false));
    assert_eq!(block_on(store.set(b"unrelated", b"value")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn snapshot_keeps_keys<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.delete(b"a")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(snapshot.exists(b"a")), Ok(true));
    assert_eq!(block_on(snapshot.exists(b"b")), Ok(false));
}
