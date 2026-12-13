use crate::store::suite::{Model, Record};

/// What a set of transactions did on a store, to check that they were serializable.
///
/// # Note
/// - The store was empty before the transactions.
/// - Every transaction that wrote must have changed the store, so that its commit got a sequence
///   number of its own.
#[derive(Debug)]
pub(crate) struct History {
    sequence: u64,
    records: Vec<Record>,
}

impl History {
    //! Construction

    /// Creates the [History] of the `records`.
    ///
    /// # Note
    /// - The `sequence` is the sequence number of the store before the transactions.
    pub(crate) fn new(sequence: u64, records: Vec<Record>) -> Self {
        Self { sequence, records }
    }
}

impl History {
    //! Check

    /// Checks that the transactions act as if they ran one at a time, in the order of their commits.
    ///
    /// # Note
    /// - It gives the model of the store after all of them.
    ///
    /// # Errors
    /// - A message with the first transaction that the order doesn't explain.
    pub(crate) fn check(&self) -> Result<Model, String> {
        // The commits that wrote, in the order of their sequence numbers.
        let mut writers: Vec<(u64, &Record)> = self
            .records
            .iter()
            .filter(|record| record.is_write())
            .filter_map(|record| record.sequence().map(|sequence| (sequence, record)))
            .collect();
        writers.sort_by_key(|(sequence, _)| *sequence);

        // A commit that wrote read the state that the commits before it left.
        let mut states: Vec<(u64, Model)> = vec![(self.sequence, Model::default())];
        for (sequence, record) in writers {
            let (last, mut model): (u64, Model) = match states.last() {
                Some((last, model)) => (*last, model.clone()),
                None => (self.sequence, Model::default()),
            };
            if sequence <= last {
                return Err(format!(
                    "the number {sequence} isn't after {last}: {record:?}"
                ));
            }
            if sequence <= record.min_sequence() || sequence > record.max_sequence() {
                return Err(format!(
                    "the commit {sequence} fell outside ({}, {}]: {record:?}",
                    record.min_sequence(),
                    record.max_sequence()
                ));
            }
            if !record.replay(&mut model) {
                return Err(format!("a commit read another state: {record:?}"));
            }
            states.push((sequence, model));
        }

        for record in self.records.iter().filter(|record| !record.is_write()) {
            if let Some(sequence) = record.sequence() {
                if sequence < record.min_sequence() || sequence > record.max_sequence() {
                    return Err(format!(
                        "the read {sequence} fell outside [{}, {}]: {record:?}",
                        record.min_sequence(),
                        record.max_sequence()
                    ));
                }
                // A commit that wrote nothing read the state of the last commit it saw.
                let is_explained: bool = states
                    .iter()
                    .find(|(state, _)| *state == sequence)
                    .is_some_and(|(_, model)| record.replay(&mut model.clone()));
                if !is_explained {
                    return Err(format!("a commit didn't read its state: {record:?}"));
                }
            }
        }

        for record in &self.records {
            if record.sequence().is_none() {
                // A transaction that conflicted still read one state.
                let is_explained: bool = states
                    .iter()
                    .any(|(_, model)| record.replay(&mut model.clone()));
                if !is_explained {
                    return Err(format!("a conflict read more than one state: {record:?}"));
                }
            }
        }

        Ok(states.pop().map(|(_, model)| model).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::Operation;

    /// Makes a get of the `key` that gave the `value`.
    fn get(key: &str, value: Option<&str>) -> Operation {
        Operation::Get {
            key: key.as_bytes().to_vec(),
            value: value.map(|value| value.as_bytes().to_vec()),
        }
    }

    /// Makes a set of the `key` to the `value`.
    fn set(key: &str, value: &str) -> Operation {
        Operation::Set {
            key: key.as_bytes().to_vec(),
            value: value.as_bytes().to_vec(),
        }
    }

    /// The operations of a transaction, and the sequence number that its commit gave.
    type Recorded<'a> = (&'a [Operation], Option<u64>);

    #[test]
    fn check() {
        let test_cases: &[(&str, &[Recorded], bool)] = &[
            ("no transactions", &[], true),
            (
                "commits in order",
                &[
                    (&[get("a", None), set("a", "1")], Some(1)),
                    (&[get("a", Some("1")), set("a", "2")], Some(2)),
                ],
                true,
            ),
            (
                "records out of order",
                &[
                    (&[get("a", Some("1")), set("a", "2")], Some(2)),
                    (&[get("a", None), set("a", "1")], Some(1)),
                ],
                true,
            ),
            (
                "own write",
                &[(&[set("a", "1"), get("a", Some("1"))], Some(1))],
                true,
            ),
            (
                "lost update",
                &[
                    (&[get("a", None), set("a", "1")], Some(1)),
                    (&[get("a", None), set("a", "2")], Some(2)),
                ],
                false,
            ),
            (
                "write skew",
                &[
                    (&[get("a", None), get("b", None), set("a", "1")], Some(1)),
                    (&[get("a", None), get("b", None), set("b", "1")], Some(2)),
                ],
                false,
            ),
            (
                "shared number",
                &[(&[set("a", "1")], Some(1)), (&[set("b", "1")], Some(1))],
                false,
            ),
            (
                "number of the store before",
                &[(&[set("a", "1")], Some(0))],
                false,
            ),
            (
                "read-only at its state",
                &[
                    (&[set("a", "1")], Some(1)),
                    (&[set("a", "2")], Some(2)),
                    (&[get("a", None)], Some(0)),
                    (&[get("a", Some("1"))], Some(1)),
                    (&[get("a", Some("2"))], Some(2)),
                ],
                true,
            ),
            (
                "read-only at another state",
                &[
                    (&[set("a", "1")], Some(1)),
                    (&[set("a", "2")], Some(2)),
                    (&[get("a", Some("1"))], Some(2)),
                ],
                false,
            ),
            (
                "read-only at an unknown number",
                &[(&[set("a", "1")], Some(1)), (&[get("a", None)], Some(7))],
                false,
            ),
            (
                "conflict that read one state",
                &[
                    (&[set("a", "1"), set("b", "1")], Some(1)),
                    (&[set("a", "2"), set("b", "2")], Some(2)),
                    (
                        &[get("a", Some("1")), get("b", Some("1")), set("c", "1")],
                        None,
                    ),
                ],
                true,
            ),
            (
                "conflict that read two states",
                &[
                    (&[set("a", "1"), set("b", "1")], Some(1)),
                    (&[set("a", "2"), set("b", "2")], Some(2)),
                    (&[get("a", Some("1")), get("b", Some("2"))], None),
                ],
                false,
            ),
        ];

        for (name, records, expected) in test_cases {
            let records: Vec<Record> = records
                .iter()
                .map(|(operations, sequence)| Record::new(operations.to_vec(), *sequence))
                .collect();
            let history: History = History::new(0, records);
            assert_eq!(history.check().is_ok(), *expected, "name: {name}");
        }
    }

    #[test]
    fn check_gives_last_state() {
        let records: Vec<Record> = vec![
            Record::new(vec![set("a", "2"), set("b", "2")], Some(2)),
            Record::new(vec![set("a", "1"), set("c", "1")], Some(1)),
        ];
        let model: Model = History::new(0, records).check().expect("check");
        assert_eq!(model.get(b"a"), Some(b"2".to_vec()));
        assert_eq!(model.get(b"b"), Some(b"2".to_vec()));
        assert_eq!(model.get(b"c"), Some(b"1".to_vec()));
    }

    #[test]
    fn check_enforces_strict_serializability_intervals() {
        let stale_read: Vec<Record> = vec![
            Record::with_bounds(vec![set("a", "1")], Some(1), 0, 1),
            Record::with_bounds(vec![get("a", None)], Some(0), 1, 1),
        ];
        assert!(History::new(0, stale_read).check().is_err());

        let future_read: Vec<Record> = vec![
            Record::with_bounds(vec![set("a", "1")], Some(1), 0, 1),
            Record::with_bounds(vec![get("a", Some("1"))], Some(1), 0, 0),
        ];
        assert!(History::new(0, future_read).check().is_err());

        let stale_write: Vec<Record> =
            vec![Record::with_bounds(vec![set("a", "1")], Some(1), 1, 2)];
        assert!(History::new(0, stale_write).check().is_err());
    }
}
