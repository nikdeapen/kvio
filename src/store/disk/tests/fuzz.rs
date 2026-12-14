use crate::disk::{
    BlockBuf, BlockChain, BlockChange, BlockFile, BlockId, DiskOptions, DiskStore, Encoding,
    FaultFile, FreeMap, InnerPage, LeafEntry, LeafPage, LogRecord, LogSegment, MemoryFile, Page,
    PageId, StoreFile, StoreHeader, TempPath, ValueRun,
};
use crate::store::suite::{Random, block_on};
use crate::{Delete, DeleteRange, Direction, Get, KeyRange, KeyWrites, Scan, Set, Store};
use std::ops::Bound;

const BLOCK: usize = BlockBuf::BLOCK_SIZE;

/// Interesting 64-bit boundary values injected during fuzzing.
const BOUNDARIES: [u64; 14] = [
    0,
    1,
    2,
    3,
    4,
    255,
    256,
    4096,
    1 << 40,
    u64::MAX / 2,
    u64::MAX / 2 + 1,
    BlockId::MAX_INDEX,
    BlockId::MAX_INDEX + 1,
    u64::MAX,
];

/// Picks a random byte from `random`.
fn rand_byte(random: &mut Random) -> u8 {
    random.next_below(256) as u8
}

/// Picks a random boundary or arbitrary 64-bit number.
fn rand_u64(random: &mut Random) -> u64 {
    match random.next_below(3) {
        0 => BOUNDARIES[random.next_below(BOUNDARIES.len())],
        1 => random.next_below(512) as u64,
        _ => {
            let mut bytes: [u8; 8] = [0; 8];
            for byte in &mut bytes {
                *byte = rand_byte(random);
            }
            u64::from_le_bytes(bytes)
        }
    }
}

/// Fills a random buffer, sometimes splicing in boundary 64-bit values.
fn rand_bytes(random: &mut Random, max_len: usize) -> Vec<u8> {
    let len: usize = random.next_below(max_len + 1);
    let mut bytes: Vec<u8> = (0..len).map(|_| rand_byte(random)).collect();
    if bytes.len() >= 8 && random.next_below(2) == 0 {
        let count: usize = 1 + random.next_below(4);
        for _ in 0..count {
            let at: usize = random.next_below(bytes.len() - 7);
            let value: u64 = rand_u64(random);
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
    }
    bytes
}

/// Mutates `bytes` in place with bit flips, overwrites, boundary values, or length changes.
fn mutate_bytes(random: &mut Random, bytes: &mut Vec<u8>) {
    let edits: usize = 1 + random.next_below(4);
    for _ in 0..edits {
        match random.next_below(5) {
            0 if !bytes.is_empty() => {
                let at: usize = random.next_below(bytes.len());
                bytes[at] ^= 1u8 << random.next_below(8);
            }
            1 if !bytes.is_empty() => {
                let at: usize = random.next_below(bytes.len());
                bytes[at] = rand_byte(random);
            }
            2 if bytes.len() >= 8 => {
                let at: usize = random.next_below(bytes.len() - 7);
                let value: u64 = rand_u64(random);
                bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            3 if !bytes.is_empty() => {
                let new_len: usize = random.next_below(bytes.len());
                bytes.truncate(new_len);
            }
            _ => {
                let extra: usize = 1 + random.next_below(16);
                for _ in 0..extra {
                    bytes.push(rand_byte(random));
                }
            }
        }
    }
}

/// Wraps `body` in a checksum-valid log record frame for `salt`.
fn wrap_log_record(salt: u64, body: &[u8]) -> Vec<u8> {
    let len: u64 = body.len() as u64;
    let checksum: u32 = crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), body);
    let mut out: Vec<u8> = Vec::with_capacity(LogRecord::HEADER_LEN + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Recomputes the checksum of a `StoreHeader` block in place.
fn fix_store_header_crc(block: &mut [u8]) {
    let checksum: u32 = crc32c::crc32c(&block[..72]);
    block[72..76].copy_from_slice(&checksum.to_le_bytes());
}

/// Recomputes the checksum of a `BlockChain` block in place.
fn fix_chain_crc(block: &mut [u8]) {
    let checksum: u32 = crc32c::crc32c(&block[4..]);
    block[..4].copy_from_slice(&checksum.to_le_bytes());
}

/// Recomputes the checksum of a `LogSegment` header block in place.
fn fix_segment_crc(block: &mut [u8]) {
    let checksum: u32 = crc32c::crc32c(&block[..28]);
    block[28..32].copy_from_slice(&checksum.to_le_bytes());
}

/// Recomputes the checksums of a flush frame header and payload for `salt`.
fn fix_flush_crc(block: &mut [u8], salt: u64, payload_len: usize) {
    let payload: &[u8] =
        &block[LogRecord::FLUSH_HEADER_LEN..LogRecord::FLUSH_HEADER_LEN + payload_len];
    let payload_checksum: u32 = crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), payload);
    let mut data: [u8; 20] = [0; 20];
    data[..8].copy_from_slice(&salt.to_le_bytes());
    data[8..16].copy_from_slice(&(payload_len as u64).to_le_bytes());
    data[16..20].copy_from_slice(&payload_checksum.to_le_bytes());
    let header_checksum: u32 = crc32c::crc32c(&data);
    block[..4].copy_from_slice(&header_checksum.to_le_bytes());
    block[4..12].copy_from_slice(&(payload_len as u64).to_le_bytes());
    block[12..16].copy_from_slice(&payload_checksum.to_le_bytes());
}

