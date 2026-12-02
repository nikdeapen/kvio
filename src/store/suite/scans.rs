use crate::store::suite::{block_on, key_values};
use crate::transact::Transaction;
use crate::{Delete, Direction, Error, Get, KeyValue, Scan, Set, Store};
use std::ops::Bound;

/// Sets each of the `keys` to its own name.
fn set_named<S: Store>(store: &S, keys: &[&[u8]]) {
    for key in keys {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
}

/// Makes the entries of the `keys` that are set to their own names.
fn named(keys: &[&[u8]]) -> Vec<KeyValue> {
    keys.iter()
        .map(|key| (key.to_vec(), key.to_vec()))
        .collect()
}

pub(crate) fn in_order<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(
        scanned,
        Ok(key_values(&[("a", "1"), ("b", "2"), ("c", "3")]))
    );
}

pub(crate) fn bounds<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    let included: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Included(b"b"),
        Bound::Included(b"c"),
        Direction::Forward,
        10,
    ));
    assert_eq!(included, Ok(key_values(&[("b", "2"), ("c", "3")])));
    let excluded: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"d"),
        Direction::Forward,
        10,
    ));
    assert_eq!(excluded, Ok(key_values(&[("b", "2"), ("c", "3")])));
}

pub(crate) fn limit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let two: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 2));
    assert_eq!(two, Ok(key_values(&[("a", "1"), ("b", "2")])));
    let zero: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 0));
    assert_eq!(zero, Ok(Vec::default()));
}

pub(crate) fn empty_range<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let equal: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"a"),
        Direction::Forward,
        10,
    ));
    assert_eq!(equal, Ok(Vec::default()));
    let backwards: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Included(b"b"),
        Bound::Included(b"a"),
        Direction::Forward,
        10,
    ));
    assert_eq!(backwards, Ok(Vec::default()));
}

pub(crate) fn own_writes<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"0")), Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(transaction.delete(b"c")), Ok(()));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(scanned, Ok(key_values(&[("a", "0"), ("b", "2")])));
}

pub(crate) fn own_deletes_skip_limit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"a")), Ok(()));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 2));
    assert_eq!(scanned, Ok(key_values(&[("b", "2"), ("c", "3")])));
}

pub(crate) fn insert_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(scanned, Ok(key_values(&[("a", "1")])));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn change_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(scanned, Ok(key_values(&[("a", "1")])));
    assert_eq!(block_on(store.set(b"a", b"2")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn ignores_keys_outside_range<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> = block_on(transaction.scan(
        Bound::Unbounded,
        Bound::Excluded(b"c"),
        Direction::Forward,
        10,
    ));
    assert_eq!(scanned, Ok(key_values(&[("a", "1")])));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn ignores_keys_past_limit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 2));
    assert_eq!(scanned, Ok(key_values(&[("a", "1"), ("b", "2")])));
    assert_eq!(block_on(store.delete(b"c")), Ok(()));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn insert_before_limit_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 2));
    assert_eq!(scanned, Ok(key_values(&[("a", "1"), ("b", "2")])));
    assert_eq!(block_on(store.set(b"aa", b"1")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn get_after_scan_is_consistent<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(scanned, Ok(key_values(&[("a", "1")])));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    // The read may conflict, or see the state from before the insert.
    match block_on(transaction.get(b"b")) {
        Err(error) => assert_eq!(error, Error::Conflict),
        Ok(value) => assert_eq!(value, None),
    }
}

pub(crate) fn reverse_in_order<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert_eq!(
        scanned,
        Ok(key_values(&[("c", "3"), ("b", "2"), ("a", "1")]))
    );
}

pub(crate) fn reverse_bounds<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    let included: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Included(b"b"),
        Bound::Included(b"c"),
        Direction::Reverse,
        10,
    ));
    assert_eq!(included, Ok(key_values(&[("c", "3"), ("b", "2")])));
    let excluded: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"d"),
        Direction::Reverse,
        10,
    ));
    assert_eq!(excluded, Ok(key_values(&[("c", "3"), ("b", "2")])));
}

pub(crate) fn reverse_limit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let two: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 2));
    assert_eq!(two, Ok(key_values(&[("c", "3"), ("b", "2")])));
}

