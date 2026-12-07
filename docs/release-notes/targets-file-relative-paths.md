---
type: breaking
---

- `lore-client`: Relative entries in `--targets` files are now resolved from the directory containing the targets
  file. Update existing files whose entries were relative to the command's working directory, or use absolute paths.
