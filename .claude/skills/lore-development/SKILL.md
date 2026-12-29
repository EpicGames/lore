---
name: lore-development
description: Must be loaded before designing, writing, reviewing, building or testing code in the Lore repository (Rust crates, binaries, configuration, or tests), and before answering questions about it. Routes to the decisions and code standards that govern the change, defines the validation, review and submission steps, and points to the review procedure. Load it before the work, not after.
---

# Lore Development

## Guidance

The standards in `docs/developing/code-standards`, indexed in its `README.md`. You must read each standard a step names before taking that step, in full and in the current session. This skill names the standards and restates only the rules most often missed. Memory of an earlier reading is no substitute. When you report the work, name the standards you read.

- For design trade-offs, read and follow `docs/developing/code-standards/engineering-principles.md`.
- For error handling, read and follow `docs/developing/code-standards/errors.md`.
- For logging, read and follow `docs/developing/code-standards/logging.md`.
- For task spawning, read and follow `docs/developing/code-standards/tasks.md`.
- For async code, read and follow `docs/developing/code-standards/async-futures.md`.
- For tests, and for building and running them, read and follow `docs/developing/code-standards/testing.md`.
- For comments and documentation, read and follow `docs/developing/code-standards/comments.md`.
- For terms in code, comments, messages and docs, read and follow `docs/glossary.md` and the Lore vocabulary in `docs/developing/doc-standards/canon/language.md`.
- For the model a change must keep, read the sections of `docs/explanation/system-design.md` for the area it changes.
- For what the change is reviewed against, read `docs/developing/code-standards/code-review.md`. Its checks apply while writing, not only in review: completeness, concision, performance, reuse and testing.

## Team workspace

When `context/team-workspace.md` exists, follow it before non-trivial work. It describes how to find the specs, decisions and open problems that cover the work, how to track the work, and where to record decisions and knowledge.

## Before writing code

