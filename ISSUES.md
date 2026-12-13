# Issues

## Disk Store

- Replace O(N^2) `LogReader::discard_before` draining with cursor-based compaction and guard extreme `u64` arithmetic in `StoreHeader`, `LogRecord`, and `LogReader`.
