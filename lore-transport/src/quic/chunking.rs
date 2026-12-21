// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::collections::btree_map::Entry;
use std::sync::mpsc::Sender;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use bytes::BytesMut;
use lore_base::lore_trace;
use quinn::Chunk;
use smallvec::SmallVec;
use zerocopy::IntoBytes;

use crate::quic::command_header::COMMAND_HEADER_SIZE_V4;
use crate::quic::command_header::CommandHeader;

#[derive(Debug)]
pub struct QuicMessage {
    pub header: CommandHeader,
    pub payload: Option<Bytes>,
    /// When the chunk completing the message's header arrived, where the caller supplied arrival
    /// times.
    pub header_at: Option<Instant>,
}

/// Bytes and chunks a [`ParallelChunking`] holds that are not yet framed into messages, or a cap
/// on them. A held chunk keeps alive the whole buffer it was received in, so the chunks bound the
/// memory held where the bytes do not. Each message it tracks, past the one open at the end of
/// what it has framed, counts as a chunk too, so a cap on chunks also bounds the messages a mark
/// can open.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct Held {
    pub bytes: u64,
    pub chunks: u64,
}

impl Held {
    /// Whether the bytes or the chunks are over their cap in `cap`.
    pub fn exceeds(self, cap: Held) -> bool {
        self.bytes > cap.bytes || self.chunks > cap.chunks
    }

    /// The bytes and chunks of `self` beyond those of `other`, or none of either.
    pub fn less(self, other: Held) -> Held {
        Held {
            bytes: self.bytes.saturating_sub(other.bytes),
            chunks: self.chunks.saturating_sub(other.chunks),
        }
    }
}

/// Why a [`ParallelChunking`] could not frame a chunk.
#[derive(Debug)]
pub enum FramingRefusal {
    /// A header naming a payload larger than the maximum chunk size, or bytes at an offset
    /// already framed past. Carries the offending header, or the default header for the latter.
    BadHeader(CommandHeader),
    /// A mark that can't begin a message: inside a message whose header has been read, inside the
    /// header of the message whose region holds it, or too close before the next mark for a
    /// header. Or a message that ends past the next mark, or too close before it for a header.
    /// Carries the offset of the mark. A conforming peer marks only where a message begins, so the
    /// peer's framing can't be trusted and the connection has to be closed.
    MarkInsideMessage(u64),
}

/// Why [`ParallelChunking::resolve_capped_into`] refused a chunk.
#[derive(Debug)]
pub enum ChunkRefusal {
    /// The chunk could not be framed.
    Framing(FramingRefusal),
    /// What was held once the chunk was taken, which exceeds the cap.
    HeldOverCap(Held),
}

pub enum ChunkingMetric {
    Stall(Duration),
    PendingChunks(usize),
}

pub struct SerialChunking {
    header_size: usize,
    max_chunk_size: u32,

    request: CommandHeader,
    payload: Option<bytes::BytesMut>,
    request_bytes: [u8; COMMAND_HEADER_SIZE_V4],
    request_bytes_read: usize,
    /// Where the message currently being assembled begins. Advances as each one is framed.
    start_offset: u64,
    current_offset: u64,
    pending_chunks: Vec<Chunk>,

    metrics: Option<Sender<ChunkingMetric>>,
    stall_start: Instant,
}

impl SerialChunking {
    pub fn new(
        header_size: usize,
        max_chunk_size: usize,
        metrics: Option<Sender<ChunkingMetric>>,
    ) -> Self {
        debug_assert!(header_size <= COMMAND_HEADER_SIZE_V4);

        SerialChunking {
            header_size,
            max_chunk_size: max_chunk_size as u32,
            request: CommandHeader::default(),
            payload: None,
            request_bytes: [0u8; COMMAND_HEADER_SIZE_V4],
            request_bytes_read: 0,
            start_offset: 0,
            current_offset: 0,
            pending_chunks: vec![],
            metrics,
            stall_start: Instant::now(),
        }
    }

    /// The header of the message being assembled, once enough bytes have arrived to read it.
    fn command_header(&self) -> Option<&CommandHeader> {
        if self.request_bytes_read >= self.header_size {
            return Some(&self.request);
        }
        None
    }

