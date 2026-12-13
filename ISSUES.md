# Issues

## Disk Store

- Avoid blocking async executor threads with synchronous `StdFile` syscalls and the `std::thread::yield_now` spin loop in `Log::free`.
