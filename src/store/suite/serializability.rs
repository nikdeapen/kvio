use crate::store::suite::{History, Model, Operation, Random, Record, block_on};
use crate::transact::Transaction;
use crate::{Direction, Error, KeyValue, Scan, Snapshot, Store};
use std::ops::Bound;
use std::thread::{self, ScopedJoinHandle};

/// The number of threads that run transactions at once.
const THREADS: usize = 4;

/// The number of transactions that each thread runs.
const TRANSACTIONS: usize = 200;

/// Makes a random key. There are few keys, so the transactions often meet.
fn random_key(random: &mut Random) -> Vec<u8> {
    vec![b"abcdef"[random.next_below(6)]]
}

/// Makes random bounds using included, excluded, and unbounded endpoints.
fn random_bounds(random: &mut Random) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let first: Vec<u8> = random_key(random);
    let second: Vec<u8> = random_key(random);
    let (low, high): (Vec<u8>, Vec<u8>) = if first <= second {
        (first, second)
    } else {
        (second, first)
    };
    let start: Bound<Vec<u8>> = match random.next_below(4) {
        0 => Bound::Unbounded,
        1 => Bound::Excluded(low),
        _ => Bound::Included(low),
    };
    let end: Bound<Vec<u8>> = match random.next_below(4) {
        0 => Bound::Unbounded,
        1 => Bound::Excluded(high),
        _ => Bound::Included(high),
    };
    (start, end)
}

/// Does random operations on the `transaction`, and adds each one to the `operations`.
///
/// # Note
/// - Each value it sets starts with the `label`, so no two sets write the same value.
/// - A transaction that writes ends with a set, so it always changes the store.
fn operate<T: Transaction>(
    transaction: &T,
    random: &mut Random,
    label: &str,
    operations: &mut Vec<Operation>,
) -> Result<(), Error> {
    let is_read_only: bool = random.next_below(4) == 0;
    let kinds: usize = if is_read_only { 6 } else { 10 };
    for index in 0..1 + random.next_below(5) {
        thread::yield_now();
        match random.next_below(kinds) {
            0 => {
                let key: Vec<u8> = random_key(random);
                let value: Option<Vec<u8>> = block_on(transaction.get(&key))?;
                operations.push(Operation::Get { key, value });
            }
            1 => {
                let count: usize = 1 + random.next_below(4);
                let keys: Vec<Vec<u8>> = (0..count).map(|_| random_key(random)).collect();
                let slices: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
                let values: Vec<Option<Vec<u8>>> = block_on(transaction.get_many(&slices))?;
                operations.push(Operation::GetMany { keys, values });
            }
            2 => {
                let key: Vec<u8> = random_key(random);
                let exists: bool = block_on(transaction.exists(&key))?;
                operations.push(Operation::Exists { key, exists });
            }
            3 => {
                let (start, end): (Bound<Vec<u8>>, Bound<Vec<u8>>) = random_bounds(random);
                let direction: Direction = match random.next_below(2) {
                    0 => Direction::Forward,
                    _ => Direction::Reverse,
                };
                let limit: usize = 1 + random.next_below(6);
                let entries: Vec<KeyValue> = block_on(transaction.scan(
                    start.as_ref().map(Vec::as_slice),
                    end.as_ref().map(Vec::as_slice),
                    direction,
                    limit,
                ))?;
                operations.push(Operation::Scan {
                    start,
                    end,
                    direction,
                    limit,
                    entries,
                });
            }
            4 => {
                let (start, end): (Bound<Vec<u8>>, Bound<Vec<u8>>) = random_bounds(random);
                let direction: Direction = match random.next_below(2) {
                    0 => Direction::Forward,
                    _ => Direction::Reverse,
                };
                let limit: usize = 1 + random.next_below(6);
                let keys: Vec<Vec<u8>> = block_on(transaction.scan_keys(
                    start.as_ref().map(Vec::as_slice),
                    end.as_ref().map(Vec::as_slice),
                    direction,
                    limit,
                ))?;
                operations.push(Operation::ScanKeys {
                    start,
                    end,
                    direction,
                    limit,
                    keys,
                });
            }
            5 => {
                let (start, end): (Bound<Vec<u8>>, Bound<Vec<u8>>) = random_bounds(random);
                let count: u64 = block_on(transaction.count_range(
                    start.as_ref().map(Vec::as_slice),
                    end.as_ref().map(Vec::as_slice),
                ))?;
                operations.push(Operation::CountRange { start, end, count });
            }
            6 | 7 => {
                let key: Vec<u8> = random_key(random);
                let value: Vec<u8> = format!("{label}-{index}").into_bytes();
                block_on(transaction.set(&key, &value))?;
                operations.push(Operation::Set { key, value });
            }
            8 => {
                let key: Vec<u8> = random_key(random);
                block_on(transaction.delete(&key))?;
                operations.push(Operation::Delete { key });
            }
            _ => {
                let (start, end): (Bound<Vec<u8>>, Bound<Vec<u8>>) = random_bounds(random);
                let deleted = transaction.delete_range(
                    start.as_ref().map(Vec::as_slice),
                    end.as_ref().map(Vec::as_slice),
                );
                block_on(deleted)?;
                operations.push(Operation::DeleteRange { start, end });
            }
        }
    }
    if !is_read_only {
        let key: Vec<u8> = random_key(random);
        let value: Vec<u8> = format!("{label}-last").into_bytes();
        block_on(transaction.set(&key, &value))?;
        operations.push(Operation::Set { key, value });
    }
    Ok(())
}

/// Runs a random transaction on the `store` and gives the record of it.
fn transact<S: Store>(store: &S, random: &mut Random, label: &str) -> Record {
    let min_sequence: u64 = store.sequence();
    let transaction: S::Transaction<'_> = store.begin();
    let mut operations: Vec<Operation> = Vec::default();
    let committed: Result<u64, Error> = match operate(&transaction, random, label, &mut operations)
    {
        Ok(()) => block_on(transaction.commit()),
        Err(error) => Err(error),
    };
    let max_sequence: u64 = store.sequence();
    match committed {
        Ok(sequence) => Record::with_bounds(operations, Some(sequence), min_sequence, max_sequence),
        Err(error) => {
            assert_eq!(error, Error::Conflict, "transaction: {label}");
            Record::with_bounds(operations, None, min_sequence, max_sequence)
        }
    }
}

pub(crate) fn random_history<S: Store>(store: &S) {
    let sequence: u64 = store.snapshot().sequence();
    let records: Vec<Record> = thread::scope(|scope| {
        let handles: Vec<ScopedJoinHandle<Vec<Record>>> = (0..THREADS)
            .map(|thread| {
                scope.spawn(move || {
                    let mut random: Random = Random::new(thread as u64);
                    (0..TRANSACTIONS)
                        .map(|index| transact(store, &mut random, &format!("{thread}-{index}")))
                        .collect()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("thread"))
            .collect()
    });
    let committed_writes: usize = records
        .iter()
        .filter(|record| record.is_write() && record.sequence().is_some())
        .count();
    let committed_reads: usize = records
        .iter()
        .filter(|record| !record.is_write() && record.sequence().is_some())
        .count();
    assert!(committed_writes > 0, "no write transactions committed");
    assert!(committed_reads > 0, "no read-only transactions committed");
    let model: Model = match History::new(sequence, records).check() {
        Ok(model) => model,
        Err(message) => panic!("{message}"),
    };
    let all: Bound<&[u8]> = Bound::Unbounded;
    assert_eq!(
        block_on(store.scan(all, all, Direction::Forward, 100)),
        Ok(model.scan(all, all, Direction::Forward, 100))
    );
}
