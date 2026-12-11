---
type: feature
---

- `lore`: `lore revision info --repository-id <id>` reads a revision of another repository, such
  as a linked one, through the instance. With no revision it reads the latest revision of that
  repository's default branch, and a revision that names no branch, such as `@5`, is taken on
  that branch. `--delta` prints that repository's paths as it holds them. The C API takes the ID
  in `repository` on `lore_revision_info_args_t`.