    /// Frames whatever messages the chunk completes, appending them to `messages`.
    ///
    /// The buffer belongs to the caller so a stream can keep one across its read loop: a chunk
    /// carrying several messages then costs no allocation in steady state.
    ///
    /// Returns the offending header if one declares a payload larger than the chunk size cap,
    /// which is fatal to the stream.
    pub fn resolve_into(
        &mut self,
        new_chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        let mut pending_chunk_change = None;

        let mut next_chunk = Some(new_chunk);
        while let Some(mut chunk) = next_chunk.take() {
            if chunk.offset == self.current_offset {
                while !chunk.bytes.is_empty() {
                    if self.request_bytes_read < self.header_size {
                        // Read the request header
                        if chunk.bytes.len() + self.request_bytes_read < self.header_size {
                            let got_count = chunk.bytes.len();
                            self.request_bytes
                                [self.request_bytes_read..(self.request_bytes_read + got_count)]
                                .copy_from_slice(chunk.bytes.as_ref());

                            self.request_bytes_read += got_count;
                            self.current_offset += got_count as u64;
                            chunk.bytes.clear();
                        } else {
                            let remain_count = self.header_size - self.request_bytes_read;
                            let remain_bytes = chunk.bytes.split_to(remain_count);

                            self.request_bytes[self.request_bytes_read..self.header_size]
                                .copy_from_slice(remain_bytes.as_ref());

                            self.request = if self.header_size == COMMAND_HEADER_SIZE_V4 {
                                CommandHeader::from_bytes_v4(self.request_bytes.as_bytes())
                            } else {
                                CommandHeader::from_bytes(self.request_bytes.as_bytes())
                            };
                            // The cap bounds a payload allocation. An error header's size field
                            // is a status code, so there is no payload for it to bound and a
                            // large status is not oversized.
                            if !self.request.error
                                && self.request.size_or_status > self.max_chunk_size
                            {
                                return Err(self.request);
                            }

                            self.request_bytes_read = self.header_size;
                            self.current_offset += remain_count as u64;

                            lore_trace!("QUIC stream read request header {:?}", self.request);

                            // If error there is no more data, otherwise allocate buffer for response payload
                            if !self.request.error && self.request.size_or_status > 0 {
                                if chunk.bytes.len() >= self.request.size_or_status as usize {
                                    // Happy path, we can directly use buffer as it contains the full request
                                    let size = self.request.size_or_status as usize;
                                    let current_payload = chunk.bytes.split_to(size);

                                    self.current_offset += size as u64;

                                    lore_trace!(
                                        "QUIC stream read {} bytes complete payload from single chunk",
                                        size
                                    );

                                    self.request_bytes_read = 0;
                                    self.start_offset = self.current_offset;
                                    messages.push(QuicMessage {
                                        header: self.request,
                                        payload: Some(current_payload),
                                        header_at: None,
                                    });
                                } else {
                                    // Allocate buffer for request payload
                                    self.payload = Some(bytes::BytesMut::with_capacity(
                                        self.request.size_or_status as usize,
                                    ));
                                }
                            } else {
                                self.request_bytes_read = 0;
                                self.start_offset = self.current_offset;
                                messages.push(QuicMessage {
                                    header: self.request,
                                    payload: None,
                                    header_at: None,
                                });
                            }
                        }
                    }
                    if let Some(mut current_payload) = self.payload.take() {
                        let size = std::cmp::min(
                            current_payload.capacity() - current_payload.len(),
                            chunk.bytes.len(),
                        );

                        let this_chunk = chunk.bytes.split_to(size);
                        current_payload.extend_from_slice(this_chunk.as_bytes());

                        self.current_offset += size as u64;

                        lore_trace!(
                            "QUIC stream read {} bytes for a total of {} / {} bytes of payload",
                            size,
                            current_payload.len(),
                            current_payload.capacity()
                        );

                        if current_payload.capacity() == current_payload.len() {
                            self.request_bytes_read = 0;

                            self.start_offset = self.current_offset;
                            messages.push(QuicMessage {
                                header: self.request,
                                payload: Some(current_payload.freeze()),
                                header_at: None,
                            });
                        } else {
                            self.payload = Some(current_payload);
                        }
                    }
                }
            } else {
                // Queue for later processing
                lore_trace!(
                    "Got out of order chunk @ offset {}, current offset is {}",
                    chunk.offset,
                    self.current_offset
                );
                if self.pending_chunks.is_empty() {
                    self.stall_start = Instant::now();
                }
                self.pending_chunks.push(chunk);
                pending_chunk_change = Some(self.pending_chunks.len());
            }

            for (ichunk, chunk) in self.pending_chunks.iter().enumerate() {
                if chunk.offset == self.current_offset {
                    lore_trace!(
                        "Grab out of order chunk @ current offset {} - {} ooo chunks remaining",
                        self.current_offset,
                        self.pending_chunks.len() - 1
                    );
                    next_chunk = Some(self.pending_chunks.swap_remove(ichunk));
                    pending_chunk_change = Some(self.pending_chunks.len());
                    if self.pending_chunks.is_empty()
                        && let Some(metrics) = self.metrics.as_mut()
                    {
                        let _ = metrics.send(ChunkingMetric::Stall(self.stall_start.elapsed()));
                    }
                    break;
                }
            }
        }

        if let Some(pending_chunk_change) = pending_chunk_change
            && let Some(metrics) = self.metrics.as_mut()
        {
            let _ = metrics.send(ChunkingMetric::PendingChunks(pending_chunk_change));
        }

        Ok(())
    }
}

/// One serial run over a contiguous region of the stream.
///
/// A run frames messages strictly in order from where it starts, so it is only useful alongside
/// others: splitting a stalled run in two lets the bytes piling up behind its gap be framed by a
/// second run rather than waiting on the first.
struct SerialBoundary {
    assembler: SerialChunking,

    /// Whether `pending_chunks` is in offset order. Arrivals leave it stale, and the reading paths
    /// restore it on demand, so a backlog costs one sort per read rather than one per arrival.
    chunks_sorted: bool,

    /// Where the run stops, once it has been split and a successor owns the bytes beyond. `None`
    /// while this is the last run, which owns everything the peer has yet to send.
    end_exclusive: Option<u64>,
}

impl SerialBoundary {
    pub fn resolve_into(
        &mut self,
        new_chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        self.assembler.resolve_into(new_chunk, messages)?;
        if !self.assembler.pending_chunks.is_empty() {
            self.chunks_sorted = false;
        }
        Ok(())
    }

    /// Whether this run is part-way through a message: bytes of one have arrived, and it has not
    /// been framed yet. A run assembles one message at a time, so this is its pending count.
    fn has_pending_message(&self) -> bool {
        self.assembler.request_bytes_read > 0
            || self.assembler.payload.is_some()
            || !self.assembler.pending_chunks.is_empty()
    }

    /// Restores the offset order the reading paths rely on. A no-op unless a chunk has arrived
    /// since the last call, so the sort is paid once per assembly rather than once per arrival.
    fn sort_chunks(&mut self) {
        if !self.chunks_sorted {
            self.assembler
                .pending_chunks
                .sort_by_key(|chunk| chunk.offset);
            self.chunks_sorted = true;
        }
    }

    /// Removes every byte at or past `end_exclusive`, for the boundary that owns them.
    /// Returns in reverse offset order
    fn split_off_surplus(&mut self, end_exclusive: u64) -> Vec<Chunk> {
        if self.assembler.pending_chunks.is_empty() {
            return vec![];
        }
        self.sort_chunks();

        let mut surplus = vec![];

        while let Some(last) = self.assembler.pending_chunks.last_mut() {
            if last.offset >= end_exclusive {
                let chunk = self
                    .assembler
                    .pending_chunks
                    .pop()
                    .expect("a chunk was just observed at the back");
                surplus.push(chunk);
                continue;
            }

            if last.offset + last.bytes.len() as u64 > end_exclusive {
                let keep = (end_exclusive - last.offset) as usize;
                let remainder = last.bytes.split_off(keep);
                surplus.push(Chunk {
                    offset: end_exclusive,
                    bytes: remainder,
                    marked: false,
                });
            }
            break;
        }

        surplus
    }
}

/// Frames messages serially until a run stalls, then splits it so later messages need not wait on
/// an earlier gap.
///
/// A stream that arrives in order never splits and costs what [`SerialChunking`] costs. Splitting
/// only begins once a run has queued `split_chunk_threshold` chunks behind a gap, which bounds what
/// the reordering tolerance costs a stream that does not need it. The threshold is the whole
/// tuning surface: too low and streams split when the gap would have filled on its own, too high
/// and a stalled run blocks messages that were ready.
pub struct ThresholdSerialChunking {
    header_size: usize,
    max_chunk_size: usize,
    split_chunk_threshold: usize,

    /// In order of start offset. The last one is always open-ended.
    boundaries: Vec<SerialBoundary>,

