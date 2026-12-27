# AGENTS.md

Guidance for AI agents working in this repository.

**Read and follow `.claude/skills/lore-development/SKILL.md` at the start of every session,
before any other work.** Load it as a skill where your tool supports skills. It applies to
every task, routes to the standards and decision rules that govern the change, and defines
the review and submission steps. Read it again when the conversation is compacted or
resumed, and tell every subagent you brief to read it too.

The entry point for building and testing is `dev.py` in the repository's root (`python3 dev.py
--help`): the skill's build, validate and submit steps name its subcommands and what each runs.

When `context/team-workspace.md` exists, read it before non-trivial work and follow it. It
names the team's workspace for specs, plans, work items and decisions, and how to reach it.
Without it, work proceeds normally, and specs and plans stay in `context/`.