/// Builds a rich valid store image with multi-level pages, large values, and WAL records.
fn build_rich_image() -> Vec<u8> {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();

    // Populate enough entries for a multi-level tree with inline and large values.
    for i in 0u32..240 {
        let key: String = format!("k{i:04}");
        let value: Vec<u8> = if i % 40 == 0 {
            vec![(i % 251) as u8; 5000]
        } else {
            vec![(i % 251) as u8; 72]
        };
        block_on(store.set(key.as_bytes(), &value)).unwrap();
    }
    block_on(store.checkpoint()).unwrap();

    // Create free holes and a second free map part via deletes, updates, and another checkpoint.
    block_on(store.delete_range(Bound::Included(b"k0050"), Bound::Excluded(b"k0090"))).unwrap();
    for i in (0u32..40).step_by(4) {
        let key: String = format!("k{i:04}");
        block_on(store.set(key.as_bytes(), b"updated")).unwrap();
    }
    block_on(store.checkpoint()).unwrap();

    // Leave uncheckpointed WAL commits covering set, delete, large value, and delete_range.
    block_on(store.set(b"k0001", b"wal_val")).unwrap();
    block_on(store.delete(b"k0002")).unwrap();
    block_on(store.set(b"k0003", &[0x55; 2000])).unwrap();
    block_on(store.delete_range(Bound::Included(b"k0120"), Bound::Excluded(b"k0130"))).unwrap();
    block_on(store.sync()).unwrap();
    drop(store);

    let blocks: u64 = block_on(file.blocks()).unwrap();
    let buffer: BlockBuf =
        block_on(file.read(BlockId::new(0), BlockBuf::new(blocks as usize))).unwrap();
    buffer.as_bytes().to_vec()
}

/// Loads whole-block `bytes` into a fresh synced `FaultFile`.
fn fault_file_from_bytes(bytes: &[u8]) -> FaultFile {
    let file: FaultFile = FaultFile::new();
    let count: usize = bytes.len() / BLOCK;
    if count > 0 {
        let mut buffer: BlockBuf = BlockBuf::new(count);
        buffer
            .as_bytes_mut()
            .copy_from_slice(&bytes[..count * BLOCK]);
        block_on(file.write(BlockId::new(0), buffer)).unwrap();
        block_on(file.sync()).unwrap();
    }
    file
}

