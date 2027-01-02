// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The chunks a stream's reader takes from its stream in one read, to frame one at a time.

use quinn::Chunk;
use quinn::ReadError;
use quinn::RecvStream;

/// The chunks a stream's reader has read from its stream at once and not yet framed, which it
/// takes one at a time with [`ChunkBatch::next`]. With marked stream frames, a packet that begins
/// inside a message and holds the start of another carries two chunks of its stream, which a read
/// of one chunk at a time would take the connection's lock for twice.
#[derive(Default)]
pub struct ChunkBatch {
    /// In reverse offset order, so that the next chunk to frame is the last. Kept from batch to
    /// batch, so that a read costs no allocation once it has grown to the batches read.
    chunks: Vec<Chunk>,
}

impl ChunkBatch {
    /// Whether the batch holds no chunk, so that the next [`Self::next`] reads from the stream.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Takes the next chunk of the batch, reading a batch from `stream` first when it holds none,
    /// or answers `None` once the stream is finished. A batch is one chunk of at most `max_length`
    /// bytes, then more of at most `max_length` bytes each, while it holds fewer than `max_chunks`
    /// chunks and fewer than `max_bytes` bytes, as [`RecvStream::read_chunks_unordered`] reads
    /// them, without ordering.
    pub fn next(
        &mut self,
        stream: &mut RecvStream,
        max_length: usize,
        max_bytes: usize,
        max_chunks: usize,
    ) -> impl Future<Output = Result<Option<Chunk>, ReadError>> {
        /// The body of [`ChunkBatch::next`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn next(
            this: &mut ChunkBatch,
            stream: &mut RecvStream,
            max_length: usize,
            max_bytes: usize,
            max_chunks: usize,
        ) -> Result<Option<Chunk>, ReadError> {
            if this.chunks.is_empty() {
                stream
                    .read_chunks_unordered(max_length, max_bytes, max_chunks, &mut this.chunks)
                    .await?;
                this.chunks.reverse();
            }
            Ok(this.chunks.pop())
        }
        next(self, stream, max_length, max_bytes, max_chunks)
    }
}
