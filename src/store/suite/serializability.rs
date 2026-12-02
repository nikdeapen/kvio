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

/// Makes a random range of keys, lowest first. Both keys are in the range.
fn random_range(random: &mut Random) -> (Vec<u8>, Vec<u8>) {
    let first: Vec<u8> = random_key(random);
    let second: Vec<u8> = random_key(random);
    if first <= second {
        (first, second)
    } else {
        (second, first)
    }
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
    let kinds: usize = if is_read_only { 2 } else { 6 };
    for index in 0..1 + random.next_below(5) {
        thread::yield_now();
        match random.next_below(kinds) {
            0 => {
                let key: Vec<u8> = random_key(random);
                let value: Option<Vec<u8>> = block_on(transaction.get(&key))?;
                operations.push(Operation::Get { key, value });
            }
            1 => {
                let (start, end): (Vec<u8>, Vec<u8>) = random_range(random);
                let direction: Direction = match random.next_below(2) {
                    0 => Direction::Forward,
                    _ => Direction::Reverse,
                };
                let limit: usize = 1 + random.next_below(6);
                let entries: Vec<KeyValue> = block_on(transaction.scan(
                    Bound::Included(&start),
                    Bound::Included(&end),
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
            2 | 3 => {
                let key: Vec<u8> = random_key(random);
                let value: Vec<u8> = format!("{label}-{index}").into_bytes();
                block_on(transaction.set(&key, &value))?;
                operations.push(Operation::Set { key, value });
            }
            4 => {
                let key: Vec<u8> = random_key(random);
                block_on(transaction.delete(&key))?;
                operations.push(Operation::Delete { key });
            }
            _ => {
                let (start, end): (Vec<u8>, Vec<u8>) = random_range(random);
                let deleted =
                    transaction.delete_range(Bound::Included(&start), Bound::Included(&end));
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
    let transaction: S::Transaction<'_> = store.begin();
    let mut operations: Vec<Operation> = Vec::default();
    let committed: Result<u64, Error> = match operate(&transaction, random, label, &mut operations)
    {
        Ok(()) => block_on(transaction.commit()),
        Err(error) => Err(error),
    };
    match committed {
        Ok(sequence) => Record::new(operations, Some(sequence)),
        Err(error) => {
            assert_eq!(error, Error::Conflict, "transaction: {label}");
            Record::new(operations, None)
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