    metrics: Option<Sender<ChunkingMetric>>,
    /// When chunks first became unconsumable behind a gap, while that is still the case.
    stall_start: Option<Instant>,
    reported_pending_chunks: usize,
}

impl ThresholdSerialChunking {
    pub fn new(
        header_size: usize,
        max_chunk_size: usize,
        split_chunk_threshold: usize,
        metrics: Option<Sender<ChunkingMetric>>,
    ) -> Self {
        debug_assert!(header_size <= COMMAND_HEADER_SIZE_V4);

        let mut return_value = ThresholdSerialChunking {
            header_size,
            max_chunk_size,
            split_chunk_threshold,
            boundaries: vec![],

            metrics,
            stall_start: None,
            reported_pending_chunks: 0,
        };
        let first_boundary = return_value.open_at(0);
        return_value.boundaries.push(first_boundary);
        return_value
    }

    /// How many runs are currently open. A run per in-flight message is the cost of splitting, so
    /// a test can hold it to what the stream actually needs.
    #[cfg(feature = "test-util")]
    pub fn open_run_count(&self) -> usize {
        self.boundaries.len()
    }

    /// Opens a run beginning at `offset`, with no end until it is split.
    fn open_at(&self, offset: u64) -> SerialBoundary {
        let mut assembler = SerialChunking::new(
            self.header_size,
            self.max_chunk_size,
            None, /* no metrics, we do them higher up */
        );
        assembler.current_offset = offset;
        // The run begins here too, and `boundary_for_offset` reads it to decide ownership.
        assembler.start_offset = offset;
        SerialBoundary {
            assembler,
            chunks_sorted: true,
            end_exclusive: None,
        }
    }

    /// The boundary owning `offset`: the last one starting at or before it that has not already
    /// been framed past it.
    fn boundary_for_offset(&self, offset: u64) -> Option<usize> {
        self.boundaries
            .iter()
            .enumerate()
            .rev()
            .find(|(_, boundary)| {
                if boundary.assembler.start_offset <= offset {
                    boundary.end_exclusive.is_none_or(|end| end > offset)
                } else {
                    false
                }
            })
            .map(|(index, _)| index)
    }

    /// As [`Self::resolve`], appending to a caller-supplied buffer.
    pub fn resolve_into(
        &mut self,
        new_chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        let result = self.frame_chunk(new_chunk, messages);
        self.report_metrics();
        result
    }

    /// Reports what this chunk cost.
    ///
    /// A stall runs for as long as any run is holding chunks it cannot consume because an earlier
    /// byte has not arrived. A message spanning many chunks delivered in order queues nothing and
    /// so does not stall. The pending count is how many runs are part-way through a message.
    fn report_metrics(&mut self) {
        let Some(metrics) = self.metrics.as_ref() else {
            return;
        };

        let queued: usize = self
            .boundaries
            .iter()
            .map(|boundary| boundary.assembler.pending_chunks.len())
            .sum();
        match (self.stall_start, queued) {
            (None, 1..) => self.stall_start = Some(Instant::now()),
            (Some(stall_start), 0) => {
                let _ = metrics.send(ChunkingMetric::Stall(stall_start.elapsed()));
                self.stall_start = None;
            }
            _ => {}
        }

        let pending = self
            .boundaries
            .iter()
            .filter(|boundary| boundary.has_pending_message())
            .count();
        if pending != self.reported_pending_chunks {
            let _ = metrics.send(ChunkingMetric::PendingChunks(pending));
            self.reported_pending_chunks = pending;
        }
    }

    /// Frames a chunk, recursing when splitting a run hands bytes to its successor.
    fn frame_chunk(
        &mut self,
        mut new_chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        while !new_chunk.bytes.is_empty() {
            let Some(boundary_index) = self.boundary_for_offset(new_chunk.offset) else {
                // the client has sent a chunk for a boundary that has already been closed
                return Err(CommandHeader::default());
            };

            let is_intermediate_boundary = boundary_index != self.boundaries.len() - 1;
            let chunk_for_boundary = if is_intermediate_boundary && let Some(boundary_end) =
                    self.boundaries[boundary_index].end_exclusive
                // the boundary might only want a portion of the chunk
                && boundary_end < new_chunk.offset + new_chunk.bytes.len() as u64
            {
                let trimmed_chunk = Chunk {
                    offset: new_chunk.offset,
                    bytes: new_chunk
                        .bytes
                        .split_to((boundary_end - new_chunk.offset) as usize),
                    marked: new_chunk.marked,
                };
                new_chunk.offset = boundary_end;
                new_chunk.marked = false;

                trimmed_chunk
            } else {
                Chunk {
                    offset: new_chunk.offset,
                    bytes: std::mem::take(&mut new_chunk.bytes),
                    marked: new_chunk.marked,
                }
            };

            let were_messages_added = {
                let pre_size = messages.len();
                self.boundaries[boundary_index].resolve_into(chunk_for_boundary, messages)?;
                messages.len() != pre_size
            };

            // An intermediate boundary covers exactly the message it was split at, so emitting a
            // message with nothing left queued means its run is done.
            if were_messages_added
                && is_intermediate_boundary
                && self.boundaries[boundary_index]
                    .assembler
                    .pending_chunks
                    .is_empty()
            {
                self.boundaries.remove(boundary_index);
            }
            // A boundary queuing this much has stalled behind a gap, so split the message it is
            // waiting on away from the bytes piling up after it. Whether this chunk happened to
            // complete a message is beside the point - a boundary that completes nothing is the
            // one most in need of splitting.
            else if self.boundaries[boundary_index]
                .assembler
                .pending_chunks
                .len()
                >= self.split_chunk_threshold
                && let Some(header) = self.boundaries[boundary_index].assembler.command_header()
            {
                let new_boundary_start_offset =
                    self.boundaries[boundary_index].assembler.start_offset
                        + self.header_size as u64
                        + payload_size(header);
                let mut new_boundary_chunks =
                    self.boundaries[boundary_index].split_off_surplus(new_boundary_start_offset);

                // Everything queued belongs to the message this run is already waiting on, so the
                // gap is inside that message and a second run would have nothing to frame. Without
                // this the run splits again on every later chunk, stranding an empty boundary each
                // time.
                // Everything queued belongs to the message this run is already waiting on, so the
                // gap is inside that message and a second run would have nothing to frame. Without
                // this the run splits again on every later chunk, stranding an empty boundary each
                // time.
                if new_boundary_chunks.is_empty() {
                    continue;
                }

                let new_boundary = self.open_at(new_boundary_start_offset);
                self.boundaries[boundary_index].end_exclusive = Some(new_boundary_start_offset);
                self.boundaries.insert(boundary_index + 1, new_boundary);

                // `split_off_surplus` hands these back highest first; feeding them in ascending
                // order lets the contiguous run resolve as it arrives instead of queueing again.
                for chunk in new_boundary_chunks.drain(..).rev() {
                    self.frame_chunk(chunk, messages)?;
                }
            }
        }

        Ok(())
    }
}