/// Exercises public read and write paths on an opened store without panicking.
fn exercise_store(store: DiskStore) {
    let _ = block_on(store.scan(
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
        usize::MAX,
    ));
    let _ = block_on(store.scan(
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Reverse,
        usize::MAX,
    ));
    let _ = block_on(store.get(b"k0000"));
    let _ = block_on(store.get(b"k0001"));
    let _ = block_on(store.get(b"k0200"));
    let _ = block_on(store.set(b"fuzz_small", b"value"));
    let _ = block_on(store.set(b"fuzz_large", &[0xAB; 5000]));
    let _ = block_on(store.delete_range(Bound::Included(b"k0010"), Bound::Excluded(b"k0025")));
    let _ = store.stats();
    let _ = block_on(store.checkpoint());
    let _ = block_on(store.close());
}

#[test]
fn fuzz_decoders_on_random_and_boundary_bytes() {
    let mut random: Random = Random::new(0xF022_0001);
    let salt: u64 = 0x5A17_1234;
    for _ in 0..1500 {
        let raw: Vec<u8> = rand_bytes(&mut random, 256);
        let _ = Page::decode(&raw);
        let _ = LeafEntry::decode(&mut raw.as_slice(), &[]);
        let _ = LeafPage::decode(&mut raw.as_slice(), rand_u64(&mut random), &[]);
        let _ = InnerPage::decode(
            &mut raw.as_slice(),
            rand_byte(&mut random),
            rand_u64(&mut random),
            &[],
        );
        let _ = ValueRun::decode(&mut raw.as_slice());
        let _ = BlockChange::decode(&mut raw.as_slice());
        let _ = LogSegment::decode(&raw, salt, rand_u64(&mut random));
        let _ = LogRecord::decode(&raw, salt);
        let _ = LogRecord::decode_flush_header(&raw, salt);

        // Also test CRC-valid log records and flush frames so body parsers see arbitrary bytes.
        let wrapped: Vec<u8> = wrap_log_record(salt, &raw);
        let _ = LogRecord::decode(&wrapped, salt);
        let payload_crc: u32 = crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), &raw);
        let _ = LogRecord::decode_flush_payload(&raw, salt, payload_crc);
        if !raw.is_empty() {
            let mut frame: Vec<u8> =
                vec![0; (LogRecord::FLUSH_HEADER_LEN + raw.len()).next_multiple_of(BLOCK)];
            frame[LogRecord::FLUSH_HEADER_LEN..LogRecord::FLUSH_HEADER_LEN + raw.len()]
                .copy_from_slice(&raw);
            fix_flush_crc(&mut frame, salt, raw.len());
            let _ = LogRecord::decode_flush_header(&frame, salt);
        }
        if raw.len() >= 32 {
            let mut seg: Vec<u8> = raw[..32].to_vec();
            seg[..4].copy_from_slice(b"kvlg");
            fix_segment_crc(&mut seg);
            let _ = LogSegment::decode(&seg, salt, 0);
        }
    }
}

