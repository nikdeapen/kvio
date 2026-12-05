# Issues

## Disk Store

- Shrink the slot of a page that is yet to be read, since the slots of an inner page's children count for several times its own bytes.
- Drop pages in smaller steps, since a drop of an eighth of the cache keeps the tree locked for writing.
