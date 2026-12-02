# Issues

## Disk Store

- Seed each log record's checksum with a random salt from the file header, so a stored value can't fake a commit that a torn record makes recovery skip to.
- Keep the next flush off the blocks of a dropped flush, for files whose writes go on after their future is dropped.