1. Know the problem the work solves: from an issue or ticket, or stated in the change's description. When the work meets the LEP bar in `CONTRIBUTING.md`, the problem is stated in its LEP in `docs/proposals`. Work that meets the LEP bar needs its LEP: don't skip it, and don't let a ticket, spec, PR description or commit message stand in for it. If the problem isn't clear, or the work meets the LEP bar and has no LEP, ask the user before writing code.
2. Search `docs/developing/decisions` for decisions about the work. Read those that apply, and follow them. If the work must depart from an accepted ADR, it comes with a new ADR that supersedes it, in the same change.
3. Read the standards in [Guidance](#guidance) that apply to the work.
4. Search the code for functions and types that already do what the work needs. Generalize one rather than add another beside it, unless the general form costs performance on a hot path, and say so in the new function's doc comment.

## While writing code

Follow the standards in [Guidance](#guidance) that apply to the code.

1. Run `python3 dev.py cargo-check` (`python3 scripts/lore-crate-flags/cargo.py check`) and `python3 dev.py fmt` (`cargo +nightly fmt --all`) after each meaningful edit.
2. Read `testing.md` before building or running any test, and build and run tests as it describes. Build on the `dev` profile, cold and while iterating, with `python3 dev.py build`, and run one unit test with `python3 dev.py unit -p <crate> -- <name>`. Both run `python3 scripts/lore-crate-flags/cargo.py`, which runs any other cargo command the same way, as `testing.md` describes in *The fastest `dev` builds*. Build plainly for a measurement of run time, allocations or memory copies.
3. Write the tests with the code, as `testing.md` describes in *What a change tests*. A fix must start with a test that fails without it.
4. Put Rust unit tests in the crate's `tests/unit/`, not an inline `#[cfg(test)]` module, and put a test in the crate's `tests/standalone/` binary, starting with `lore_base::own_process!()`, only when it needs its own process. Reach a private item only through the crate's `test-util` feature, usually with `#[lore_macro::test_pub]`, as `testing.md` describes. In a crate that splits `tests/unit/` into several binaries, such as `lore-revision`, a new module goes in its parent's file or in the crate's table in `scripts/unit-test-roots/`, and a fixture that tests of other binaries use goes in a `fixture` child module, as `testing.md` describes.
   The tests of `lore-client` and `lore-server` are the packages `lore-client-tests` and `lore-server-tests`, in the crate's `tests/`: run them with `-p lore-client-tests` or `-p lore-server-tests`, since `-p lore-client` and `-p lore-server` run none of them.
5. Validate the finished work with the full unit test suite, `python3 dev.py unit` (`python3 scripts/lore-crate-flags/cargo.py unit`), run as `testing.md` describes, and `python3 dev.py check`, which runs `cargo +nightly fmt --all -- --check`, `python3 scripts/lore-crate-flags/cargo.py clippy --all-targets --config 'build.warnings="deny"' -- -D warnings --no-deps` (the pre-commit hook's lint) and `python3 scripts/workspace-hack/generate.py --check`, and fails where one fails. Lint a feature or test target that lint leaves out, as `testing.md` names them, with `python3 dev.py clippy <cargo args>`.
6. After building, run `lore status --scan` over the whole tree. A build rewrites tracked files such as `Cargo.lock`, and CI fails a change that leaves them out.
7. For a change to async code, read `async-futures.md` §10. You must measure the change against the base as it describes, and report the results in the commit message.
8. After changing a dependency or a feature in a `Cargo.toml`, or updating `Cargo.lock`, regenerate the feature sections and check them, as `testing.md` describes in *One feature set for every command*: `python3 scripts/workspace-hack/generate.py`, then `python3 scripts/workspace-hack/generate.py --check`.

## After writing code

Read the standards in [Guidance](#guidance) that apply to the finished work again, and check the work against them.

1. Record each decision the code made concrete that is hard to reverse, or that establishes a pattern later code should follow, as an ADR in `docs/developing/decisions`, following `adr-template.md` and that directory's `README.md`. When a decision meets this bar, the ADR is required: don't skip it, and don't let a ticket, spec, PR description or commit message stand in for it. Write it in this change or in a follow-up named in the change's description. A new ADR that supersedes one the work departed from belongs in this change. Set a superseded ADR's `status` field to `superseded by [ADR-NNNNN](NNNNN-slug.md)`.
2. Update any page in `docs/explanation`, `docs/how-to`, or `docs/tutorials` that the change makes stale.
3. Add a release note for every change to shipped behaviour: a file in `docs/release-notes/`, as its `README.md` describes, rather than an entry in `docs/release-notes.md`. Only tests, CI, tooling, docs and behaviour-preserving refactors need none.
4. Check each claim in the comments and docs the change adds against the code, not against memory of writing it.
5. Review the change as below, then submit it.

## Reviewing a change

You must review every change locally with the `review-change` skill (`.claude/skills/review-change/SKILL.md`) before you push the change. It reviews the change in a fresh session as `docs/developing/code-standards/code-review.md` describes, fixes the findings that have one obvious fix, and reports the rest. Use the same skill to review another author's change.

After you fix a High or Medium finding in your own change, review it again with `review-change`. Otherwise, stop reviewing once the fixes are in.

## Submitting a change

1. Run all the tests: the full unit and smoke test suites, run as `docs/developing/code-standards/testing.md` describes in *Build profile*, with `python3 dev.py test`, and the checks, with `python3 dev.py check`. `python3 dev.py test` runs `python3 scripts/build-both.py --unit --smoke`, which builds the unit tests, then the smoke binaries with their features, through the compiler wrapper in one target directory, then runs both suites; pytest's options go after it, as in `python3 dev.py test -- -n 16`.
2. Verify the work by hand to prove it works. Run the changed behaviour and check the result. These steps become the CR's test plan.
3. Commit with a message that carries no authorship or tool attribution, such as a `Written with`, `Generated with` or `Co-Authored-By` line. Record a co-author as revision metadata instead, with `lore revision metadata set co-author "<name> <email>"` before `lore commit`.
4. Create the CR, with a description that follows `.crowd/change_request_template.md` and carries no such attribution either.
   - Write the title in Conventional Commits form, `<type>(<scope>): <description>`, as the template describes, with the main crate the work relates to as the scope, such as `fix(lore-revision): `.
   - Describe only the final result. Leave out review rounds, the findings they raised and their fixes, and the iterations of the development loop.
   - List follow-up work and deferred items in a condensed list, one sentence each, not as work items. When there are none, add no section for them.

For a pull request on GitHub, follow `CONTRIBUTING.md` for steps 3 and 4 instead: sign off every commit, and disclose the AI tools used.

For a small update to a submitted CR, a full smoke test run isn't needed. CI runs the smoke tests.
