use crate::store::suite::{block_on, key_values};
use crate::transact::{Savepoint, Transaction};
use crate::{Delete, DeleteRange, Direction, Error, Get, KeyValue, Scan, Set, SetStamped, Store};
use std::ops::Bound;

/// Scans every entry of the `source`, in key order.
fn scan_all<S: Scan>(source: &S) -> Result<Vec<KeyValue>, Error> {
    block_on(source.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10))
}

pub(crate) fn rollback_discards_later_writes<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.set(b"b", b"new")), Ok(()));
    assert_eq!(block_on(transaction.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(transaction.delete(b"a")), Ok(()));
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(
        scan_all(&transaction),
        Ok(key_values(&[("a", "1"), ("b", "2")]))
    );
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "1"), ("b", "2")])));
}

pub(crate) fn rollback_without_later_writes<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"1".to_vec())));
}

pub(crate) fn writes_after_rollback<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(key_values(&[("b", "2")])));
}

pub(crate) fn rollback_again<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(block_on(transaction.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(scan_all(&transaction), Ok(key_values(&[("a", "1")])));
}

pub(crate) fn nested<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
    let outer: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    let inner: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(transaction.rollback_to(inner)), Ok(()));
    assert_eq!(
        scan_all(&transaction),
        Ok(key_values(&[("a", "1"), ("b", "2")]))
    );
    assert_eq!(block_on(transaction.rollback_to(outer)), Ok(()));
    assert_eq!(scan_all(&transaction), Ok(key_values(&[("a", "1")])));
}

pub(crate) fn rollback_removes_later_savepoints<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    let outer: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    let inner: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.rollback_to(outer)), Ok(()));
    assert_eq!(
        block_on(transaction.rollback_to(inner)),
        Err(Error::UnknownSavepoint)
    );
    assert_eq!(block_on(transaction.rollback_to(outer)), Ok(()));
}

pub(crate) fn savepoint_of_another_transaction<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    let other: S::Transaction<'_> = store.begin();
    let own: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    let foreign: Savepoint = block_on(other.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
    assert_eq!(
        block_on(transaction.rollback_to(foreign)),
        Err(Error::UnknownSavepoint)
    );
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(transaction.rollback_to(own)), Ok(()));
    assert_eq!(block_on(transaction.get(b"a")), Ok(None));
}

pub(crate) fn range_delete_rolls_back<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(scan_all(&transaction), Ok(Vec::default()));
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(
        scan_all(&transaction),
        Ok(key_values(&[("a", "1"), ("b", "2")]))
    );
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "1"), ("b", "2")])));
}

pub(crate) fn stamped_set_rolls_back<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"value")),
        Ok(())
    );
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "1")])));
}

pub(crate) fn reads_still_conflict<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    let savepoint: Savepoint = block_on(transaction.savepoint()).expect("savepoint");
    assert_eq!(block_on(transaction.get(b"key")), Ok(None));
    assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}
