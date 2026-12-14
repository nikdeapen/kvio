use crate::disk::{EntryView, LeafEntry};

/// The entries of a [LeafPage](crate::disk::LeafPage) that is read and not changed, in one buffer.
///
/// # Note
/// - Each entry is its whole key, then its body. See [LeafEntry::take_parts].
/// - A slot is where the key and the body of an entry start. The next key is where its body ends.
/// - A read searches the buffer without a decode of each entry.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub(crate) struct PackedLeaf {
    bytes: Box<[u8]>,
    slots: Box<[(u32, u32)]>,
}

impl PackedLeaf {
    //! Construction

    /// Takes the `count` encoded entries of a page from the front of the `bytes`.
    ///
    /// # Note
    /// - Each key starts with the `prefix`.
    /// - It gives `None` if the bytes don't start with whole entries whose keys rise.
    pub(crate) fn decode(bytes: &mut &[u8], count: u64, prefix: &[u8]) -> Option<Self> {
        if count > (bytes.len() / LeafEntry::MIN_ENCODED_LEN) as u64 {
            return None;
        }
        let count: usize = count as usize;
        let mut packed: Vec<u8> = Vec::with_capacity(bytes.len() + count * prefix.len());
        let mut slots: Vec<(u32, u32)> = Vec::with_capacity(count);
        let mut previous: Option<&[u8]> = None;
        for _ in 0..count {
            let (suffix, body): (&[u8], &[u8]) = LeafEntry::take_parts(bytes)?;
            if previous.is_some_and(|previous| previous >= suffix) {
                return None;
            }
            previous = Some(suffix);
            let key_at: u32 = u32::try_from(packed.len()).ok()?;
            packed.extend_from_slice(prefix);
            packed.extend_from_slice(suffix);
            let body_at: u32 = u32::try_from(packed.len()).ok()?;
            packed.extend_from_slice(body);
            slots.push((key_at, body_at));
        }
        u32::try_from(packed.len()).ok()?;
        Some(Self {
            bytes: packed.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
        })
    }
}

impl PackedLeaf {
    //! Properties

    /// Gets the number of entries.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Checks whether there are no entries.
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Gets the entry at the `index`.
    ///
    /// # Panics
    /// - If there is no entry at the `index`.
    pub(crate) fn entry(&self, index: usize) -> EntryView<'_> {
        let (key_at, body_at): (u32, u32) = self.slots[index];
        let end: usize = self
            .slots
            .get(index + 1)
            .map_or(self.bytes.len(), |(next, _)| *next as usize);
        EntryView::Packed {
            key: &self.bytes[key_at as usize..body_at as usize],
            body: &self.bytes[body_at as usize..end],
        }
    }

    /// Gets the key of the entry at the `index`.
    ///
    /// # Panics
    /// - If there is no entry at the `index`.
    pub(crate) fn key(&self, index: usize) -> &[u8] {
        let (key_at, body_at): (u32, u32) = self.slots[index];
        &self.bytes[key_at as usize..body_at as usize]
    }

    /// Gets the entries in their changeable form.
    pub(crate) fn unpack(&self) -> Vec<LeafEntry> {
        (0..self.len())
            .map(|index| self.entry(index).to_entry())
            .collect()
    }
}