/// An assembled command header. A header is never wider than this, so framing one never
/// allocates.
type AssembledHeader = SmallVec<[u8; COMMAND_HEADER_SIZE_V4]>;

/// The most chunks of room a stream's open message keeps in its chunk queue for the message after
/// it ([`PendingBoundary::reopen_at`]), so that a payload whose chunks fit the room kept is queued
/// without allocating, while a stream that once queued a large message keeps no more room than
/// this for the rest of its life.
#[lore_macro::test_pub]
const KEPT_QUEUE_CHUNKS: usize = 4;

/// One message's region of the stream: its header, and the payload that follows.
///
/// A region's extent is unknown until the header naming its length arrives. Until then it reaches
/// the start of the message tracked after it, and the last region, past which no message is
/// tracked, owns every byte the peer has yet to send.
struct PendingBoundary {
    header: Option<CommandHeader>,
    start_offset: u64,

    /// Where the message tracked after this one starts, at a mark, which bounds this message's
    /// region until its header is framed. `None` while no message is tracked after it. It stays
    /// when the message after it completes, so the bytes of that message, framed past, belong to
    /// no region.
    next_start: Option<u64>,

    /// This message's header bytes received so far. Bytes continuing the header land here
    /// directly, so they never enter the chunk queue and never have to be drained out of it.
    header_bytes: AssembledHeader,

    /// Non-overlapping, none starting before `header_cursor`, and only ordered by offset once
    /// `sort_chunks` has been called - arrivals are appended and leave the order stale.
    pending_chunks: Vec<Chunk>,

    /// Bytes held in `pending_chunks`. Since the chunks cannot overlap and are clipped to this
    /// message's region, this reaching the payload size proves every payload byte has arrived,
    /// with no ordering or contiguity check needed.
    pending_bytes: u64,
    chunks_sorted: bool,

    /// Lowest offset held in `pending_chunks`, or `u64::MAX` while it is empty. Cheap to keep on
    /// arrival and enough to tell whether the next byte the header needs is even here, so an
    /// unreachable header costs no sort.
    lowest_pending_offset: u64,

    /// When the chunk completing this message's header arrived, once it has and arrival times are
    /// supplied.
    header_at: Option<Instant>,

    /// Whether the boundary waits to be framed, among [`ParallelChunking::dirty`] or as its tail.
    is_dirty: bool,

    /// The chunks held behind a gap, as [`Self::stalled_chunks`] last counted them, and as
    /// [`ParallelChunking::stalled`] sums them.
    stalled: usize,
}

impl PendingBoundary {
    fn open_at(start_offset: u64, next_start: Option<u64>) -> Self {
        PendingBoundary {
            header: None,
            start_offset,
            next_start,
            header_bytes: AssembledHeader::new(),
            pending_chunks: vec![],
            pending_bytes: 0,
            chunks_sorted: true,
            lowest_pending_offset: u64::MAX,
            header_at: None,
            is_dirty: false,
            stalled: 0,
        }
    }

    /// Opens this boundary again at `start_offset`, with no message tracked after it, as
    /// [`Self::open_at`] opens one, once its message has been taken out. Keeps the room of its
    /// chunk queue, up to [`KEPT_QUEUE_CHUNKS`] chunks, so that the next message queues its first
    /// chunks without allocating.
    fn reopen_at(&mut self, start_offset: u64) {
        let mut pending_chunks = std::mem::take(&mut self.pending_chunks);
        debug_assert!(
            pending_chunks.is_empty(),
            "a message is taken out with all its chunks"
        );
        pending_chunks.clear();
        pending_chunks.shrink_to(KEPT_QUEUE_CHUNKS);
        *self = PendingBoundary {
            pending_chunks,
            ..PendingBoundary::open_at(start_offset, None)
        };
    }

    /// The offset one past this message's last byte, known once its header has been framed.
    fn end_offset_exclusive(&self, header_size: usize) -> Option<u64> {
        let header = self.header.as_ref()?;
        Some(self.start_offset + header_size as u64 + payload_size(header))
    }

    /// The offset one past the last byte of this message's region: its end once its header is
    /// framed, and until then the start of the message tracked after it, if any.
    fn region_end(&self, header_size: usize) -> Option<u64> {
        match self.header {
            Some(_) => self.end_offset_exclusive(header_size),
            None => self.next_start,
        }
    }

    /// The offset the next header byte would occupy. Once the header is whole this is where the
    /// payload starts.
    fn header_cursor(&self) -> u64 {
        self.start_offset + self.header_bytes.len() as u64
    }

    /// Takes as much of `bytes` as the header still needs, returning how much it took.
    fn absorb_header_bytes(&mut self, header_size: usize, bytes: &mut Bytes) -> usize {
        let wanted = (header_size - self.header_bytes.len()).min(bytes.len());
        self.header_bytes.extend_from_slice(&bytes.split_to(wanted));
        wanted
    }

    /// Moves header bytes already waiting in the chunk queue into the buffer, for the arrival
    /// order that queued a later part of the header before an earlier one.
    fn absorb_queued_header_bytes(&mut self, header_size: usize) {
        // Nothing held starts before the cursor, so unless the lowest offset meets it the next
        // header byte has yet to arrive and there is nothing to order.
        if self.lowest_pending_offset != self.header_cursor() {
            return;
        }
        self.sort_chunks();

        while self.header_bytes.len() < header_size {
            let cursor = self.header_cursor();
            let Some(first) = self.pending_chunks.first_mut() else {
                break;
            };
            if first.offset != cursor {
                break;
            }

            let wanted = header_size - self.header_bytes.len();
            if first.bytes.len() <= wanted {
                let chunk = self.pending_chunks.remove(0);
                self.pending_bytes -= chunk.bytes.len() as u64;
                self.header_bytes.extend_from_slice(&chunk.bytes);
            } else {
                let head = first.bytes.split_to(wanted);
                first.offset += wanted as u64;
                self.pending_bytes -= wanted as u64;
                self.header_bytes.extend_from_slice(&head);
            }
        }

        self.refresh_lowest_pending_offset();
    }

