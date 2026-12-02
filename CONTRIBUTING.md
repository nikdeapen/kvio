# Contributing

This guide outlines how contributions should be made to the codebase.

## Commits

Each commit is one cohesive change. Its message is a tag with one sentence. Example:

```text
[cargo] Added the contributing guide.
```

There shouldn't be a description.

### Tags

The tag denotes the section of the codebase the commit is relevant to.

- `[cargo]`: the project, typically anything focused outside the `src` folder.
- `[error]`: the crate-level error type & error handling.
- `[store]`: the key-value store interface and shared utilities.
- `[store/suite]`: the store's shared test suite.
- `[store/memory]`: the in-memory key-value store.
- `[store/disk]`: the on-disk key-value store.

## Checks

Formatting, lints, and tests must pass before each commit.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
