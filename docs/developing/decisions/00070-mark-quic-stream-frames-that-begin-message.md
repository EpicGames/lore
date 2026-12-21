---
status: accepted
date: 2026-12-19
---

# ADR-00070: Mark the QUIC stream frames that begin a message

## Context and Problem Statement

Lore's QUIC protocols carried messages, the commands and their responses, back to back on each
stream. A message was a header, which gave the length of its payload, followed by the payload. The
receiver read a stream's data in the order it arrived and framed a message once it had the
message's header. It found each header from the one before it.

When the packet carrying a header was lost, the receiver couldn't tell where any later message on
the stream began. It held every byte after the lost header until the retransmission arrived, at
least one round trip later, though most of those bytes were whole messages it could have handled.
QUIC handed the receiver each stream frame's data with its offset, but nothing in the frame or in
the stream bytes said whether that data began a message.

How can a receiver find the messages after a lost header, without changing the bytes the protocols
put on a stream, and while small messages still share a packet?

## Decision Drivers

- The bytes on a stream stay as they are, so peers of different versions keep working together.
- A receiver holds only the bytes of the messages whose header it lacks.
- Small messages still share packets up to the path's packet size.
- A receiver never takes payload bytes for a header.
- The bytes added to a packet stay few.

## Considered Options

- Cut stream frames on an offset grid
- Add a marker to the stream bytes
- Mark the stream frames that begin a message, with a negotiated frame type
- Mark them by writing a frame's length field longer than needed
- Send each message on a QUIC stream of its own

## Decision Outcome

Chosen option: "Mark the stream frames that begin a message, with a negotiated frame type",
because it's the only option that keeps the stream bytes, never takes a payload byte for a header,
and adds one byte to each frame it marks.

The decision sets these rules:

- Each side sends a QUIC transport parameter of Lore's own, saying it accepts marked stream frames.
  A side sends marked frames only to a peer that sent the parameter, and plain stream frames to any
  other peer.
- A marked stream frame carries the same fields as a stream frame. Its type says that the first
  byte of its data is the first byte of a message header.
- The sender marks every frame that begins at a message start. A frame that begins inside a message
  ends at the next message start, and a marked frame carries on from there, in the same packet when
  it fits. A frame needs only its first message start marked: the receiver finds the later ones
  from the headers. Retransmitted data follows the same rules.
- The receiver begins a message at each mark and frames forward from it. A message whose end runs
  past the next mark, or a mark inside a message whose header the receiver has read, closes the
  connection.

### Consequences

- Good, because after a lost packet the receiver holds only the bytes of the messages whose header
  it lacks, and hands on every later message as it completes. Over loopback with a 50 ms round
  trip and packets lost at random, 48-byte messages written every 2 ms on each of 8 streams are
  framed about 25 ms after they're written when nothing is lost. At 0.5% loss, 0.5% of them take
  more than 40 ms, and at 2% loss 2.1%, against 8.8% and 33% in plain stream frames. The
  99th-percentile delay at 0.5% loss is 26 ms, against 73 ms. Messages of 256 KiB, sent as one
  message in 50, gain nothing, since most of them lose a packet of their own. The longest delay
  stays the same.
- Good, because the stream bytes, the message formats and the protocol names stay the same, and a
  peer that doesn't send the transport parameter gets plain stream frames.
- Good, because small messages still share frames and packets.
- Good, because a false mark can only close the connection of the peer that sent it.
- Bad, because a packet that begins inside a message and holds the start of another, as most
  packets of a burst of small messages do, carries an extra frame header of 4 to 13 bytes, at most
  once for each stream in the packet when nothing is retransmitted.
- Bad, because sending and receiving that extra frame costs time when nothing is lost: on one
  thread over loopback, messages of about 1 KB take 13 to 14% longer than in plain stream frames,
  read in batches either way, while at 48 bytes and at 256 KiB the difference is too small to
  measure: a 256 KiB message carries one more frame across about 186 packets.
- Bad, because Lore carries the frame type, the transport parameter and the sender's record of
  message starts in its own copies of quinn-proto and quinn, which every update of either must
  keep.
- Neutral, because the receiver hands on messages out of stream order, as it already did when a gap
  fell inside an earlier message's payload.

## Pros and Cons of the Options

### Cut stream frames on an offset grid

The sender begins each frame that continues a message at an offset that is a multiple of a grid
size, and each frame that begins a message anywhere else.

- Good, because it needs no new frame type.
- Bad, because a header that falls on the grid looks like a continuation, so one header in each
  grid size is missed.
- Bad, because a frame that continues a message ends early to reach the grid, which wastes about
  half the grid size in each packet.

### Add a marker to the stream bytes

A padding message that keeps headers on known offsets, or the offset of the next header written at
fixed intervals in the stream.

- Good, because it needs no change to QUIC.
- Bad, because it changes the bytes on the stream, so every protocol needs a new version.

### Mark the stream frames that begin a message, with a negotiated frame type

- Good, because of the consequences above.
- Bad, because it needs Lore's own copies of quinn-proto and quinn.

### Mark them by writing a frame's length field longer than needed

QUIC accepts a field written in more bytes than its value needs, so a four-byte length could mark
a frame.

- Good, because any QUIC receiver accepts such a frame.
- Bad, because it adds 2 to 4 bytes to each marked frame instead of 1, and hides the mark in an
  encoding choice.

### Send each message on a QUIC stream of its own

- Good, because QUIC delivers each stream's data apart, so a loss on one stream holds back no
  other.
- Bad, because every message pays for a stream of its own at both ends, and small messages no
  longer share frames.

## More Information

[ADR-00043](00043-one-writer-task-per-quic-stream.md) and
[ADR-00044](00044-one-writer-task-per-quic-stream-for-server-responses.md) record how the client
and the server write the messages of a stream.