    /// Appends a chunk, leaving the offset order stale. Ordering costs a sort, and nothing needs
    /// it until the message is ready to assemble.
    fn push_chunk(&mut self, chunk: Chunk) {
        self.pending_bytes += chunk.bytes.len() as u64;
        self.lowest_pending_offset = self.lowest_pending_offset.min(chunk.offset);
        self.pending_chunks.push(chunk);
        self.chunks_sorted = false;
    }

    /// Re-reads the lowest offset from an ordered queue, after chunks have been taken out of it.
    fn refresh_lowest_pending_offset(&mut self) {
        debug_assert!(self.chunks_sorted);
        self.lowest_pending_offset = self
            .pending_chunks
            .first()
            .map_or(u64::MAX, |chunk| chunk.offset);
    }

    /// Restores the offset order the reading paths rely on. A no-op unless a chunk has arrived
    /// since the last call, so the sort is paid once per assembly rather than once per arrival.
    fn sort_chunks(&mut self) {
        if !self.chunks_sorted {
            self.pending_chunks.sort_by_key(|chunk| chunk.offset);
            self.chunks_sorted = true;
        }
    }

    /// Whether every byte of a payload of `payload_size` is held.
    fn holds_whole_payload(&self, payload_size: u64) -> bool {
        debug_assert!(
            self.pending_bytes <= payload_size,
            "chunks outran the message region"
        );
        self.pending_bytes == payload_size
    }

    /// Removes and returns the payload, which `holds_whole_payload` has shown to be complete.
    fn take_payload(&mut self, payload_size: usize) -> Bytes {
        self.sort_chunks();
        debug_assert_eq!(self.pending_bytes as usize, payload_size);
        debug_assert!(
            self.pending_chunks
                .iter()
                .scan(self.header_cursor(), |expected, chunk| {
                    let meets = chunk.offset == *expected;
                    *expected += chunk.bytes.len() as u64;
                    Some(meets)
                })
                .all(|meets| meets),
            "a complete byte count must mean contiguous chunks"
        );

        self.pending_bytes = 0;
        self.lowest_pending_offset = u64::MAX;

        // A payload delivered in one chunk is handed on as it stands, without copying it.
        if self.pending_chunks.len() == 1 {
            return self
                .pending_chunks
                .pop()
                .expect("a single chunk was just observed")
                .bytes;
        }

        let mut payload = BytesMut::with_capacity(payload_size);
        for chunk in self.pending_chunks.drain(..) {
            payload.extend_from_slice(&chunk.bytes);
        }
        payload.freeze()
    }

    /// Chunks held behind a gap, unable to be framed until an earlier byte of this message
    /// arrives. Chunks forming the contiguous run from the next byte due are not stalled.
    fn stalled_chunks(&self) -> usize {
        // Reads the order as it stands: a stale order only ever over-reports, which is the safe
        // direction for a metric and not worth a sort on the reporting path.
        let mut expected = self.header_cursor();

        let mut contiguous = 0;
        for chunk in &self.pending_chunks {
            if chunk.offset != expected {
                break;
            }
            expected += chunk.bytes.len() as u64;
            contiguous += 1;
        }

        self.pending_chunks.len() - contiguous
    }

    /// Parses the completed header buffer, dated `arrived`, and checks the message's end against
    /// the start of the message tracked after it: an end there confirms it, and an end past it,
    /// or too close before it for the header of a message between, is refused. An end before it
    /// answers the message to open at the end, reaching the next tracked start, with the bytes
    /// held past the end.
    fn frame_header(
        &mut self,
        header_size: usize,
        max_chunk_size: u32,
        arrived: Option<Instant>,
    ) -> Result<Option<OpenedMessage>, FramingRefusal> {
        debug_assert_eq!(self.header_bytes.len(), header_size);
        let header = if header_size == COMMAND_HEADER_SIZE_V4 {
            CommandHeader::from_bytes_v4(self.header_bytes.as_slice())
        } else {
            CommandHeader::from_bytes(self.header_bytes.as_slice())
        };
        // The cap bounds a payload allocation. An error header's size field is a status code, so
        // there is no payload for it to bound and a large status is not oversized.
        if !header.error && header.size_or_status > max_chunk_size {
            return Err(FramingRefusal::BadHeader(header));
        }

        lore_trace!("QUIC stream framed request header {:?}", header);

        let end = self.start_offset + header_size as u64 + payload_size(&header);
        // A message starting at `end` would end past the next tracked start as well, if the room
        // before it can't hold a header.
        if let Some(next_start) = self.next_start
            && (end > next_start || (end < next_start && next_start - end < header_size as u64))
        {
            return Err(FramingRefusal::MarkInsideMessage(next_start));
        }
        self.header = Some(header);
        self.header_at = arrived;
        if self.next_start == Some(end) {
            return Ok(None);
        }
        Ok(Some(OpenedMessage {
            start: end,
            next_start: self.next_start,
            chunks: self.split_off_surplus(end),
        }))
    }

    /// Removes every byte at or past `end_exclusive`, for the boundary that owns them.
    fn split_off_surplus(&mut self, end_exclusive: u64) -> Vec<Chunk> {
        if self.pending_chunks.is_empty() {
            return vec![];
        }
        self.sort_chunks();

        let mut surplus = vec![];

        while let Some(last) = self.pending_chunks.last_mut() {
            if last.offset >= end_exclusive {
                let chunk = self
                    .pending_chunks
                    .pop()
                    .expect("a chunk was just observed at the back");
                self.pending_bytes -= chunk.bytes.len() as u64;
                surplus.push(chunk);
                continue;
            }

            if last.offset + last.bytes.len() as u64 > end_exclusive {
                let keep = (end_exclusive - last.offset) as usize;
                let remainder = last.bytes.split_off(keep);
                self.pending_bytes -= remainder.len() as u64;
                surplus.push(Chunk {
                    offset: end_exclusive,
                    bytes: remainder,
                    marked: false,
                });
            }
            break;
        }

        self.refresh_lowest_pending_offset();

        surplus
    }
}

/// A message a framed header opens at its message's end ([`PendingBoundary::frame_header`]).
struct OpenedMessage {
    start: u64,
    /// The start of the message tracked after it, which its region reaches.
    next_start: Option<u64>,
    /// The bytes already held past the end of the framed message.
    chunks: Vec<Chunk>,
}

