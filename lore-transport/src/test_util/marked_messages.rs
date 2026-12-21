// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Writes a test's messages to a QUIC stream as Lore's stream writers do, each header marked as
//! the start of a message.

use bytes::Bytes;

use crate::quic::QuicOpCode;
use crate::quic::command_header::CommandHeader;
use crate::quic::frame_queue::FrameChunks;
use crate::quic::frame_queue::FrameQueue;

/// Writes the frames `(header, payload)` to `send` in full through a [`FrameQueue`], as Lore's
/// stream writers do, each header marked as the start of a message.
pub async fn write_marked_frames(
    send: &mut quinn::SendStream,
    frames: impl IntoIterator<Item = (Bytes, Bytes)>,
) -> Result<(), quinn::WriteError> {
    let mut queue = FrameQueue::new(1);
    for (header, payload) in frames {
        queue.push(FrameChunks::new(header, &mut [payload]), ());
    }
    while !queue.is_empty() {
        let (chunks, message_starts) = queue.unwritten();
        send.write_message_chunks(chunks, message_starts).await?;
        queue.pop_written(|()| {});
    }
    Ok(())
}

/// Writes the messages `(command_id, payload size)` of `opcode` to `send` with
/// [`write_marked_frames`], each payload byte the low byte of its message's command id.
pub async fn write_marked_messages(
    send: &mut quinn::SendStream,
    opcode: QuicOpCode,
    messages: &[(u32, usize)],
) {
    let frames = messages.iter().map(|&(command_id, size)| {
        (
            Bytes::copy_from_slice(&CommandHeader::new(opcode, command_id, size).to_bytes()),
            Bytes::from(vec![command_id as u8; size]),
        )
    });
    write_marked_frames(send, frames)
        .await
        .expect("the messages are written");
}
