# Issues

## Store

- Let gets scale with threads, since each one writes to the index's read lock, which every read shares.

## Disk Store

- Encode the pages of a checkpoint without holding the tree's read lock for the whole image, since commits wait for it.