/// Frames the messages of a stream read without ordering, handing on each message as soon as all
/// its bytes have arrived, whatever arrived before it.
///
/// Each tracked message is a [`PendingBoundary`]. A message is tracked from where it starts: the
/// stream's first byte, the end of a message whose header has been framed, or a mark, where the
/// peer sent the first byte of a message at the start of a marked stream frame
/// ([`Chunk::marked`]). A mark lets the messages after a lost header be framed before that header
/// arrives: the bytes past the mark leave the region of the message before it for the message the
/// mark starts.
///
/// A mark is checked against the framing the headers give. A mark that can't begin a message, and
/// a header naming an end past the next tracked start or too close before it for a header, are
/// refused with [`FramingRefusal::MarkInsideMessage`], on the chunk that carries the mark or the
/// header. A mark at the start of a message already tracked changes nothing.
pub struct ParallelChunking {
    header_size: usize,
    max_chunk_size: u32,

    metrics: Option<Sender<ChunkingMetric>>,
    reported_pending_chunks: usize,
    stall_start: Instant,

    /// When the chunk being resolved arrived, if the caller supplied it.
    arrived: Option<Instant>,

    /// The messages tracked before `tail`, by start offset, each region ending where the next
    /// begins, or before it where the message between them has completed. A map, so that a mark
    /// opening a message at any offset moves none of the others.
    tracked: BTreeMap<u64, PendingBoundary>,

    /// The last message tracked, whose region reaches every byte the peer has yet to send, or,
    /// once its header is framed, its end, past which a byte arriving early retires it into
    /// `tracked` behind a new tail. A stream arriving in order is framed in the tail alone.
    tail: PendingBoundary,

    /// The starts of the messages in `tracked` that took or gave up bytes since they were last
    /// framed, to be framed lowest first: framing one header hands the bytes past its message end
    /// to the message after it, which then needs its own turn. Kept from chunk to chunk, so that
    /// it costs no allocation, and so that a chunk frames only the messages it touched. The tail
    /// carries its own [`PendingBoundary::is_dirty`].
    dirty: BinaryHeap<Reverse<u64>>,

    /// The chunks held behind a gap in every message, the sum of [`PendingBoundary::stalled`],
    /// kept while metrics are reported.
    stalled: usize,

    /// Bytes taken from chunks and not yet handed on in a message, and the chunks in the queues
    /// of every message, with one more for each message in `tracked`.
    held: Held,
}

/// Which message tracked by a [`ParallelChunking`] owns an offset.
#[derive(Clone, Copy)]
enum Owner {
    /// The message in [`ParallelChunking::tracked`] starting at this offset.
    Tracked(u64),
    /// [`ParallelChunking::tail`].
    Tail,
}

impl ParallelChunking {
    pub fn new(
        header_size: usize,
        max_chunk_size: usize,
        metrics: Option<Sender<ChunkingMetric>>,
    ) -> Self {
        debug_assert!(header_size <= COMMAND_HEADER_SIZE_V4);

        ParallelChunking {
            header_size,
            max_chunk_size: max_chunk_size as u32,
            metrics,
            reported_pending_chunks: 0,
            stall_start: Instant::now(),
            arrived: None,
            tracked: BTreeMap::new(),
            tail: PendingBoundary::open_at(0, None),
            dirty: BinaryHeap::new(),
            stalled: 0,
            held: Held::default(),
        }
    }

    /// What is held, not yet framed into messages.
    pub fn held(&self) -> Held {
        self.held
    }

    /// How many messages are tracked, the tail included.
    #[cfg(feature = "test-util")]
    pub fn tracked_messages(&self) -> usize {
        self.tracked.len() + 1
    }

    /// Whether the tail waits to be framed.
    #[cfg(feature = "test-util")]
    pub fn tail_is_queued(&self) -> bool {
        self.tail.is_dirty
    }

    /// How many chunks the tail's queue can hold without allocating.
    #[cfg(feature = "test-util")]
    pub fn tail_queue_room(&self) -> usize {
        self.tail.pending_chunks.capacity()
    }

    /// Frames whatever messages the chunk completes, appending them to `messages`.
    ///
    /// The buffer belongs to the caller so a stream can keep one across its read loop.
    pub fn resolve_into(
        &mut self,
        new_chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), FramingRefusal> {
        self.resolve_arrived_into(new_chunk, None, messages)
    }

    /// Frames whatever messages the chunk completes, appending them to `messages`, and dates each
    /// header the chunk completes from `arrived`, when the chunk arrived.
    pub fn resolve_arrived_into(
        &mut self,
        new_chunk: Chunk,
        arrived: Option<Instant>,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), FramingRefusal> {
        self.arrived = arrived;
        if new_chunk.marked && !new_chunk.bytes.is_empty() {
            self.track_mark(new_chunk.offset)?;
        }
        self.distribute_chunk(new_chunk, messages)?;

        loop {
            if let Some(Reverse(start)) = self.dirty.pop() {
                self.frame_tracked(start, messages)?;
            } else if self.tail.is_dirty {
                self.frame_tail(messages)?;
            } else {
                break;
            }
        }

        self.report_metrics();

        Ok(())
    }

    /// As [`Self::resolve_into`], returning [`ChunkRefusal::HeldOverCap`] when what is held once
    /// the chunk is taken exceeds `held_cap`.
    ///
    /// The cap is checked after the chunk is framed, so what is framed into messages never counts
    /// against it, and a message received in part counts while it is held. A refused chunk is
    /// taken all the same, messages it completes are appended whether or not it is refused, and
    /// the assembler stays consistent: a caller may resume with a higher cap.
    pub fn resolve_capped_into(
        &mut self,
        new_chunk: Chunk,
        held_cap: Held,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), ChunkRefusal> {
        self.resolve_into(new_chunk, messages)
            .map_err(ChunkRefusal::Framing)?;
        if self.held.exceeds(held_cap) {
            return Err(ChunkRefusal::HeldOverCap(self.held));
        }
        Ok(())
    }

    /// Starts tracking a message at `mark`, unless one is tracked there already, moving the bytes
    /// held past the mark from the region that holds them to the new message.
    ///
    /// Refuses a mark inside a message whose header has been read, or inside the header of the
    /// message whose region holds it, which ends past the mark whatever its header says, or too
    /// close before the next tracked start for the header of the message it would start.
    fn track_mark(&mut self, mark: u64) -> Result<(), FramingRefusal> {
        let header_size = self.header_size;
        let Some(owner) = self.owner_of(mark) else {
            // Framed past already. The bytes are refused as `distribute_chunk` refuses them.
            return Ok(());
        };
        let Some(boundary) = self.boundary(owner) else {
            return Ok(());
        };
        let start = boundary.start_offset;
        if start == mark {
            return Ok(());
        }
        if boundary.header.is_some()
            || mark < start + header_size as u64
            || boundary
                .next_start
                .is_some_and(|next_start| next_start - mark < header_size as u64)
        {
            return Err(FramingRefusal::MarkInsideMessage(mark));
        }

        let next_start = boundary.next_start.replace(mark);
        let queued = boundary.pending_chunks.len();
        let surplus = boundary.split_off_surplus(mark);
        self.held.chunks += (boundary.pending_chunks.len() + surplus.len() - queued) as u64;
        self.mark_dirty(owner);

        let opened = OpenedMessage {
            start: mark,
            next_start,
            chunks: surplus,
        };
        match owner {
            Owner::Tracked(_) => self.track(opened),
            Owner::Tail => self.retire_tail(opened),
        }
        Ok(())
    }

