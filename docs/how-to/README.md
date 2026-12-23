# How-To guides

Goal-driven directions for getting a specific task done.

## What this folder is

How-To guides are directions. Each one walks through a specific problem or toward a particular result. They assume you're already familiar with the basics. If you're still learning, start with tutorials.

## Guides

- [Install the Lore CLI](install-lore-cli.md) — get the `lore` binary onto your PATH and ready to use.
- [Deploy a local Lore Server](deploy-local-lore-server.md) — stand up a single-host Lore Server you can push to and clone from.
- [Run parallel instances over a shared store](run-parallel-instances-over-a-shared-store.md) — Lore's equivalent of worktrees: keep many working trees of a repository over one store, and move, prune, and remove them.
- [Use virtual instances on Linux](use-virtual-instances-on-linux.md) — clone a repository as a FUSE mount the Lore service serves, get your virtual instances back after the service stops, and move and remove them.
- [Move the external directories of virtual instances](move-the-external-directories-of-virtual-instances.md) — keep what your virtual instances write in another directory, move it back, and recover a lost or failed external root.
- [Run a machine server for containers](run-a-machine-server-for-containers.md) — serve the containers of a build machine from one Lore server and one content cache, each container through a socket of its own.
- [Run a program at Lore Server hook points](run-a-program-at-lore-server-hook-points.md) — protect branches with a Python script the server runs before each push, branch creation and branch deletion, log each branch the server creates with another, and notify a service of each push with `curl`.
- [Isolate work in a scope](isolate-work-in-a-scope.md) — create a scope, create and push branches in it, and rename, archive and restore it.
- [Write view filters and ignore files](write-view-filters-and-ignore-files.md) — choose what reaches your working tree and what you can commit, with one rule syntax.
- [Cancel a call through the C API](cancel-a-call-through-the-c-api.md) — stop a sync, a clone, or a batch of storage writes your program started, learn how each call ended, and shut the library down.

## Suggested starting points

- **Writing a new How-To?** Start at the [doc-standards walkthrough](../developing/doc-standards/writing-a-doc.md).
- [How-To template](how-to-template.md) — copy this when starting a new How-To guide.

See [docs/README.md](../README.md) for the full docs structure.
