# Issues

## Disk Store

- Keep the next flush off the blocks of a dropped flush, for files whose writes go on after their future is dropped.
- Keep the next checkpoint off the header place of a dropped one, for files whose writes go on after their future is dropped.
- Free the image of a failed or dropped checkpoint, whose blocks stay in use until the store opens.
