# Architectural decision records

Documents describing the various architectural decisions that have been made during the course of Lore development and the reasoning behind them.

## When to write one

Write an ADR when a change makes a decision that is hard to reverse, or that establishes a pattern later code should follow. Most changes make no such decision. When a change does, the ADR is required: don't skip it, and don't let a ticket, spec, PR description or commit message stand in for it.

A new ADR is retrospective. It records why the decision was made, so that later contributors don't relitigate it. Write it with the code that makes the decision concrete, or after it. An ADR is never a proposal: to align on a change before it merges, write an [LEP](../../proposals/README.md).

Once an ADR is accepted, new code follows it. A change that departs from an accepted ADR comes with a new ADR that supersedes it, in the same change.

## Format

ADRs are append-only and numbered sequentially. Filename pattern: `NNNNN-<slug>.md`. No two ADRs share a number, which `scripts/check-adr-numbers.sh` enforces: a change whose ADR collides with one that merged first takes the next free number before it merges. The required header and sections are in the [ADR section of the doc types](../doc-standards/canon/doc-types.md#adr).

## Suggested starting points

- **Documenting a new Architectural Decision?** Start at the [doc-standards walkthrough](../doc-standards/writing-a-doc.md).
- [ADR template](adr-template.md). Copy this when starting a new ADR.

See [docs/README.md](../README.md) for the full docs structure.
