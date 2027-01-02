---
name: lore-development
description: Must be loaded before designing, writing, reviewing, building or testing code in the Lore repository (Rust crates, binaries, configuration, or tests), and before answering questions about it. Routes to the decisions and code standards that govern the change, defines the validation, review and submission steps, and points to the review procedure. Load it before the work, not after.
---

# Lore Development

## Guidance

You must read each standard a step names before taking that step, in full and in the current session: memory of an earlier reading is no substitute. Name the standards you read when you report the work. In `docs/developing/code-standards`, read and follow:

- `engineering-principles.md` for design trade-offs.
- `errors.md` for error handling, and `logging.md` for logging.
- `tasks.md` for task spawning, and `async-futures.md` for async code.
- `testing.md` for what to test and how to write tests.
- `running-tests.md` for building, and for running tests.
- `comments.md` for comments and documentation.
- `code-review.md` for what the change is reviewed against. Its checks apply while writing too.

For any change, also follow `docs/glossary.md` and the Lore vocabulary in `docs/developing/doc-standards/canon/language.md` for terms, and read the sections of `docs/explanation/system-design.md` for the area, whose model the change must keep.

## Team workspace

When `context/team-workspace.md` exists, follow it before non-trivial work. It describes how to find the specs, decisions and open problems that cover the work, how to track the work, and where to record decisions and knowledge.

## Before writing code

1. Know the problem the work solves, from an issue, a ticket or the change's description. Work that meets the LEP bar in `CONTRIBUTING.md` needs an LEP in `docs/proposals` that states the problem, and nothing else stands in for it. If the problem isn't clear, or a required LEP is missing, ask the user before writing code.
2. Search `docs/developing/decisions` for decisions about the work, and follow those that apply. Work that must depart from an accepted ADR comes with a new ADR that supersedes it, in the same change.
3. Read the standards that apply to the work.
4. Search the code for functions and types that already do what the work needs. Generalize one rather than add another beside it, unless the general form costs performance on a hot path, and say so in the new function's doc comment.

## While writing code

1. Run `python3 dev.py cargo-check` and `python3 dev.py fmt` after each meaningful edit.
2. Read `running-tests.md` before building or running a test. Build with `python3 dev.py build`, run a unit test with `python3 dev.py unit -p <crate> -- <name>`, and run any other cargo command as `python3 scripts/lore-crate-flags/cargo.py <cargo args>`. Build plainly where `running-tests.md` says to.
3. Read `testing.md`, and write the tests with the code. A fix must start with a test that fails without it.
4. Put a unit test in the crate's `tests/unit/`, not an inline `#[cfg(test)]` module, and one that needs its own process in `tests/standalone/`, starting with `lore_base::own_process!()`. Reach a private item only through the crate's `test-util` feature, usually with `#[lore_macro::test_pub]`. `-p lore-client` and `-p lore-server` run no tests: name `lore-client-tests` or `lore-server-tests`.
5. Validate the finished work with its tests and `python3 dev.py check`, and run and lint the suites that `running-tests.md` names for the change in *Suites run by hand*.
6. After building, run `lore status --scan` over the whole tree. A build rewrites tracked files such as `Cargo.lock`, and CI fails a change that leaves them out.
7. For a change to async code, you must measure the change against the base as `async-futures.md` §10 describes, and report the results in the commit message.
8. After changing a dependency or a feature in a `Cargo.toml`, or updating `Cargo.lock`, run `python3 scripts/workspace-hack/generate.py`, then the same with `--check`.

## In every iteration

Speed and performance are the top priority.

1. Before you push a change, assess what it costs: the reads, writes, requests, copies, allocations, locks and future size of a call, how often the call repeats, and the same for the code it replaces. A fix must not slow a path that repeats.
2. Where the code doesn't settle a cost, count it in a unit test or with `scripts/type-sizes.py`, or measure that path at once. Run the full measurements once, on the final code.
3. Run only the tests the change touches, those that CI skips included: `running-tests.md` says what CI runs. Show once, on the final code, that each new test fails without its part of the change.
4. Commit and push each finished step, and always before a long test run or a review, so that no work is lost. Push what isn't ready to a branch without a CR.

## After writing code

Read the standards that apply again, and check the finished work against them.

1. Record each decision that is hard to reverse, or that sets a pattern later code should follow, as an ADR in `docs/developing/decisions`, by its `README.md` and `adr-template.md`. Nothing else stands in for it. Write it in this change or in a follow-up named in the change's description. One that supersedes another belongs in this change, and sets the other's `status` to `superseded by [ADR-NNNNN](NNNNN-slug.md)`.
2. Update any page in `docs/explanation`, `docs/how-to`, or `docs/tutorials` that the change makes stale.
3. Add a release note for every change to shipped behaviour: a file in `docs/release-notes/`, as its `README.md` describes, not an entry in `docs/release-notes.md`. Only tests, CI, tooling, docs and behaviour-preserving refactors need none.
4. Check each claim in the comments and docs the change adds against the code, not against memory of writing it.
5. Review the change as below, then submit it.

## Reviewing a change

You must review every change locally with the `review-change` skill (`.claude/skills/review-change/SKILL.md`) before you submit it. Use the same skill to review another author's change.

## Submitting a change

1. Submit only a revision on which the change's tests and `python3 dev.py check` pass.
2. Verify the work by hand: run the changed behaviour and check the result. These steps become the CR's test plan.
3. Commit with a message that carries no authorship or tool attribution, such as a `Written with`, `Generated with` or `Co-Authored-By` line. Record a co-author as revision metadata instead, with `lore revision metadata set co-author "<name> <email>"` before `lore commit`.
4. Create the CR, with a description that follows `.crowd/change_request_template.md` and carries no such attribution either.
   - Write the title in Conventional Commits form, with the main crate the work relates to as the scope, such as `fix(lore-revision): <description>`.
   - Describe only the final result, not review rounds, their findings and fixes, or the iterations of the development loop. The only exception is the Review line that ends the template's Test Plan.
   - List follow-up work and deferred items in one sentence each, not as work items. When there are none, add no section for them.

For a pull request on GitHub, follow `CONTRIBUTING.md` for steps 3 and 4 instead: sign off every commit, and disclose the AI tools used.