#[test]
fn fuzz_mutated_valid_pages_records_and_maps() {
    let mut random: Random = Random::new(0xF022_0002);
    let salt: u64 = 0x5A17_5678;

    // Seed valid leaf, inner, log record, and free map payloads.
    let mut leaf: LeafPage = LeafPage::default();
    assert!(leaf.write(b"a", 1, Some(b"inline".to_vec()), 0, &mut Vec::default()));
    assert!(leaf.write(b"a", 2, None, 0, &mut Vec::default()));
    let large: Vec<u8> = vec![9; LeafEntry::MAX_INLINE + 17];
    assert!(leaf.write(b"b", 3, Some(large.clone()), 0, &mut Vec::default()));
    let leaf_bytes: Vec<u8> = Page::Leaf(leaf).encode(&[], &mut |_, _, value| {
        ValueRun::new(BlockId::new(10), value)
    });

    let mut inner: InnerPage = InnerPage::new(PageId::new(0), 2);
    inner.insert(
        0,
        vec![
            (b"d".to_vec(), PageId::new(1)),
            (b"m".to_vec(), PageId::new(2)),
        ],
    );
    let inner_bytes: Vec<u8> = Page::Inner(inner).encode(
        &[BlockId::new(3), BlockId::new(4), BlockId::new(5)],
        &mut |_, _, _| panic!("no large values"),
    );

    let ranges: Vec<KeyRange> = vec![(
        Bound::Included(b"a".to_vec()),
        Bound::Excluded(b"m".to_vec()),
    )];
    let mut keys: KeyWrites = KeyWrites::default();
    keys.insert(b"x".to_vec(), Some(b"val".to_vec()));
    keys.insert(b"y".to_vec(), None);
    let mut rec_bytes: Vec<u8> = Vec::default();
    LogRecord::encode(&mut rec_bytes, salt, 5, &ranges, &keys);
    let rec_body: Vec<u8> = rec_bytes[LogRecord::HEADER_LEN..].to_vec();

    let map_bytes: Vec<u8> = FreeMap::encode(
        None,
        50,
        [BlockChange::Freed(10..15), BlockChange::Taken(11..12)].into_iter(),
        &crate::disk::BlockRuns::default(),
    );

    for _ in 0..400 {
        let mut mutated_leaf: Vec<u8> = leaf_bytes.clone();
        mutate_bytes(&mut random, &mut mutated_leaf);
        let _ = Page::decode(&mutated_leaf);

        let mut mutated_inner: Vec<u8> = inner_bytes.clone();
        mutate_bytes(&mut random, &mut mutated_inner);
        let _ = Page::decode(&mutated_inner);

        let mut mutated_body: Vec<u8> = rec_body.clone();
        mutate_bytes(&mut random, &mut mutated_body);
        let wrapped: Vec<u8> = wrap_log_record(salt, &mutated_body);
        let _ = LogRecord::decode(&wrapped, salt);
        let payload_crc: u32 = crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), &wrapped);
        let _ = LogRecord::decode_flush_payload(&wrapped, salt, payload_crc);

        let mut mutated_map: Vec<u8> = map_bytes.clone();
        mutate_bytes(&mut random, &mut mutated_map);
        let file: MemoryFile = MemoryFile::new();
        let count: u64 = BlockChain::blocks_for(mutated_map.len()) as u64;
        let blocks: Vec<BlockId> = BlockId::new(2).run(count);
        block_on(BlockChain::write(&file, &blocks, &mutated_map)).unwrap();
        let _ = block_on(FreeMap::read(&file, BlockId::new(2)));
    }
}

#[test]
fn fuzz_disk_store_random_and_truncated_files() {
    let mut random: Random = Random::new(0xF022_0003);
    let image: Vec<u8> = build_rich_image();
    let path: TempPath = TempPath::new("fuzz_truncated");

    // Check boundary sizes with zeros, 0xff, and random bytes.
    for size in [0usize, 1, 75, 76, 4095, 4096, 4097, 8191, 8192, 12288] {
        for pattern in 0..3 {
            let bytes: Vec<u8> = match pattern {
                0 => vec![0u8; size],
                1 => vec![0xffu8; size],
                _ => (0..size).map(|_| rand_byte(&mut random)).collect(),
            };
            std::fs::write(path.path(), &bytes).unwrap();
            if let Ok(store) = block_on(DiskStore::open(path.path())) {
                exercise_store(store);
            }
        }
    }

    // Check truncated prefixes of a valid store image, including non-block-aligned cuts.
    let cuts: [usize; 12] = [
        0,
        1,
        75,
        4095,
        4096,
        8191,
        8192,
        8193,
        12287,
        image.len() / 2,
        image.len() - BLOCK - 1,
        image.len() - 1,
    ];
    for cut in cuts {
        let len: usize = cut.min(image.len());
        std::fs::write(path.path(), &image[..len]).unwrap();
        if let Ok(store) = block_on(DiskStore::open(path.path())) {
            exercise_store(store);
        }
    }
}