    /// Hands a chunk's bytes to the messages that own them, splitting it where it crosses the
    /// end of a region, and appends to `messages` each message it completes in the tail.
    #[lore_macro::test_pub]
    fn distribute_chunk(
        &mut self,
        mut new_chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), FramingRefusal> {
        let header_size = self.header_size;
        self.held.bytes += new_chunk.bytes.len() as u64;

        while !new_chunk.bytes.is_empty() {
            let Some(owner) = self.owner_of(new_chunk.offset) else {
                // Bytes at an offset every message has already framed past. A conforming stream
                // never re-delivers consumed bytes, so the peer is fabricating offsets and nothing
                // further can be framed. There is no header to name, but the caller has to tear
                // the stream down rather than loop.
                return Err(FramingRefusal::BadHeader(CommandHeader::default()));
            };
            self.mark_dirty(owner);
            let (max_chunk_size, arrived) = (self.max_chunk_size, self.arrived);
            let Some(boundary) = self.boundary(owner) else {
                return Err(FramingRefusal::BadHeader(CommandHeader::default()));
            };

            // Bytes continuing this message's header go straight into its buffer, never entering
            // the chunk queue. A region is never shorter than a header (`track_mark` and
            // `frame_header` refuse one), so the header taken here never runs into the next
            // region.
            let mut opened = None;
            let mut added_chunks = 0;
            if boundary.header.is_none() && boundary.header_cursor() == new_chunk.offset {
                let taken = boundary.absorb_header_bytes(header_size, &mut new_chunk.bytes);
                new_chunk.offset += taken as u64;
                if boundary.header_bytes.len() < header_size {
                    continue;
                }
                let queued = boundary.pending_chunks.len();
                opened = boundary.frame_header(header_size, max_chunk_size, arrived)?;
                let surplus = opened.as_ref().map_or(0, |opened| opened.chunks.len());
                added_chunks += boundary.pending_chunks.len() + surplus;
                added_chunks -= queued;
            }

            let chunk_end = new_chunk.offset + new_chunk.bytes.len() as u64;
            let head_end = boundary
                .region_end(header_size)
                .map_or(chunk_end, |end| end.min(chunk_end));
            // The head is empty where no byte of the chunk is left, or where the header framed
            // above names no payload and so ends its message at the offset.
            if head_end > new_chunk.offset {
                let head = new_chunk
                    .bytes
                    .split_to((head_end - new_chunk.offset) as usize);
                boundary.push_chunk(Chunk {
                    offset: new_chunk.offset,
                    bytes: head,
                    marked: false,
                });
                added_chunks += 1;
                new_chunk.offset = head_end;
            }
            self.held.chunks += added_chunks as u64;

            self.open(owner, opened);
            if matches!(owner, Owner::Tail) {
                self.complete_tail(messages);
            }
        }

        Ok(())
    }

    /// The message owning `offset`: the last one starting at or before it, if its region reaches
    /// past it. `None` for an offset already framed past. An offset past the end of a framed tail
    /// retires the tail into [`Self::tracked`] first, behind a new tail at its end.
    fn owner_of(&mut self, offset: u64) -> Option<Owner> {
        if offset >= self.tail.start_offset {
            if let Some(end) = self.tail.end_offset_exclusive(self.header_size)
                && offset >= end
            {
                self.retire_tail(OpenedMessage {
                    start: end,
                    next_start: None,
                    chunks: Vec::new(),
                });
            }
            return Some(Owner::Tail);
        }
        let (&start, boundary) = self.tracked.range(..=offset).next_back()?;
        boundary
            .region_end(self.header_size)
            .is_none_or(|end| end > offset)
            .then_some(Owner::Tracked(start))
    }

    /// The message `owner` names, if it is still tracked.
    fn boundary(&mut self, owner: Owner) -> Option<&mut PendingBoundary> {
        match owner {
            Owner::Tracked(start) => self.tracked.get_mut(&start),
            Owner::Tail => Some(&mut self.tail),
        }
    }

    /// Queues the message `owner` names to be framed, unless it is queued already.
    fn mark_dirty(&mut self, owner: Owner) {
        match owner {
            Owner::Tracked(start) => {
                if let Some(boundary) = self.tracked.get_mut(&start)
                    && !boundary.is_dirty
                {
                    boundary.is_dirty = true;
                    self.dirty.push(Reverse(start));
                }
            }
            Owner::Tail => self.tail.is_dirty = true,
        }
    }

    /// Frames the message in [`Self::tracked`] at `start` as far as its queued bytes allow, and
    /// takes it out once all its bytes have arrived.
    fn frame_tracked(
        &mut self,
        start: u64,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), FramingRefusal> {
        if !self.frame_queued_header(Owner::Tracked(start))? {
            return Ok(());
        }
        let Entry::Occupied(mut entry) = self.tracked.entry(start) else {
            return Ok(());
        };
        let boundary = entry.get_mut();
        match take_message(boundary, self.header_size, &mut self.held) {
            Some(message) => {
                let boundary = entry.remove();
                self.held.chunks -= 1;
                self.stalled -= boundary.stalled;
                messages.push(message);
            }
            None => recount_stalled(&mut self.stalled, boundary, self.metrics.is_some()),
        }
        Ok(())
    }

    /// Frames the tail as far as its queued bytes allow, and takes its message out once all its
    /// bytes have arrived.
    fn frame_tail(&mut self, messages: &mut Vec<QuicMessage>) -> Result<(), FramingRefusal> {
        if self.frame_queued_header(Owner::Tail)? {
            self.complete_tail(messages);
        }
        Ok(())
    }

