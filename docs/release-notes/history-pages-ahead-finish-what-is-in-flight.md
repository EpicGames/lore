---
type: fix
---

- `lore-revision`: Fixed `lore history`, `lore revision find` and the other commands that read a
  branch's history from the remote cutting short the requests and local store writes of the
  history they had read ahead, once they had read past it or found what they looked for. They now
  let each request and write they started finish, so a command that ends early waits for the
  answers to the requests it has already sent, and sends no retries of them.
