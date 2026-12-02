use crate::store::suite::{block_on, key_values};
use crate::transact::Transaction;
use crate::{DeleteRange, Direction, Error, Get, KeyValue, Scan, Set, Store};
use std::ops::Bound;

/// Sets the keys `a`, `b`, `c` and `d` to their own names.
fn set_four<S: Store>(store: &S) {
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
}

/// Scans every entry of the `source`, in key order.
fn scan_all<S: Scan>(source: &S) -> Result<Vec<KeyValue>, Error> {
    block_on(source.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10))
}

pub(crate) fn in_range<S: Store>(store: &S) {
    set_four(store);
    let deleted: Result<(), Error> =
        block_on(store.delete_range(Bound::Included(b"b"), Bound::Included(b"c")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(store.get(b"b")), Ok(None));
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "a"), ("d", "d")])));
}

pub(crate) fn bounds<S: Store>(store: &S) {
    set_four(store);
    let excluded: Result<(), Error> =
        block_on(store.delete_range(Bound::Excluded(b"a"), Bound::Excluded(b"d")));
    assert_eq!(excluded, Ok(()));
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "a"), ("d", "d")])));
    let below: Result<(), Error> =
        block_on(store.delete_range(Bound::Unbounded, Bound::Included(b"a")));
    assert_eq!(below, Ok(()));
    assert_eq!(scan_all(store), Ok(key_values(&[("d", "d")])));
    let all: Result<(), Error> = block_on(store.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(all, Ok(()));
    assert_eq!(scan_all(store), Ok(Vec::default()));
}

pub(crate) fn empty_range<S: Store>(store: &S) {
    set_four(store);
    let equal: Result<(), Error> =
        block_on(store.delete_range(Bound::Excluded(b"b"), Bound::Excluded(b"b")));
    assert_eq!(equal, Ok(()));
    let backwards: Result<(), Error> =
        block_on(store.delete_range(Bound::Included(b"c"), Bound::Included(b"b")));
    assert_eq!(backwards, Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let own: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Included(b"d"), Bound::Excluded(b"a")));
    assert_eq!(own, Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    let four: Vec<KeyValue> = key_values(&[("a", "a"), ("b", "b"), ("c", "c"), ("d", "d")]);
    assert_eq!(scan_all(store), Ok(four));
}

pub(crate) fn without_keys<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"a")), Ok(()));
    let deleted: Result<(), Error> =
        block_on(store.delete_range(Bound::Included(b"b"), Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "a")])));
}

pub(crate) fn own_delete_hides_keys<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Included(b"a"), Bound::Included(b"b")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.get(b"a")), Ok(None));
    assert_eq!(block_on(transaction.get(b"c")), Ok(Some(b"c".to_vec())));
    assert_eq!(
        scan_all(&transaction),
        Ok(key_values(&[("c", "c"), ("d", "d")]))
    );
    let reversed: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert_eq!(reversed, Ok(key_values(&[("d", "d"), ("c", "c")])));
    let limited: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 1));
    assert_eq!(limited, Ok(key_values(&[("c", "c")])));
}

pub(crate) fn hidden_until_commit<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Excluded(b"d")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"a".to_vec())));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(key_values(&[("d", "d")])));
}

pub(crate) fn drop_discards<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"a")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    drop(transaction);
    assert_eq!(scan_all(store), Ok(key_values(&[("a", "a")])));
}

pub(crate) fn set_after_is_kept<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"new")), Ok(()));
    assert_eq!(block_on(transaction.get(b"b")), Ok(Some(b"new".to_vec())));
    assert_eq!(scan_all(&transaction), Ok(key_values(&[("b", "new")])));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(key_values(&[("b", "new")])));
}

pub(crate) fn set_before_is_deleted<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"a")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"new")), Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"new")), Ok(()));
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.get(b"a")), Ok(None));
    assert_eq!(block_on(transaction.get(b"b")), Ok(None));
    assert_eq!(scan_all(&transaction), Ok(Vec::default()));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(Vec::default()));
}

pub(crate) fn deletes_keys_committed_before_it<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"a")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(store.set(b"b", b"b")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_all(store), Ok(Vec::default()));
}

pub(crate) fn conflicts_with_get<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"b")), Ok(Some(b"b".to_vec())));
    let deleted: Result<(), Error> =
        block_on(store.delete_range(Bound::Included(b"a"), Bound::Included(b"c")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn conflicts_with_scan<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> = block_on(transaction.scan(
        Bound::Included(b"a"),
        Bound::Included(b"b"),
        Direction::Forward,
        10,
    ));
    assert_eq!(scanned, Ok(key_values(&[("a", "a"), ("b", "b")])));
    let deleted: Result<(), Error> =
        block_on(store.delete_range(Bound::Included(b"b"), Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn ignores_reads_outside_range<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"a".to_vec())));
    let scanned: Result<Vec<KeyValue>, Error> = block_on(transaction.scan(
        Bound::Unbounded,
        Bound::Included(b"b"),
        Direction::Forward,
        10,
    ));
    assert_eq!(scanned, Ok(key_values(&[("a", "a"), ("b", "b")])));
    let deleted: Result<(), Error> =
        block_on(store.delete_range(Bound::Excluded(b"b"), Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn snapshot_keeps_keys<S: Store>(store: &S) {
    set_four(store);
    let snapshot: S::Snapshot<'_> = store.snapshot();
    let deleted: Result<(), Error> =
        block_on(store.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    let four: Vec<KeyValue> = key_values(&[("a", "a"), ("b", "b"), ("c", "c"), ("d", "d")]);
    assert_eq!(scan_all(&snapshot), Ok(four));
    assert_eq!(scan_all(store), Ok(Vec::default()));
}
