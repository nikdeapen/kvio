use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{Delete, DeleteRange, Direction, Error, ScanKeys, Set, Store};
use std::ops::Bound;

/// Sets the keys `a`, `b`, `c` and `d` to their own names.
fn set_four<S: Store>(store: &S) {
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
}

/// Converts the `keys` to bytes.
fn keys(keys: &[&str]) -> Vec<Vec<u8>> {
    keys.iter().map(|key| key.as_bytes().to_vec()).collect()
}

/// Scans every key of the `source`, in key order.
fn scan_all<S: ScanKeys>(source: &S) -> Result<Vec<Vec<u8>>, Error> {
    block_on(source.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10))
}

pub(crate) fn in_order<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(scan_all(store), Ok(keys(&["a", "b", "c"])));
}

pub(crate) fn reverse<S: Store>(store: &S) {
    set_four(store);
    let all: Result<Vec<Vec<u8>>, Error> =
        block_on(store.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert_eq!(all, Ok(keys(&["d", "c", "b", "a"])));
    let two: Result<Vec<Vec<u8>>, Error> = block_on(store.scan_keys(
        Bound::Included(b"a"),
        Bound::Excluded(b"d"),
        Direction::Reverse,
        2,
    ));
    assert_eq!(two, Ok(keys(&["c", "b"])));
}

pub(crate) fn bounds<S: Store>(store: &S) {
    set_four(store);
    let included: Result<Vec<Vec<u8>>, Error> = block_on(store.scan_keys(
        Bound::Included(b"b"),
        Bound::Included(b"c"),
        Direction::Forward,
        10,
    ));
    assert_eq!(included, Ok(keys(&["b", "c"])));
    let excluded: Result<Vec<Vec<u8>>, Error> = block_on(store.scan_keys(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"d"),
        Direction::Forward,
        10,
    ));
    assert_eq!(excluded, Ok(keys(&["b", "c"])));
}

pub(crate) fn limit<S: Store>(store: &S) {
    set_four(store);
    let two: Result<Vec<Vec<u8>>, Error> =
        block_on(store.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 2));
    assert_eq!(two, Ok(keys(&["a", "b"])));
    let zero: Result<Vec<Vec<u8>>, Error> =
        block_on(store.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 0));
    assert_eq!(zero, Ok(Vec::default()));
}

pub(crate) fn empty_range<S: Store>(store: &S) {
    set_four(store);
    let equal: Result<Vec<Vec<u8>>, Error> = block_on(store.scan_keys(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"a"),
        Direction::Forward,
        10,
    ));
    assert_eq!(equal, Ok(Vec::default()));
    let backwards: Result<Vec<Vec<u8>>, Error> = block_on(store.scan_keys(
        Bound::Included(b"b"),
        Bound::Included(b"a"),
        Direction::Forward,
        10,
    ));
    assert_eq!(backwards, Ok(Vec::default()));
}

pub(crate) fn own_writes<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"a")), Ok(()));
    assert_eq!(block_on(transaction.set(b"e", b"e")), Ok(()));
    assert_eq!(scan_all(&transaction), Ok(keys(&["b", "c", "d", "e"])));
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Included(b"c"), Bound::Included(b"d")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(scan_all(&transaction), Ok(keys(&["b", "e"])));
    assert_eq!(scan_all(store), Ok(keys(&["a", "b", "c", "d"])));
}

pub(crate) fn insert_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"a")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"c")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(scan_all(&transaction), Ok(keys(&["a", "c"])));
    assert_eq!(block_on(store.set(b"b", b"b")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn delete_conflicts<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(scan_all(&transaction), Ok(keys(&["a", "b", "c", "d"])));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn ignores_keys_outside_range<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<Vec<u8>>, Error> = block_on(transaction.scan_keys(
        Bound::Included(b"a"),
        Bound::Included(b"b"),
        Direction::Forward,
        10,
    ));
    assert_eq!(scanned, Ok(keys(&["a", "b"])));
    assert_eq!(block_on(store.delete(b"c")), Ok(()));
    assert_eq!(block_on(store.set(b"e", b"e")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn ignores_keys_past_limit<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<Vec<u8>>, Error> =
        block_on(transaction.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 2));
    assert_eq!(scanned, Ok(keys(&["a", "b"])));
    assert_eq!(block_on(store.delete(b"c")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn snapshot_keeps_keys<S: Store>(store: &S) {
    set_four(store);
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.delete(b"a")), Ok(()));
    assert_eq!(block_on(store.set(b"e", b"e")), Ok(()));
    assert_eq!(scan_all(&snapshot), Ok(keys(&["a", "b", "c", "d"])));
    let reversed: Result<Vec<Vec<u8>>, Error> =
        block_on(snapshot.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 2));
    assert_eq!(reversed, Ok(keys(&["d", "c"])));
    assert_eq!(scan_all(store), Ok(keys(&["b", "c", "d", "e"])));
}
