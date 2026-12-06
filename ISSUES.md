# Issues

## Tests

- Keep a wake that arrives while a thread waits for a lock in the `block_on` of the tests, since a wait for a `RwLock` takes the unpark on macOS and the task is not polled again.
