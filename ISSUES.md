# Issues

## Store

- Let gets scale with threads, since each one takes the index's read lock and the lock of the recent writes, and changes the count of a value that every transaction shares.
- Take the use time in the attempt of `IndexStore::retry`, since it takes a second read lock of the index for it.

## Disk Store

- Find where the checkpoint task waits under load, since it writes far fewer checkpoints per commit while the machine is busy.
- Encode the pages of a checkpoint without holding the tree's read lock for the whole image, since commits wait for it.
- Save the pages of a checkpoint without walking each of them under the tree's write lock, since reads and commits wait for it.
- Bound the pages that an early write encodes under the tree's read lock, since it encodes an eighth of the cache at once.
- Encode a new base of the free-block map without the allocator's lock, since a flush that starts a segment waits for it.
- Write the blocks that a checkpoint frees in one part of the free-block map, since the next part has them again.
- Grow the slots of the page table without moving them, since an allocator that copies at a resize would stall the tree's write lock.
