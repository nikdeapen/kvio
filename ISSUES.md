# Issues

## Disk Store

- Encode the pages of a checkpoint without holding the tree's read lock for the whole image, since commits wait for it.
- Avoid blocking async executor threads with synchronous `StdFile` syscalls and the `std::thread::yield_now` spin loop in `Log::free`.
- Revisit the dropped-checkpoint header overwrite assumption in `StoreHeader` before backing `BlockFile` with truly asynchronous I/O.
