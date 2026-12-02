# kvio

This library provides a single node transactional key-value store.

## Goals

- Correctness
    - Correctness always comes first.
    - Serializable transactions are the default.
    - The store's transactions should work as documented.
- Performance
    - Without compromising correctness, all effort is put into performance.
    - Although performance may be configurable we prioritize NewSQL workloads on modern hardware.
- Simplicity
    - We aim to keep the configuration surface and API surface small and manageable.
- Scope
    - We limit the scope to single node key-value storage.
    - Networking is out of scope but the building blocks for Raft on-top are a priority.
