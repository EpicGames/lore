---
type: fix
---

- `lore-client`: Fixed `lore service set-external-directory` leaving the Lore service stopped
  when Ctrl-C or a termination signal arrived after the move and before the command had started
  the service again. The command now starts the service again in that case, and the signal ends
  only its wait for the service to answer.
