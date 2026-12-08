---
type: fix
---

- `lore-revision`: Fixed `lore branch create`, by a user a linked repository refuses, taking the
  links to that repository off the new branch in a `Repin links onto branch <name>` revision. Every
  link now keeps following the new branch and reads its pin. The first commit through such a link,
  by a user the linked repository grants, makes the branch there from the pin, and the push
  publishes it. `lore link update` and `lore link info` take the latest of the nearest branch it
  came from that the repository holds, and a merge of that branch, where the link's pin is on its
  history, moves the link without making the branch.
- `lore-revision`: A push refused by a linked repository now names that repository alone, not the
  link's path or branch.
