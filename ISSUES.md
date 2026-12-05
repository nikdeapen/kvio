# Issues

## Disk Store

- Keep the next flush off the blocks of a dropped flush, for files whose writes go on after their future is dropped.
- Keep the next checkpoint off the header place of a dropped one, for files whose writes go on after their future is dropped.
- Fill leaves past half when keys are written in reverse order, since each split leaves two half-full pages.
- Copy and write less of the free-block map at each checkpoint, since the whole map grows with the free runs.
- Shrink the slot of a page that is yet to be read, since the slots of an inner page's children count for several times its own bytes.
- Drop pages in smaller steps, since a drop of an eighth of the cache keeps the tree locked for writing.
