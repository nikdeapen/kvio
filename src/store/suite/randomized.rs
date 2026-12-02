use crate::store::suite::{Model, Random, block_on};
use crate::transact::{Savepoint, Transaction};
use crate::{Direction, Error, Read, Scan, Store, Write};
use std::ops::Bound;

/// Makes a random key. There are few keys, so the operations often meet.
///
/// # Note
/// - The keys include the empty key, and the bytes at both ends of the byte order.
fn random_key(random: &mut Random) -> Vec<u8> {
    let len: usize = random.next_below(3);
    (0..len)
        .map(|_| [0x00, b'a', 0x80, 0xFF][random.next_below(4)])
        .collect()
}

/// Makes a random value. Some values are empty.
fn random_value(random: &mut Random) -> Vec<u8> {
    match random.next_below(1000) {
        0..50 => Vec::default(),
        number => number.to_string().into_bytes(),
    }
}

/// Makes a random bound.
fn random_bound(random: &mut Random) -> Bound<Vec<u8>> {
    match random.next_below(3) {
        0 => Bound::Unbounded,
        1 => Bound::Included(random_key(random)),
        _ => Bound::Excluded(random_key(random)),
    }
}

/// Makes a random direction.
fn random_direction(random: &mut Random) -> Direction {
    match random.next_below(2) {
        0 => Direction::Forward,
        _ => Direction::Reverse,
    }
}

/// Does a random read on the `source` and checks it against the `model`.
fn read<R>(random: &mut Random, source: &R, model: &Model)
where
    R: Read,
{
    match random.next_below(6) {
        0 => {
            let key: Vec<u8> = random_key(random);
            let expected: Option<Vec<u8>> = model.get(&key);
            assert_eq!(block_on(source.get(&key)), Ok(expected), "get: {key:?}");
        }
        1 => {
            let keys: Vec<Vec<u8>> = (0..random.next_below(5))
                .map(|_| random_key(random))
                .collect();
            let keys: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
            let expected: Vec<Option<Vec<u8>>> = model.get_many(&keys);
            assert_eq!(
                block_on(source.get_many(&keys)),
                Ok(expected),
                "get_many: {keys:?}"
            );
        }
        2 => {
            let key: Vec<u8> = random_key(random);
            let expected: bool = model.exists(&key);
            assert_eq!(
                block_on(source.exists(&key)),
                Ok(expected),
                "exists: {key:?}"
            );
        }
        3 => {
            let start: Bound<Vec<u8>> = random_bound(random);
            let end: Bound<Vec<u8>> = random_bound(random);
            let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
            let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
            assert_eq!(
                block_on(source.count_range(low, high)),
                Ok(model.count_range(low, high)),
                "count_range: {start:?} {end:?}"
            );
        }
        kind => {
            let start: Bound<Vec<u8>> = random_bound(random);
            let end: Bound<Vec<u8>> = random_bound(random);
            let direction: Direction = random_direction(random);
            let limit: usize = random.next_below(12);
            let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
            let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
            if kind == 4 {
                assert_eq!(
                    block_on(source.scan(low, high, direction, limit)),
                    Ok(model.scan(low, high, direction, limit)),
                    "scan: {start:?} {end:?} {direction:?} {limit}"
                );
            } else {
                assert_eq!(
                    block_on(source.scan_keys(low, high, direction, limit)),
                    Ok(model.scan_keys(low, high, direction, limit)),
                    "scan_keys: {start:?} {end:?} {direction:?} {limit}"
                );
            }
        }
    }
}

