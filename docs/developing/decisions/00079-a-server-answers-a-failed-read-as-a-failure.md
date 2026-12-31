---
status: accepted
date: 2026-12-31
---

# ADR-00079: A server answers a failed store read as a failure, and a listing leaves out only a damaged record

## Context and Problem Statement

A server's repository contexts read the immutable store the way a client's do: a read the store failed counted as content it doesn't hold. A client can fetch such content from the remote. A server has nowhere else to ask, so its handlers took the failure for an absence. A delete of a live branch answered "deleted", a create took a name another repository holds, and a listing left entries out and answered OK. What does a server answer when a read of its store fails, and what of the one record a listing can't use?

## Decision Drivers

- A server never answers or acts as if data it couldn't read didn't exist.
- A caller can tell a short listing from a whole one.
- One damaged record doesn't stop every caller from listing the others.
- Clients keep the error codes they know.

## Considered Options

- Report failures handler by handler, over contexts that read a failure as a miss
- Make every server context strict, and answer each failed read as a failure
- Give a failed read a public error code of its own

## Decision Outcome

Chosen option: "Make every server context strict, and answer each failed read as a failure", because a new handler then gets the failure without asking for it, and no client learns a new code.

- `RepositoryContext::new_server_context` reads strictly: a failed read fails with the store's error, and only content the store doesn't hold is `AddressNotFound`.
- A server never answers a failed read as a record or content that doesn't exist, for which each call has an answer of its own, such as not found. It answers a throttled read as `RESOURCE_EXHAUSTED`, which a client retries, and any other failed read as `INTERNAL`, with the cause in its log. An HTTP download answers `503` and `500` for the two, and `404` for content that doesn't exist.
- A listing or a tree fails as a whole where a read fails. It leaves out a record that is damaged, with a warning in the log, and one that doesn't exist. A tree entry whose last change can't be read is sent without it, as the protocol provides for.
- The causal lock service keeps `UNAVAILABLE`, which its clients retry, for a failed read of a request's branch, and `RESOURCE_EXHAUSTED` for a throttled one. A branch delete answers the same where it reads the branch to check for held locks, on a server with a causal lock store, and it passes on the answer of a lock store that fails. Where the check refuses the delete and the read of whether the branch is the default one fails, the check's answer stands, with the failure in the log.
- Damaged content is one record's content that was read and can't be used: its sizes disagree, it doesn't decompress, or it doesn't hold what it is read as. A damaged file that holds many records, such as a bucket of the local mutable store, fails the read, since which records it held isn't known. The error of a read says so without a code of its own: the internal error carries `lore_base::error::Damaged` as its source, where `is_damaged` finds it. `is_damaged` also counts content larger than what it is read as, content in a form the build can't decode, and nodes that don't make a tree (`Oversized`, `NotSupported` and `InvalidNodeHierarchy`), so a store answers none of them for a read that failed.
- A failure after a write that can't be repeated never answers a code a client retries: it answers `INTERNAL`, or OK without a value the write doesn't depend on, such as the latest revision of a branch just created.

### Consequences

- Good, because a caller that gets a listing has every record that exists but the damaged ones, and the log names those.
- Good, because a check that guards a write, such as whether a name is taken, stops the write when it can't be made.
- Bad, because a store that fails one record's read fails every listing that holds the record until the read succeeds.
- Bad, because a decode error a later change adds counts as a failed read, and fails listings, unless it is built as `Damaged`.
- Neutral, because the contexts of a client's repository still read a failed local read as a miss, which the remote then serves. A read of a branch's metadata, or of the repository's for an archive, reports the failure where no remote is in reach, and so do the reads a client makes straight from the remote's stores, as its check of what an obliteration affects does.

## Pros and Cons of the Options

### Report failures handler by handler, over contexts that read a failure as a miss

- Good, because each change is small.
- Bad, because the read layer has dropped the failure before a handler sees it, and a new handler starts out wrong.

### Give a failed read a public error code of its own

- Good, because a client could tell a damaged record from a store that is down.
- Bad, because the C API and the protocol gain a code that no caller acts on.

## More Information

The contract lands in two changes: the calls that acted on a failed read together with this record, and the lookups and HTTP downloads that only answered wrongly.

[ADR-00023](00023-data-verification-and-trust.md) lists, as a consequence, that a server's own reads through a `remote` store take a payload that fails its check as missing, so that an HTTP download of it answers not found. Under this decision such a read fails, and the download answers `500`.