#[test]
fn fuzz_disk_store_block_and_byte_mutations() {
    let mut random: Random = Random::new(0xF022_0004);
    let image: Vec<u8> = build_rich_image();
    let total_blocks: usize = image.len() / BLOCK;
    assert!(total_blocks >= 8);

    for round in 0..200 {
        let mut bytes: Vec<u8> = image.clone();
        match round % 5 {
            0 => {
                // Single or multi-byte random bit flips.
                let flips: usize = 1 + random.next_below(6);
                for _ in 0..flips {
                    let at: usize = random.next_below(bytes.len());
                    bytes[at] ^= 1u8 << random.next_below(8);
                }
            }
            1 => {
                // Overwrite a random byte run with zeros or 0xff.
                let start: usize = random.next_below(bytes.len());
                let len: usize = (1 + random.next_below(256)).min(bytes.len() - start);
                let fill: u8 = if random.next_below(2) == 0 { 0 } else { 0xff };
                bytes[start..start + len].fill(fill);
            }
            2 => {
                // Zero out one or two random blocks.
                for _ in 0..1 + random.next_below(2) {
                    let block: usize = random.next_below(total_blocks);
                    bytes[block * BLOCK..(block + 1) * BLOCK].fill(0);
                }
            }
            3 => {
                // Swap or duplicate two random blocks.
                let a: usize = random.next_below(total_blocks);
                let b: usize = random.next_below(total_blocks);
                if a != b {
                    let copy_a: Vec<u8> = bytes[a * BLOCK..(a + 1) * BLOCK].to_vec();
                    let copy_b: Vec<u8> = bytes[b * BLOCK..(b + 1) * BLOCK].to_vec();
                    bytes[b * BLOCK..(b + 1) * BLOCK].copy_from_slice(&copy_a);
                    if random.next_below(2) == 0 {
                        bytes[a * BLOCK..(a + 1) * BLOCK].copy_from_slice(&copy_b);
                    }
                }
            }
            _ => {
                // Truncate to a random number of whole blocks.
                let keep: usize = random.next_below(total_blocks);
                bytes.truncate(keep * BLOCK);
            }
        }
        let file: FaultFile = fault_file_from_bytes(&bytes);
        let options: DiskOptions = if round % 2 == 0 {
            DiskOptions {
                cache_bytes: 16 * 1024,
                ..DiskOptions::default()
            }
        } else {
            DiskOptions::default()
        };
        if let Ok(store) = block_on(DiskStore::open_in_with(StoreFile::Fault(file), options)) {
            exercise_store(store);
        }
    }
}

