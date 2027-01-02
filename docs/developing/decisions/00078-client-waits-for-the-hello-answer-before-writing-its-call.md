---
status: accepted
date: 2026-12-29
---

# ADR-00078: The client waits for the hello answer before writing its call

## Context and Problem Statement

[ADR-00025](00025-service-version-compatibility.md) has the client write its hello back-to-back
with its first command, without waiting for the service's answer, so the handshake adds no round
trip. A service whose schemas differ from the client's answers with a refusal and closes the
connection without reading the command. On Windows, closing a socket with data unread resets the
connection, and the client can lose the refusal it has not read yet: about one run in three, a
client of another build then reports a closed or reset connection (os error 10054) instead of the
refusal that tells its user to stop the service. The service now drains a refused client's call
before closing, which protects a client of an earlier build, but a client cannot make a service
of an earlier build drain, and that service is the one the refusal exists for.

## Decision Drivers

- A refused client must reliably learn why, and what to do: stop the service of the other build.
- The fix must work against a service of an earlier build, which only the client can change.
- The handshake's cost per call should stay small.

## Considered Options

- The client writes its call only after the service answers its hello.
- The service drains a refused client's call before closing, and the client keeps writing
  back-to-back.
- The client retries a call whose answer was lost to a reset.

## Decision Outcome

Chosen option: "The client writes its call only after the service answers its hello", because it
is the only option that works against a service of an earlier build: the refusing service then
closes the connection with nothing of the client's unread, so nothing resets it and the refusal
arrives. The socket a move of the external root holds answers the hello the same way, then reads
and discards the call before closing, so its reply is not lost the same way to a client of an
earlier build that wrote its call with its hello.

This supersedes the sequencing in ADR-00025, which had the hello written back-to-back with the
first command. The rest of ADR-00025 stands: the schema handshake, the refusal, and the stop a
service honours whatever the client's schemas.

### Consequences

- Good, because a client of another build reliably receives the refusal, on Windows as elsewhere.
- Bad, because each call pays one round trip over the local socket before its command is written.
- Neutral, because the frames on the wire are unchanged; only their order in time changes, and a
  service of either sequencing reads a client of the other.

## More Information

Measured in the report this change closes: with the call written after the answer, 0 of 1000
refusals were lost against an unchanged service of another build on Windows, against about one
in three before.