    /// Takes the message `owner` names off the queue to be framed, and frames its header once its
    /// queued header bytes complete it. Returns whether its header is framed: `false` while it is
    /// short of bytes, and for a message no longer tracked.
    fn frame_queued_header(&mut self, owner: Owner) -> Result<bool, FramingRefusal> {
        let header_size = self.header_size;
        let Some(boundary) = (match owner {
            Owner::Tracked(start) => self.tracked.get_mut(&start),
            Owner::Tail => Some(&mut self.tail),
        }) else {
            return Ok(false);
        };
        boundary.is_dirty = false;
        if boundary.header.is_some() {
            return Ok(true);
        }
        let queued = boundary.pending_chunks.len();
        boundary.absorb_queued_header_bytes(header_size);
        self.held.chunks -= (queued - boundary.pending_chunks.len()) as u64;
        if boundary.header_bytes.len() < header_size {
            recount_stalled(&mut self.stalled, boundary, self.metrics.is_some());
            return Ok(false);
        }
        self.frame_header(owner)?;
        Ok(true)
    }

    /// Frames the completed header of the message `owner` names, as
    /// [`PendingBoundary::frame_header`] does, and starts tracking the message it opens.
    fn frame_header(&mut self, owner: Owner) -> Result<(), FramingRefusal> {
        let (header_size, max_chunk_size, arrived) =
            (self.header_size, self.max_chunk_size, self.arrived);
        let Some(boundary) = self.boundary(owner) else {
            return Ok(());
        };
        let queued = boundary.pending_chunks.len();
        let opened = boundary.frame_header(header_size, max_chunk_size, arrived)?;
        let surplus = opened.as_ref().map_or(0, |opened| opened.chunks.len());
        let added = boundary.pending_chunks.len() + surplus - queued;
        self.held.chunks += added as u64;
        self.open(owner, opened);
        Ok(())
    }

    /// Starts tracking `opened`, the message a framed header of the message `owner` names opens
    /// at its end. A framed tail opens none until a byte past its end arrives, unless it holds
    /// bytes past its end already.
    fn open(&mut self, owner: Owner, opened: Option<OpenedMessage>) {
        let Some(opened) = opened else {
            return;
        };
        match owner {
            Owner::Tracked(_) => self.track(opened),
            Owner::Tail if !opened.chunks.is_empty() => self.retire_tail(opened),
            Owner::Tail => {}
        }
    }

    /// Takes the tail's message out once all its bytes have arrived, and reopens the tail at its
    /// end for the message after it.
    ///
    /// A tail whose header is framed is taken off the queue to be framed, since framing it again
    /// finds nothing more to do. A tail whose header isn't framed stays queued, for
    /// [`Self::frame_tail`] to frame its header from its queued bytes and recount the chunks it
    /// holds behind a gap.
    fn complete_tail(&mut self, messages: &mut Vec<QuicMessage>) {
        if self.tail.header.is_none() {
            return;
        }
        self.tail.is_dirty = false;
        let Some(message) = take_message(&mut self.tail, self.header_size, &mut self.held) else {
            recount_stalled(&mut self.stalled, &mut self.tail, self.metrics.is_some());
            return;
        };
        let end = self
            .tail
            .end_offset_exclusive(self.header_size)
            .unwrap_or(self.tail.start_offset);
        self.stalled -= self.tail.stalled;
        self.tail.reopen_at(end);
        messages.push(message);
    }

    /// Moves the tail into [`Self::tracked`], counted as a held chunk and queued to be framed,
    /// since the bytes that framed its header may complete it, and makes `opened` the new tail.
    fn retire_tail(&mut self, opened: OpenedMessage) {
        let mut tail = std::mem::replace(&mut self.tail, opened_boundary(opened));
        let start = tail.start_offset;
        tail.is_dirty = true;
        self.tracked.insert(start, tail);
        self.held.chunks += 1;
        self.dirty.push(Reverse(start));
    }

    /// Starts tracking `opened` in [`Self::tracked`], counted as a held chunk, so that the cap on
    /// held chunks bounds the messages tracked.
    fn track(&mut self, opened: OpenedMessage) {
        let start = opened.start;
        let boundary = opened_boundary(opened);
        let dirty = boundary.is_dirty;
        self.tracked.insert(start, boundary);
        self.held.chunks += 1;
        if dirty {
            self.dirty.push(Reverse(start));
        }
    }

    /// Reports the chunks held behind a gap, matching what the serial assembler queues: bytes
    /// arriving in order are consumed as they land and are never counted, however many chunks a
    /// message is split across.
    fn report_metrics(&mut self) {
        let Some(metrics) = self.metrics.as_ref() else {
            return;
        };

        let pending = self.stalled;
        if pending == self.reported_pending_chunks {
            return;
        }

        if self.reported_pending_chunks == 0 {
            self.stall_start = Instant::now();
        } else if pending == 0 {
            let _ = metrics.send(ChunkingMetric::Stall(self.stall_start.elapsed()));
        }

        let _ = metrics.send(ChunkingMetric::PendingChunks(pending));
        self.reported_pending_chunks = pending;
    }
}

/// The message `opened` describes, holding its chunks, and queued to be framed where it holds any.
fn opened_boundary(opened: OpenedMessage) -> PendingBoundary {
    let OpenedMessage {
        start,
        next_start,
        chunks,
    } = opened;
    let mut boundary = PendingBoundary::open_at(start, next_start);
    boundary.is_dirty = !chunks.is_empty();
    for chunk in chunks {
        boundary.push_chunk(chunk);
    }
    boundary
}

/// Takes the message out of `boundary`, whose header is framed, once all its bytes have arrived,
/// taking its bytes and chunks off `held`, or answers `None` while any are still missing.
fn take_message(
    boundary: &mut PendingBoundary,
    header_size: usize,
    held: &mut Held,
) -> Option<QuicMessage> {
    let header = boundary.header?;
    let payload_size = payload_size(&header);
    if !boundary.holds_whole_payload(payload_size) {
        return None;
    }
    held.bytes -= header_size as u64 + payload_size;
    held.chunks -= boundary.pending_chunks.len() as u64;
    let payload = (payload_size > 0).then(|| boundary.take_payload(payload_size as usize));

    lore_trace!("QUIC stream framed {} bytes of payload", payload_size);

    Some(QuicMessage {
        header,
        payload,
        header_at: boundary.header_at,
    })
}

/// Recounts the chunks `boundary` holds behind a gap into `stalled`, the sum over every boundary,
/// where metrics are reported.
fn recount_stalled(stalled: &mut usize, boundary: &mut PendingBoundary, reported: bool) {
    if !reported {
        return;
    }
    let count = boundary.stalled_chunks();
    *stalled = *stalled - boundary.stalled + count;
    boundary.stalled = count;
}

/// An error header's size field carries a status code rather than a length, so no payload
/// follows it on the wire.
fn payload_size(header: &CommandHeader) -> u64 {
    if header.error {
        0
    } else {
        header.size_or_status as u64
    }
}
