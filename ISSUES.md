# Issues

## Store

- Let gets scale with threads, since each one writes to the index's read lock, which every read shares.

## Disk Store

- Encode the pages of a checkpoint without holding the tree's read lock for the whole image, since commits wait for it.
- Save the pages of a checkpoint without walking each of them under the tree's write lock, since reads and commits wait for it.
- Bound the pages that an early write encodes under the tree's read lock, since it encodes an eighth of the cache at once.