#[test]
fn fuzz_disk_store_crc_forged_mutations() {
    let mut random: Random = Random::new(0xF022_0005);
    let image: Vec<u8> = build_rich_image();
    let total_blocks: usize = image.len() / BLOCK;

    let base_file: FaultFile = fault_file_from_bytes(&image);
    let header: StoreHeader = block_on(StoreHeader::read(&base_file)).unwrap();
    let mut chain_blocks: Vec<usize> = Vec::default();
    let mut segment_blocks: Vec<usize> = Vec::default();
    for b in 2..total_blocks {
        let block: &[u8] = &image[b * BLOCK..(b + 1) * BLOCK];
        if &block[4..8] == b"kvch" {
            chain_blocks.push(b);
        }
        if &block[..4] == b"kvlg" {
            segment_blocks.push(b);
        }
    }
    assert!(!chain_blocks.is_empty());
    assert!(!segment_blocks.is_empty());

    for round in 0..260 {
        let mut bytes: Vec<u8> = image.clone();
        match round % 5 {
            0 => {
                // Forge one of the two StoreHeader blocks with mutated 64-bit fields.
                let slot: usize = random.next_below(2);
                let block: &mut [u8] = &mut bytes[slot * BLOCK..(slot + 1) * BLOCK];
                if &block[..4] == b"kvio" {
                    let field: usize = random.next_below(8);
                    let at: usize = 8 + field * 8;
                    let value: u64 = if field == 0 {
                        // Keep slot parity matching so StoreHeader::decode can accept it.
                        (rand_u64(&mut random) & !1) | (slot as u64)
                    } else if random.next_below(2) == 0 {
                        random.next_below(total_blocks + 4) as u64
                    } else {
                        rand_u64(&mut random)
                    };
                    block[at..at + 8].copy_from_slice(&value.to_le_bytes());
                    fix_store_header_crc(block);
                }
            }
            1 => {
                // Forge a BlockChain block's payload bytes and recompute its CRC32C.
                let b: usize = chain_blocks[random.next_below(chain_blocks.len())];
                let block: &mut [u8] = &mut bytes[b * BLOCK..(b + 1) * BLOCK];
                let part_len: usize =
                    u32::from_le_bytes(block[16..20].try_into().unwrap()) as usize;
                let part_end: usize = (20 + part_len).min(BLOCK);
                if part_end > 20 {
                    let edits: usize = 1 + random.next_below(3);
                    for _ in 0..edits {
                        if random.next_below(3) == 0 && part_end >= 28 {
                            let at: usize = 20 + random.next_below(part_end - 27);
                            let value: u64 = rand_u64(&mut random);
                            block[at..at + 8].copy_from_slice(&value.to_le_bytes());
                        } else {
                            let at: usize = 20 + random.next_below(part_end - 20);
                            block[at] ^= 1u8 << random.next_below(8);
                        }
                    }
                    fix_chain_crc(block);
                }
            }
            2 => {
                // Forge a BlockChain block's next pointer or part length and recompute its CRC32C.
                let b: usize = chain_blocks[random.next_below(chain_blocks.len())];
                let block: &mut [u8] = &mut bytes[b * BLOCK..(b + 1) * BLOCK];
                if random.next_below(2) == 0 {
                    let next: u64 = if random.next_below(2) == 0 {
                        random.next_below(total_blocks + 4) as u64
                    } else {
                        rand_u64(&mut random)
                    };
                    block[8..16].copy_from_slice(&next.to_le_bytes());
                } else {
                    let len: u32 = rand_u64(&mut random) as u32;
                    block[16..20].copy_from_slice(&len.to_le_bytes());
                }
                fix_chain_crc(block);
            }
            3 => {
                // Forge a LogSegment header's next block or number and recompute its CRC32C.
                let b: usize = segment_blocks[random.next_below(segment_blocks.len())];
                let block: &mut [u8] = &mut bytes[b * BLOCK..(b + 1) * BLOCK];
                let field: usize = if random.next_below(3) == 0 { 12 } else { 20 };
                let value: u64 = if random.next_below(2) == 0 {
                    random.next_below(total_blocks + 4) as u64
                } else {
                    rand_u64(&mut random)
                };
                block[field..field + 8].copy_from_slice(&value.to_le_bytes());
                fix_segment_crc(block);
            }
            _ => {
                // Forge a WAL flush frame containing a mutated record body with valid checksums.
                let seg: usize = header.log.segment.index() as usize;
                let target: usize = seg + 1 + random.next_below(4);
                if target < total_blocks {
                    let block: &mut [u8] = &mut bytes[target * BLOCK..(target + 1) * BLOCK];
                    let mut body: Vec<u8> = Vec::default();
                    let seq: u64 = match random.next_below(3) {
                        0 => header.sequence.saturating_add(1),
                        1 => header.sequence,
                        _ => rand_u64(&mut random),
                    };
                    Encoding::put_number(&mut body, seq);
                    body.extend_from_slice(&rand_bytes(&mut random, 64));
                    let record: Vec<u8> = wrap_log_record(header.salt, &body);
                    let len: usize = record.len().min(BLOCK - LogRecord::FLUSH_HEADER_LEN);
                    block.fill(0);
                    block[LogRecord::FLUSH_HEADER_LEN..LogRecord::FLUSH_HEADER_LEN + len]
                        .copy_from_slice(&record[..len]);
                    fix_flush_crc(block, header.salt, len);
                }
            }
        }
        let file: FaultFile = fault_file_from_bytes(&bytes);
        let options: DiskOptions = if round % 3 == 0 {
            DiskOptions {
                cache_bytes: 16 * 1024,
                ..DiskOptions::default()
            }
        } else {
            DiskOptions::default()
        };
        if let Ok(store) = block_on(DiskStore::open_in_with(StoreFile::Fault(file), options)) {
            exercise_store(store);
        }
    }
}

