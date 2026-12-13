# Issues

## Store

- Capture thread panicking state in `ShardedWriteGuard` so clean writes during unwind do not poison a healthy index, and report poisoned shards accurately in `Debug`.
- Stop `HeldUses::drop` from calling `Tree::trim` when `PageTable::holds` is poisoned.
- Reject empty-write commits on already-conflicted transactions and release `access.later` on first-read missing-page failures in `scan_on` and `read_many_on`.

## Disk Store

- Release `Log::reserve`'s allocator lock before dropping `ReserveGuard` and waking `Log::free` waiters.
- Harden `StdFile` by dropping `Arc<File>` before `OpGuard`, cleaning up cancelled `create_async` and skipping cancelled `open_async` or read-only jobs, catching panics in `IoPool`, deduplicating `sync_waiters`, and draining asynchronously on `close`.
- Detect corrupted log segment headers and replays that stop before `header.sequence` during recovery.
- Replace O(N^2) `LogReader::discard_before` draining with cursor-based compaction and guard extreme `u64` arithmetic in `StoreHeader`, `LogRecord`, and `LogReader`.
