# Issues

## Disk Store

- Detect corrupted log segment headers and replays that stop before `header.sequence` during recovery.
- Replace O(N^2) `LogReader::discard_before` draining with cursor-based compaction and guard extreme `u64` arithmetic in `StoreHeader`, `LogRecord`, and `LogReader`.
