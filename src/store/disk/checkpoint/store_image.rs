use crate::Error;
use crate::disk::{BlockChain, BlockFile, BlockId, Encoding};
use std::collections::BTreeMap;

/// The rules for the image of a store's entries, which is stored as a [BlockChain].
///
/// # Note
/// - An image is its number of entries, then each key with its value, in key order.
pub(crate) struct StoreImage;

impl StoreImage {
    //! Read & Write

    /// Writes the image of the `values` to the blocks of the `file` from the `first` on.
    ///
    /// # Note
    /// - It gives the block after the image.
    /// - The image isn't durable until the file is synced.
    pub(crate) async fn write(
        file: &impl BlockFile,
        first: BlockId,
        values: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<BlockId, Error> {
        let bytes: Vec<u8> = Self::encode(values);
        let end: u64 = first.index() + BlockChain::blocks_for(bytes.len()) as u64;
        let blocks: Vec<BlockId> = (first.index()..end).map(BlockId::new).collect();
        BlockChain::write(file, &blocks, &bytes).await?;
        Ok(BlockId::new(end))
    }

    /// Reads the values of the image that starts at the `first` block of the `file`.
    ///
    /// # Errors
    /// - [BlockChain::CORRUPT] if the image isn't whole.
    pub(crate) async fn read(
        file: &impl BlockFile,
        first: BlockId,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
        let bytes: Vec<u8> = BlockChain::read(file, first).await?;
        Self::decode(&bytes).ok_or(BlockChain::CORRUPT)
    }
}

impl StoreImage {
    //! Encoding

    /// Encodes the image of the `values`.
    fn encode(values: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
        let mut bytes: Vec<u8> = Vec::default();
        Encoding::put_number(&mut bytes, values.len() as u64);
        for (key, value) in values {
            Encoding::put_bytes(&mut bytes, key);
            Encoding::put_bytes(&mut bytes, value);
        }
        bytes
    }

    /// Decodes the values of the image in the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes end too soon, or go on after the image.
    fn decode(mut bytes: &[u8]) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
        let len: u64 = Encoding::take_number(&mut bytes)?;
        let mut values: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::default();
        for _ in 0..len {
            let key: Vec<u8> = Encoding::take_bytes(&mut bytes)?;
            values.insert(key, Encoding::take_bytes(&mut bytes)?);
        }
        bytes.is_empty().then_some(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryFile;
    use crate::store::suite::block_on;

    /// Makes the values of the `entries`.
    fn values(entries: &[(&[u8], &[u8])]) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let entry = |(key, value): &(&[u8], &[u8])| (key.to_vec(), value.to_vec());
        entries.iter().map(entry).collect()
    }

    #[test]
    fn encode() {
        let bytes: Vec<u8> = StoreImage::encode(&values(&[(b"a", b"bc")]));
        let mut expected: Vec<u8> = Vec::default();
        for number in [1, 1] {
            expected.extend_from_slice(&u64::to_le_bytes(number));
        }
        expected.push(b'a');
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.extend_from_slice(b"bc");
        assert_eq!(bytes, expected);
    }

    #[test]
    fn decode_encoded() {
        let large: Vec<u8> = vec![7; 10_000];
        let test_cases: &[BTreeMap<Vec<u8>, Vec<u8>>] = &[
            values(&[]),
            values(&[(b"", b"")]),
            values(&[(b"a", b"1"), (b"b", &large), (&large, b"")]),
        ];
        for values in test_cases {
            let bytes: Vec<u8> = StoreImage::encode(values);
            assert_eq!(
                StoreImage::decode(&bytes).as_ref(),
                Some(values),
                "len: {}",
                bytes.len()
            );
        }
    }

    #[test]
    fn decode_invalid() {
        let bytes: Vec<u8> = StoreImage::encode(&values(&[(b"a", b"1"), (b"b", b"2")]));
        let test_cases: &[(&str, Vec<u8>)] = &[
            ("empty", Vec::default()),
            ("short", bytes[..bytes.len() - 1].to_vec()),
            ("long", [bytes.as_slice(), &[0]].concat()),
            ("huge count", u64::MAX.to_le_bytes().to_vec()),
        ];
        for (name, bytes) in test_cases {
            assert_eq!(StoreImage::decode(bytes), None, "case: {name}");
        }
    }

    #[test]
    fn write_then_read() {
        let file: MemoryFile = MemoryFile::new();
        let large: Vec<u8> = vec![7; 3 * BlockChain::PART_LEN];
        let values: BTreeMap<Vec<u8>, Vec<u8>> = values(&[(b"a", b"1"), (b"b", &large)]);
        let end: BlockId = block_on(StoreImage::write(&file, BlockId::new(5), &values)).unwrap();
        assert_eq!(end, BlockId::new(5 + 4));
        assert_eq!(block_on(file.blocks()), Ok(9));
        assert_eq!(
            block_on(StoreImage::read(&file, BlockId::new(5))),
            Ok(values)
        );
    }

    #[test]
    fn read_a_chain_that_isnt_an_image() {
        let file: MemoryFile = MemoryFile::new();
        let blocks: [BlockId; 1] = [BlockId::new(0)];
        block_on(BlockChain::write(&file, &blocks, b"not an image")).unwrap();
        let read = block_on(StoreImage::read(&file, blocks[0]));
        assert_eq!(read, Err(BlockChain::CORRUPT));
    }
}
