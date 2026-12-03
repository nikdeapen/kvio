# Issues

## Disk Store

- Keep the next flush off the blocks of a dropped flush, for files whose writes go on after their future is dropped.
- Keep the next checkpoint off the header place of a dropped one, for files whose writes go on after their future is dropped.
- Fill leaves past half when keys are written in order, since each split leaves two half-full pages.
- Copy and write less of the free-block map at each checkpoint, since the whole map grows with the free runs.
- Merge a page under a quarter full with a sibling that isn't in memory, since the merge waits for a later write that finds both.
- Keep a scan that reads pages from conflicting with a commit to the keys it already passed, since it reads in pieces.