#[test]
fn hostile_semantic_tree_corruptions_return_corrupt() {
    // Build a two-level closed store so root is an inner page with multiple leaf children.
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    for i in 0u32..240 {
        let key: String = format!("k{i:04}");
        block_on(store.set(key.as_bytes(), &[3; 80])).unwrap();
    }
    block_on(store.close()).unwrap();
    let blocks: u64 = block_on(file.blocks()).unwrap();
    let image: Vec<u8> = block_on(file.read(BlockId::new(0), BlockBuf::new(blocks as usize)))
        .unwrap()
        .as_bytes()
        .to_vec();
    let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
    let (root_bytes, _): (Vec<u8>, Vec<BlockId>) =
        block_on(BlockChain::read(&file, header.root)).unwrap();
    let (Page::Inner(root_inner), children): (Page, Vec<BlockId>) =
        Page::decode(&root_bytes).unwrap()
    else {
        panic!("expected inner root page");
    };
    assert!(children.len() >= 3);

    // Swapping two leaf blocks must be rejected by key-bound checks during scan.
    {
        let mut bytes: Vec<u8> = image.clone();
        let a: usize = children[0].index() as usize;
        let b: usize = children[1].index() as usize;
        let copy_a: Vec<u8> = bytes[a * BLOCK..(a + 1) * BLOCK].to_vec();
        let copy_b: Vec<u8> = bytes[b * BLOCK..(b + 1) * BLOCK].to_vec();
        bytes[a * BLOCK..(a + 1) * BLOCK].copy_from_slice(&copy_b);
        bytes[b * BLOCK..(b + 1) * BLOCK].copy_from_slice(&copy_a);
        let swapped: FaultFile = fault_file_from_bytes(&bytes);
        let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(swapped))).unwrap();
        let scanned = block_on(store.scan(
            Bound::Unbounded,
            Bound::Unbounded,
            Direction::Forward,
            usize::MAX,
        ));
        assert_eq!(scanned, Err(crate::Error::Corrupt));
    }

    // Shifting a root separator key with valid checksum must reject the displaced child leaf.
    {
        assert!(root_inner.keys().len() >= 2);
        let mut shifted_inner: InnerPage = InnerPage::new(PageId::new(0), root_inner.level());
        let mut pairs: Vec<(Vec<u8>, PageId)> = Vec::default();
        for (i, key) in root_inner.keys().iter().enumerate() {
            let mut key: Vec<u8> = key.clone();
            if i == 0 {
                key.push(0xff);
            }
            pairs.push((key, PageId::new(i + 1)));
        }
        shifted_inner.insert(0, pairs);
        let encoded: Vec<u8> = Page::Inner(shifted_inner).encode(&children, &mut |_, _, _| {
            panic!("inner page has no large values")
        });
        assert_eq!(BlockChain::blocks_for(encoded.len()), 1);
        let mutated_file: FaultFile = fault_file_from_bytes(&image);
        block_on(BlockChain::write(&mutated_file, &[header.root], &encoded)).unwrap();
        block_on(mutated_file.sync()).unwrap();
        let store: DiskStore =
            block_on(DiskStore::open_in(StoreFile::Fault(mutated_file))).unwrap();
        let scanned = block_on(store.scan(
            Bound::Unbounded,
            Bound::Unbounded,
            Direction::Forward,
            usize::MAX,
        ));
        assert_eq!(scanned, Err(crate::Error::Corrupt));
    }

    // Linking a root BlockChain into header block 0 with valid CRC must be rejected at open.
    {
        let mut bytes: Vec<u8> = image.clone();
        let r: usize = header.root.index() as usize;
        let block: &mut [u8] = &mut bytes[r * BLOCK..(r + 1) * BLOCK];
        block[8..16].copy_from_slice(&0u64.to_le_bytes());
        fix_chain_crc(block);
        let bad: FaultFile = fault_file_from_bytes(&bytes);
        assert_eq!(
            block_on(DiskStore::open_in(StoreFile::Fault(bad))).unwrap_err(),
            crate::Error::Corrupt
        );
    }
}