pub(crate) fn reverse_own_writes<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"0")), Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(transaction.delete(b"c")), Ok(()));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert_eq!(scanned, Ok(key_values(&[("b", "2"), ("a", "0")])));
}

pub(crate) fn reverse_own_deletes_skip_limit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"c")), Ok(()));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 2));
    assert_eq!(scanned, Ok(key_values(&[("b", "2"), ("a", "1")])));
}

pub(crate) fn reverse_ignores_keys_outside_range<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> = block_on(transaction.scan(
        Bound::Unbounded,
        Bound::Excluded(b"c"),
        Direction::Reverse,
        10,
    ));
    assert_eq!(scanned, Ok(key_values(&[("b", "2"), ("a", "1")])));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn reverse_ignores_keys_past_limit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 2));
    assert_eq!(scanned, Ok(key_values(&[("d", "4"), ("c", "3")])));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn reverse_insert_before_limit_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(transaction.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 2));
    assert_eq!(scanned, Ok(key_values(&[("c", "3"), ("b", "2")])));
    assert_eq!(block_on(store.set(b"bb", b"1")), Ok(()));
    assert_eq!(block_on(transaction.set(b"x", b"x")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn byte_order<S: Store>(store: &S) {
    set_named(store, &[&[0x80], &[0x00], &[0xFF], &[0x7F]]);
    let forward: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(forward, Ok(named(&[&[0x00], &[0x7F], &[0x80], &[0xFF]])));
    let reverse: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert_eq!(reverse, Ok(named(&[&[0xFF], &[0x80], &[0x7F], &[0x00]])));
    let high: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(&[0x7F]),
        Bound::Unbounded,
        Direction::Forward,
        10,
    ));
    assert_eq!(high, Ok(named(&[&[0x80], &[0xFF]])));
}

pub(crate) fn prefix_order<S: Store>(store: &S) {
    set_named(store, &[b"b", b"aa", b"a\0", b"a", b"a\xFF"]);
    let forward: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(forward, Ok(named(&[b"a", b"a\0", b"aa", b"a\xFF", b"b"])));
    let after: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"b"),
        Direction::Forward,
        10,
    ));
    assert_eq!(after, Ok(named(&[b"a\0", b"aa", b"a\xFF"])));
}

pub(crate) fn empty_key<S: Store>(store: &S) {
    set_named(store, &[b"a", b""]);
    let all: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(all, Ok(named(&[b"", b"a"])));
    let included: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Included(b""),
        Bound::Unbounded,
        Direction::Forward,
        10,
    ));
    assert_eq!(included, Ok(named(&[b"", b"a"])));
    let excluded: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(b""),
        Bound::Unbounded,
        Direction::Forward,
        10,
    ));
    assert_eq!(excluded, Ok(named(&[b"a"])));
    let up_to: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Unbounded,
        Bound::Included(b""),
        Direction::Forward,
        10,
    ));
    assert_eq!(up_to, Ok(named(&[b""])));
    let before: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Unbounded,
        Bound::Excluded(b""),
        Direction::Forward,
        10,
    ));
    assert_eq!(before, Ok(Vec::default()));
}

pub(crate) fn large_keys<S: Store>(store: &S) {
    // The keys share all but their last byte, and the first is the start of the others.
    let prefix: Vec<u8> = (0..1 << 16)
        .map(|index: usize| (index % 251) as u8)
        .collect();
    let low: Vec<u8> = [prefix.as_slice(), &[0x00]].concat();
    let high: Vec<u8> = [prefix.as_slice(), &[0xFF]].concat();
    set_named(store, &[&high, b"a", &prefix, &low]);
    let forward: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert!(forward == Ok(named(&[&prefix, &low, &high, b"a"])));
    let reverse: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert!(reverse == Ok(named(&[b"a", &high, &low, &prefix])));
    let between: Result<Vec<KeyValue>, Error> = block_on(store.scan(
        Bound::Excluded(&prefix),
        Bound::Excluded(&high),
        Direction::Forward,
        10,
    ));
    assert!(between == Ok(named(&[&low])));
}
