---
type: feature
---

- `lore-server`: The stock `loreserver` includes the `command` hook, which runs a program you
  configure in `[hooks.command]` at the hook points you choose, with the operation's inputs, such
  as the repository, branch, user and revision, as its arguments. The program runs directly,
  without a shell. Run before an operation, its exit status decides whether the operation
  proceeds, and its output becomes the message the client sees when it refuses. Run after an
  operation, it doesn't delay the response. Each run has a timeout, and the number of programs
  running at once is limited. The `lore.hooks.command.runs` counter counts the runs by hook point,
  handler and result. The hook is disabled until a settings file enables it; an environment
  variable can't. On Windows, a timed-out program's own child processes keep running.
