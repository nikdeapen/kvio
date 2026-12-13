# Issues

## Error

- Add a distinct corruption error variant instead of reusing `Error::Io` with `ErrorKind::InvalidData`.

## Store

- Let gets scale with threads, since each one writes to the index's read lock, which every read shares.
- Mark `Isolation` as `#[non_exhaustive]` so new isolation levels can be added without a breaking change.
- Return the assigned sequence number from `Store::set_stamped`, or avoid discarding it on single-operation stamped writes.
- Prevent cross-store `Savepoint` ID collisions, since `Savepoint::new` is public and each store starts its savepoint IDs at zero.
- Treat `(Bound::Unbounded, Bound::Excluded(b""))` as empty in `Bounds::is_empty`, since no key is below the empty slice.
- Respect write order when `set_stamped` is followed by a single-key `set` or `delete` on the same key in the same transaction.
- Prevent torn intra-transaction views when concurrent tasks share a `Transaction` across async page loads.
- Bound `LaterWrites` memory growth under idle readers, clear `access.later` on `Error::Conflict`, and avoid attaching it when `get_many` hits only uncommitted writes.
- Pre-validate `LaterWrites` before taking the index's write lock in `try_commit`, and reduce work done under the exclusive write lock during `delete_range` and logging.
- Handle poisoned locks instead of silently continuing with `PoisonError::into_inner` after a panic during a mutation.
- Run one-shot `Store` reads without full OCC transaction tracking, so they don't pin `RecentWrites` and force concurrent commits to materialize written keys.
- Avoid three separate index write locks per missing page in `IndexStore::retry` and `HeldUses`.
- Remove the redundant `RwLock` inside `RecentWrites`, since every caller already holds the index lock in the matching mode.
- Avoid quadratic savepoint cloning in `IndexTransaction::savepoint` and `rollback_to`, and coalesce deleted ranges in `Writes`.

## Disk Store

- Encode the pages of a checkpoint without holding the tree's read lock for the whole image, since commits wait for it.
- Fix `LogReader::bytes` comparing the cumulative logical log block offset against the physical file block count, which silently drops durable WAL commits on crash recovery once recycled segments push logical blocks past the file length.
- Use `File::sync_all` on macOS in `StdFile::sync` so commits and checkpoints issue `F_FULLFSYNC` instead of `fsync`.
- Move `self.check()?` inside the `self.state()` lock in `Log::append` so deferred commits can't succeed after a fatal log failure.
- Avoid blocking async executor threads with synchronous `StdFile` syscalls and the `std::thread::yield_now` spin loop in `Log::free`.
- Document that `DiskStore` currently only builds on Unix, or add cross-platform file I/O support.
- Wake `Waiters` after dropping the `Checkpoints` and `Log` mutex guards to avoid deadlocks and lock contention.
- Add a non-touching `PageTable::peek` for `Tree::encode` so checkpoints and early writes don't stamp cold pages as most recently used and defeat cache eviction.
- Pop trailing delete tombstones in `LeafEntry::prune` and track single-version tombstones in `Tree::add_stale` so repeated deletes across pinned snapshots don't leak permanent zombie entries.
- Deduplicate or bound `Tree::stale` so read-only cache misses under a pinned snapshot don't grow it without bound.
- Validate `ValueRun::decode` against `first < StoreHeader::END` and oversized lengths so corrupt runs can't trigger OOM aborts on delete or overwrite.
- Require `self.len >= StoreHeader::END` in `FreeMap::is_whole` so a corrupt map with `len < 2` can't free superblock header blocks zero and one.
- Track visited blocks in `BlockChain::read` and `FreeMap::read_parts` so cyclic corrupt files fail immediately instead of allocating memory proportional to the file size.
- Harden on-disk decoding in `StoreHeader`, `LogSegment`, `LeafEntry`, `InnerPage`, and `BlockId` to reject header blocks, out-of-range segments, `log.sequence > sequence`, unsorted or future versions, oversized inline values, one-child inner pages, and offsets past `i64::MAX`.
- Skip rewriting a checkpoint on clean `DiskStore::open` when the log has no commits, so opening an empty store doesn't inflate the file to 1 MiB.
- Distinguish mid-log corruption from normal end-of-log during recovery, and frame flushes so block-boundary zero padding doesn't trigger spurious multi-MiB reads.
- Check `self.log.check()` before encoding a checkpoint image in `DiskStore::checkpoint` so calls on a failed store don't leak retired blocks.
- Truncate trailing free blocks in `DiskStore::close` even when `store.sequence() == latest.sequence`.
- Remove the empty file if `DiskStore::create_with` fails or is cancelled after `StdFile::create`.
- Give `DiskStore::run_checkpoints` a graceful shutdown mechanism and refresh `latest` when manual checkpoints advance it.
- Validate extreme `DiskOptions` values such as `cache_bytes == 0` and `checkpoint_log_bytes == 0`.
- Revisit the dropped-checkpoint header overwrite assumption in `StoreHeader` before backing `BlockFile` with truly asynchronous I/O.
- Leave `DiskSnapshot` output buffers unmodified if a stored large-value read fails partway through `get_many_into` or `scan_into`.
- Account for the promoted separator key in `Page::cuts_of` for `InnerPage` so oversized inner pages split properly instead of staying unsplit or over-splitting.
- Reverse `ImageSave` pages so multi-part checkpoint saves mark leaves clean before their ancestors and preserve the dirty-path invariant between parts.
- Track a stuck state for early writes so commits don't rescan all dirty pages when no page is eligible to write early.
- Try merging with the left sibling as well as the right in `Tree::merge_index` so empty leaves aren't stranded beside an oversized right sibling.
- Deduplicate `PageTable::resized`, avoid the duplicate `encoded_len` walk in `Tree::balance`, and optimize `Tree::delete_range` so it doesn't clone all keys and descend the tree once per key.

## Tests

- Improve `CrashWrite::Torn` in `MemoryFile` to tear at sector and sub-header offsets, and simulate unsynced truncates and multiple unsynced writes to the same block.
- Update `durable` before post-commit `checkpoint` and `close` calls in `crash.rs` `run_commits` so crashes during checkpoints still verify prior immediate commits survived.
- Strengthen `History::check` and `serializability.rs` to check strict serializability intervals, assert commits actually occurred, and cover more operations and bound kinds.
- Replace the busy-polling `Waker::noop()` executor in `tests/disk_store.rs` and add tests under a real multi-threaded async runtime.
- Add crash-recovery tests after WAL segment recycling so logical log offsets exceed the physical file block count.
- Add end-to-end tests for future cancellation, long-running snapshot GC reclamation across evictions, multi-block keys across checkpoints, read and `StorageFull` I/O errors, multi-process file locking, and multi-threaded crash simulations.
