use crate::{Bounds, Direction, Error, KeyValue, Scan, prefix_bounds};
use std::ops::Bound;

/// Paginated async cursor over a range of entries from any [Scan] source.
///
/// # Note
/// - Reuses one internal batch buffer across pages to avoid per-item allocations.
/// - Use with a [Snapshot](crate::Snapshot) or [Transaction](crate::transact::Transaction) for a
///   point-in-time view across pages.
#[derive(Debug)]
pub struct ScanCursor<'a, S: Scan> {
    reader: &'a S,
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
    direction: Direction,
    batch_size: usize,
    batch: Vec<KeyValue>,
    index: usize,
    done: bool,
}

impl<'a, S: Scan> ScanCursor<'a, S> {
    //! Construction

    /// Creates a cursor scanning entries between `start` and `end` in `direction`.
    ///
    /// # Note
    /// - Fetches up to `batch_size` entries per underlying scan call, clamping zero to one.
    pub fn new(
        reader: &'a S,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        batch_size: usize,
    ) -> Self {
        let done: bool = Bounds::is_empty(start, end);
        Self {
            reader,
            start: start.map(<[u8]>::to_vec),
            end: end.map(<[u8]>::to_vec),
            direction,
            batch_size: batch_size.max(1),
            batch: Vec::default(),
            index: 0,
            done,
        }
    }

    /// Creates a cursor scanning all entries starting with `prefix` in `direction`.
    pub fn prefix(reader: &'a S, prefix: &[u8], direction: Direction, batch_size: usize) -> Self {
        let (start, end): (Bound<Vec<u8>>, Bound<Vec<u8>>) = prefix_bounds(prefix);
        Self {
            reader,
            start,
            end,
            direction,
            batch_size: batch_size.max(1),
            batch: Vec::default(),
            index: 0,
            done: false,
        }
    }
}

impl<S: Scan> ScanCursor<'_, S> {
    //! Iteration

    /// Returns the next `(key, value)` pair, or `None` when the range is exhausted.
    pub async fn next(&mut self) -> Result<Option<(&[u8], &[u8])>, Error> {
        if self.index >= self.batch.len() && self.fill_batch().await? == 0 {
            return Ok(None);
        }
        let (key, value): &(Vec<u8>, Vec<u8>) = &self.batch[self.index];
        self.index += 1;
        Ok(Some((key.as_slice(), value.as_slice())))
    }

    /// Returns the next page of entries, or `None` when the range is exhausted.
    pub async fn next_batch(&mut self) -> Result<Option<&[KeyValue]>, Error> {
        if self.index < self.batch.len() {
            let start: usize = self.index;
            self.index = self.batch.len();
            return Ok(Some(&self.batch[start..]));
        }
        if self.fill_batch().await? == 0 {
            return Ok(None);
        }
        self.index = self.batch.len();
        Ok(Some(&self.batch))
    }

    /// Refills the internal batch buffer from the current bounds and advances the cursor.
    async fn fill_batch(&mut self) -> Result<usize, Error> {
        self.index = 0;
        if self.done {
            self.batch.clear();
            return Ok(0);
        }
        let start: Bound<&[u8]> = self.start.as_ref().map(Vec::as_slice);
        let end: Bound<&[u8]> = self.end.as_ref().map(Vec::as_slice);
        if Bounds::is_empty(start, end) {
            self.batch.clear();
            self.done = true;
            return Ok(0);
        }
        if let Err(error) = self
            .reader
            .scan_into(start, end, self.direction, self.batch_size, &mut self.batch)
            .await
        {
            self.batch.clear();
            return Err(error);
        }
        let count: usize = self.batch.len();
        if count < self.batch_size {
            self.done = true;
        } else if let Some((last_key, _)) = self.batch.last() {
            match self.direction {
                Direction::Forward => self.start = Bound::Excluded(last_key.clone()),
                Direction::Reverse => {
                    if last_key.is_empty() {
                        self.done = true;
                    } else {
                        self.end = Bound::Excluded(last_key.clone());
                    }
                }
            }
        }
        Ok(count)
    }
}