/// Does a random write on the `target` and the `model`.
fn write<W>(random: &mut Random, target: &W, model: &mut Model)
where
    W: Write,
{
    match random.next_below(10) {
        0..6 => {
            let key: Vec<u8> = random_key(random);
            let value: Vec<u8> = random_value(random);
            assert_eq!(
                block_on(target.set(&key, &value)),
                Ok(()),
                "set: {key:?} {value:?}"
            );
            model.set(&key, &value);
        }
        6..9 => {
            let key: Vec<u8> = random_key(random);
            assert_eq!(block_on(target.delete(&key)), Ok(()), "delete: {key:?}");
            model.delete(&key);
        }
        _ => {
            let start: Bound<Vec<u8>> = random_bound(random);
            let end: Bound<Vec<u8>> = random_bound(random);
            let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
            let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
            assert_eq!(
                block_on(target.delete_range(low, high)),
                Ok(()),
                "delete_range: {start:?} {end:?}"
            );
            model.delete_range(low, high);
        }
    }
}

/// Checks every entry of the `source` against the `model`.
fn check_all<R: Scan>(source: &R, model: &Model, step: usize) {
    let all: Bound<&[u8]> = Bound::Unbounded;
    assert_eq!(
        block_on(source.scan(all, all, Direction::Forward, 1000)),
        Ok(model.scan(all, all, Direction::Forward, 1000)),
        "step: {step}"
    );
}

pub(crate) fn store_operations<S: Store>(store: &S) {
    let mut random: Random = Random::new(1);
    let mut model: Model = Model::default();
    for step in 0..2000 {
        match random.next_below(2) {
            0 => write(&mut random, store, &mut model),
            _ => read(&mut random, store, &model),
        }
        check_all(store, &model, step);
    }
}

pub(crate) fn transactions<S: Store>(store: &S) {
    let mut random: Random = Random::new(2);
    let mut model: Model = Model::default();
    for step in 0..500 {
        // The pending model holds the writes of the transaction. The model holds the commits.
        let transaction: S::Transaction<'_> = store.begin();
        let mut pending: Model = model.clone();
        let mut savepoints: Vec<(Savepoint, Model)> = Vec::default();
        for _ in 0..random.next_below(10) {
            match random.next_below(7) {
                0 | 1 => write(&mut random, &transaction, &mut pending),
                2 | 3 => read(&mut random, &transaction, &pending),
                4 => read(&mut random, store, &model),
                5 => {
                    let savepoint: Savepoint =
                        block_on(transaction.savepoint()).expect("savepoint");
                    savepoints.push((savepoint, pending.clone()));
                }
                _ if savepoints.is_empty() => read(&mut random, &transaction, &pending),
                _ => {
                    // The savepoints made after the one rolled back to are gone.
                    savepoints.truncate(1 + random.next_below(savepoints.len()));
                    let (savepoint, saved): &(Savepoint, Model) = &savepoints[savepoints.len() - 1];
                    let rolled_back: Result<(), Error> =
                        block_on(transaction.rollback_to(*savepoint));
                    assert_eq!(rolled_back, Ok(()), "step: {step}");
                    pending = saved.clone();
                }
            }
        }
        check_all(&transaction, &pending, step);
        if random.next_below(4) == 0 {
            drop(transaction);
        } else {
            assert!(block_on(transaction.commit()).is_ok(), "step: {step}");
            model = pending;
        }
        check_all(store, &model, step);
    }
}

pub(crate) fn snapshots<S: Store>(store: &S) {
    let mut random: Random = Random::new(3);
    let mut model: Model = Model::default();
    let mut snapshots: Vec<(S::Snapshot<'_>, Model)> = Vec::default();
    for _ in 0..2000 {
        match random.next_below(10) {
            0 => {
                if snapshots.len() == 4 {
                    snapshots.remove(random.next_below(4));
                }
                snapshots.push((store.snapshot(), model.clone()));
            }
            1..6 => write(&mut random, store, &mut model),
            _ if snapshots.is_empty() => read(&mut random, store, &model),
            _ => {
                let (snapshot, taken): &(S::Snapshot<'_>, Model) =
                    &snapshots[random.next_below(snapshots.len())];
                read(&mut random, snapshot, taken);
            }
        }
    }
    for (index, (snapshot, taken)) in snapshots.iter().enumerate() {
        check_all(snapshot, taken, index);
    }
    check_all(store, &model, 0);
}
