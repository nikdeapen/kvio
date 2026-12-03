# Issues

## Disk Store

- Keep the next flush off the blocks of a dropped flush, for files whose writes go on after their future is dropped.
- Keep the next checkpoint off the header place of a dropped one, for files whose writes go on after their future is dropped.
- Fill leaves past half when keys are written in order, since each split leaves two half-full pages.
- Copy and write less of the free-block map at each checkpoint, since the whole map grows with the free runs.
- Merge a page under a quarter full with a sibling that isn't in memory, since the merge waits for a later write that finds both.
- Keep a scan that reads pages from conflicting with a commit to the keys it already passed, since it reads in pieces.
- Write changed inner pages early too, since an early write of a leaf changes the pages above it and they stay until a checkpoint.
- Check a transaction's reads in pieces, since a check that loads pages holds each page it reads until it's done.
- Keep the pages that a replay at open changes within the cache, since they stay in memory until the open's checkpoint.
- Retire the new run of a large value whose leaf is gone when its image is saved, if its key's path reaches a page not in memory.
- Count the slots of a loaded inner page's unread children toward the cache, since only pages count now.
- Pick the pages to drop or write early without a pass over every slot, since each pick sorts the pages in memory.
