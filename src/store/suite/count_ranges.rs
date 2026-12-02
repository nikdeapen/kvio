use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{CountRange, Delete, DeleteRange, Error, Set, Store};
use std::ops::Bound;

/// Sets the keys `a`, `b`, `c` and `d` to their own names.
fn set_four<S: Store>(store: &S) {
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
}

/// Counts every key of the `source`.
fn count_all<S: CountRange>(source: &S) -> Result<u64, Error> {
    block_on(source.count_range(Bound::Unbounded, Bound::Unbounded))
}

pub(crate) fn in_range<S: Store>(store: &S) {
    set_four(store);
    assert_eq!(count_all(store), Ok(4));
    let counted: Result<u64, Error> =
        block_on(store.count_range(Bound::Included(b"b"), Bound::Included(b"c")));
    assert_eq!(counted, Ok(2));
}

pub(crate) fn bounds<S: Store>(store: &S) {
    set_four(store);
    let excluded: Result<u64, Error> =
        block_on(store.count_range(Bound::Excluded(b"a"), Bound::Excluded(b"d")));
    assert_eq!(excluded, Ok(2));
    let below: Result<u64, Error> =
        block_on(store.count_range(Bound::Unbounded, Bound::Included(b"c")));
    assert_eq!(below, Ok(3));
    let above: Result<u64, Error> =
        block_on(store.count_range(Bound::Excluded(b"c"), Bound::Unbounded));
    assert_eq!(above, Ok(1));
}

pub(crate) fn empty_range<S: Store>(store: &S) {
    set_four(store);
    let equal: Result<u64, Error> =
        block_on(store.count_range(Bound::Excluded(b"b"), Bound::Excluded(b"b")));
    assert_eq!(equal, Ok(0));
    let backwards: Result<u64, Error> =
        block_on(store.count_range(Bound::Included(b"c"), Bound::Included(b"b")));
    assert_eq!(backwards, Ok(0));
}

pub(crate) fn without_keys<S: Store>(store: &S) {
    assert_eq!(count_all(store), Ok(0));
    assert_eq!(block_on(store.set(b"a", b"a")), Ok(()));
    let counted: Result<u64, Error> =
        block_on(store.count_range(Bound::Included(b"b"), Bound::Unbounded));
    assert_eq!(counted, Ok(0));
}

pub(crate) fn own_writes<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"a")), Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"new")), Ok(()));
    assert_eq!(block_on(transaction.set(b"e", b"e")), Ok(()));
    assert_eq!(count_all(&transaction), Ok(4));
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Included(b"c"), Bound::Included(b"d")));
    assert_eq!(deleted, Ok(()));
    assert_eq!(count_all(&transaction), Ok(2));
    assert_eq!(count_all(store), Ok(4));
}

pub(crate) fn insert_conflicts<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(count_all(&transaction), Ok(4));
    assert_eq!(block_on(store.set(b"e", b"e")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn delete_conflicts<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(count_all(&transaction), Ok(4));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn ignores_keys_outside_range<S: Store>(store: &S) {
    set_four(store);
    let transaction: S::Transaction<'_> = store.begin();
    let counted: Result<u64, Error> =
        block_on(transaction.count_range(Bound::Included(b"a"), Bound::Included(b"b")));
    assert_eq!(counted, Ok(2));
    assert_eq!(block_on(store.delete(b"c")), Ok(()));
    assert_eq!(block_on(store.set(b"e", b"e")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn snapshot_keeps_count<S: Store>(store: &S) {
    set_four(store);
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.delete(b"a")), Ok(()));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(store.set(b"e", b"e")), Ok(()));
    assert_eq!(count_all(&snapshot), Ok(4));
    assert_eq!(count_all(store), Ok(3));
}
