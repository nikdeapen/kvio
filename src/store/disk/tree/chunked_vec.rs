use std::ops::{Index, IndexMut};

/// A list whose items stay where they are as it grows.
///
/// # Note
/// - Its items are in chunks of a fixed length. A new chunk starts once the last one is full.
/// - So adding an item never moves the others, and takes a short time even in a long list.
/// - Only the first chunk grows as a [Vec] does, so a short list takes little memory.
#[derive(Debug)]
pub(crate) struct ChunkedVec<T> {
    chunks: Vec<Vec<T>>,
}

impl<T> ChunkedVec<T> {
    //! Constants

    /// The number of bits of an index within its chunk.
    const CHUNK_BITS: u32 = 12;

    /// The number of items of a chunk.
    const CHUNK_LEN: usize = 1 << Self::CHUNK_BITS;
}

impl<T> Default for ChunkedVec<T> {
    fn default() -> Self {
        Self {
            chunks: Vec::default(),
        }
    }
}

impl<T> ChunkedVec<T> {
    //! Properties

    /// Gets the number of items.
    pub(crate) fn len(&self) -> usize {
        match self.chunks.last() {
            Some(last) => (self.chunks.len() - 1) * Self::CHUNK_LEN + last.len(),
            None => 0,
        }
    }

    /// Gets the items in order.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.chunks.iter().flatten()
    }
}

impl<T> ChunkedVec<T> {
    //! Change

    /// Adds the `item` after the others.
    pub(crate) fn push(&mut self, item: T) {
        match self.chunks.last_mut() {
            Some(last) if last.len() < Self::CHUNK_LEN => last.push(item),
            Some(_) => {
                let mut chunk: Vec<T> = Vec::with_capacity(Self::CHUNK_LEN);
                chunk.push(item);
                self.chunks.push(chunk);
            }
            None => self.chunks.push(vec![item]),
        }
    }
}

impl<T> Index<usize> for ChunkedVec<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        &self.chunks[index >> Self::CHUNK_BITS][index & (Self::CHUNK_LEN - 1)]
    }
}

impl<T> IndexMut<usize> for ChunkedVec<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        &mut self.chunks[index >> Self::CHUNK_BITS][index & (Self::CHUNK_LEN - 1)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_then_index() {
        let mut list: ChunkedVec<usize> = ChunkedVec::default();
        assert_eq!(list.len(), 0);
        let count: usize = 2 * ChunkedVec::<usize>::CHUNK_LEN + 3;
        for item in 0..count {
            list.push(item);
            assert_eq!(list.len(), item + 1, "item: {item}");
        }
        assert!((0..count).all(|index| list[index] == index));
        list[count - 1] = 7;
        assert_eq!(list[count - 1], 7);
        assert!(list.iter().take(count - 1).copied().eq(0..count - 1));
        assert_eq!(list.chunks.len(), 3);
    }

    #[test]
    fn items_stay_where_they_are_as_it_grows() {
        let mut list: ChunkedVec<usize> = ChunkedVec::default();
        let len: usize = ChunkedVec::<usize>::CHUNK_LEN;
        for item in 0..len {
            list.push(item);
        }
        let first: *const usize = &list[0];
        let last: *const usize = &list[len - 1];
        for item in len..4 * len {
            list.push(item);
        }
        assert!(std::ptr::eq(first, &list[0]) && std::ptr::eq(last, &list[len - 1]));
    }
}
