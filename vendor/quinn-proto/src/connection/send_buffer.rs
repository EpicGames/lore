use std::{collections::VecDeque, ops::Range};

use bytes::{Buf, Bytes};

use crate::{VarInt, range_set::RangeSet};

/// The message starts a send buffer keeps room for once its record shrinks after a burst
///
/// LORE: not upstream, see `SendBuffer::message_starts`.
const MESSAGE_STARTS_KEPT: usize = 64;

/// Buffer of outgoing retransmittable stream data
#[derive(Default, Debug)]
pub(super) struct SendBuffer {
    /// Data queued by the application but not yet acknowledged. May or may not have been sent.
    unacked_segments: VecDeque<Bytes>,
    /// Total size of `unacked_segments`
    unacked_len: usize,
    /// Acknowledged bytes removed from the first segment's view but still held by its allocation
    front_trimmed: usize,
    /// The first offset that hasn't been written by the application, i.e. the offset past the end of `unacked`
    offset: u64,
    /// The first offset that hasn't been sent
    ///
    /// Always lies in (offset - unacked.len())..offset
    unsent: u64,
    /// Acknowledged ranges which couldn't be discarded yet as they don't include the earliest
    /// offset in `unacked`
    // TODO: Recover storage from these by compacting (#700)
    acks: RangeSet,
    /// Previously transmitted ranges deemed lost
    retransmits: RangeSet,
    /// The offset of each message start not yet acknowledged, ascending, as the application
    /// recorded them with [`Self::record_message_start`]. A frame that begins at one is marked, and
    /// a frame that begins between two ends at the next.
    ///
    /// LORE: not upstream. Re-apply this, its methods and their callers in `poll_transmit`, `ack`
    /// and `StreamsState::write_stream_frames` when re-vendoring.
    message_starts: VecDeque<u64>,
}

impl SendBuffer {
    /// Construct an empty buffer at the initial offset
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Append application data to the end of the stream
    pub(super) fn write(&mut self, data: Bytes) {
        self.unacked_len += data.len();
        self.offset += data.len() as u64;
        self.unacked_segments.push_back(data);
    }

    /// Discard a range of acknowledged stream data
    pub(super) fn ack(&mut self, mut range: Range<u64>) {
        // Clamp the range to data which is still tracked
        let base_offset = self.offset - self.unacked_len as u64;
        range.start = base_offset.max(range.start);
        range.end = base_offset.max(range.end);

        self.acks.insert(range);

        while self.acks.min() == Some(self.offset - self.unacked_len as u64) {
            let prefix = self.acks.pop_min().unwrap();
            let mut to_advance = (prefix.end - prefix.start) as usize;

            self.unacked_len -= to_advance;
            while to_advance > 0 {
                let front = self
                    .unacked_segments
                    .front_mut()
                    .expect("Expected buffered data");

                if front.len() <= to_advance {
                    to_advance -= front.len();
                    self.unacked_segments.pop_front();
                    self.front_trimmed = 0;

                    if self.unacked_segments.len() * 4 < self.unacked_segments.capacity() {
                        self.unacked_segments.shrink_to_fit();
                    }
                } else {
                    front.advance(to_advance);
                    self.front_trimmed += to_advance;
                    to_advance = 0;
                }
            }
        }

        // LORE: not upstream.
        self.forget_acked_message_starts();
    }

    /// Records that the next byte written begins a message, so that the frame that begins with it
    /// is marked. Costs no allocation once the record has grown to the messages in flight. The
    /// caller writes at least one byte before recording again.
    ///
    /// LORE: not upstream.
    pub(super) fn record_message_start(&mut self) {
        self.message_starts.push_back(self.offset);
    }

    /// Drops the message starts every byte before which, and the byte itself, is acknowledged.
    /// Gives back the room of a record that grew past twice [`MESSAGE_STARTS_KEPT`] in a burst
    /// once it shrinks to a quarter of it, keeping room for at least `MESSAGE_STARTS_KEPT`, so a
    /// stream that keeps fewer messages in flight records them without allocating.
    ///
    /// LORE: not upstream.
    fn forget_acked_message_starts(&mut self) {
        let base_offset = self.offset - self.unacked_len as u64;
        let acked = self
            .message_starts
            .partition_point(|&start| start < base_offset);
        if acked == 0 {
            return;
        }
        self.message_starts.drain(..acked);
        let capacity = self.message_starts.capacity();
        if capacity > 2 * MESSAGE_STARTS_KEPT && self.message_starts.len() * 4 < capacity {
            self.message_starts
                .shrink_to(MESSAGE_STARTS_KEPT.max(2 * self.message_starts.len()));
        }
    }

    /// Whether the frame the next [`Self::poll_transmit`] describes begins a message, and so is
    /// marked. A marked frame's type takes one byte more, which the caller takes off the room it
    /// passes to `poll_transmit`.
    ///
    /// LORE: not upstream.
    pub(super) fn next_frame_marked(&self) -> bool {
        let start = match self.retransmits.min() {
            Some(start) => start,
            None if self.unsent != self.offset => self.unsent,
            None => return false,
        };
        self.message_starts.binary_search(&start).is_ok()
    }

    /// The offset a frame that begins at `start` ends at the latest: the next message start, where
    /// `start` lies inside a message, so that the next frame can be marked. A frame that begins
    /// at a message start carries on past the later ones, which the receiver finds from the
    /// headers.
    ///
    /// LORE: not upstream.
    fn frame_end_limit(&self, start: u64) -> u64 {
        let next = self
            .message_starts
            .partition_point(|&message_start| message_start < start);
        match self.message_starts.get(next) {
            Some(&message_start) if message_start == start => u64::MAX,
            Some(&message_start) => message_start,
            None => u64::MAX,
        }
    }

    /// Compute the next range to transmit on this stream and update state to account for that
    /// transmission.
    ///
    /// `max_len` here includes the space which is available to transmit the
    /// offset and length of the data to send. The caller has to guarantee that
    /// there is at least enough space available to write maximum-sized metadata
    /// (8 byte offset + 8 byte length).
    ///
    /// The method returns a tuple:
    /// - The first return value indicates the range of data to send
    /// - The second return value indicates whether the length needs to be encoded
    ///   in the STREAM frames metadata (`true`), or whether it can be omitted
    ///   since the selected range will fill the whole packet.
    ///
    /// LORE: a range that begins inside a message ends at the next message start
    /// ([`Self::frame_end_limit`]). Without message starts, the range is upstream's.
    pub(super) fn poll_transmit(&mut self, mut max_len: usize) -> (Range<u64>, bool) {
        debug_assert!(max_len >= 8 + 8);
        let mut encode_length = false;

        if let Some(range) = self.retransmits.pop_min() {
            // Retransmit sent data

            // When the offset is known, we know how many bytes are required to encode it.
            // Offset 0 requires no space
            if range.start != 0 {
                max_len -= VarInt::size(unsafe { VarInt::from_u64_unchecked(range.start) });
            }
            // LORE: `frame_end` where upstream read `range.end`.
            let frame_end = range.end.min(self.frame_end_limit(range.start));
            if frame_end - range.start < max_len as u64 {
                encode_length = true;
                max_len -= 8;
            }

            let end = frame_end.min((max_len as u64).saturating_add(range.start));
            if end != range.end {
                self.retransmits.insert(end..range.end);
            }
            return (range.start..end, encode_length);
        }

        // Transmit new data

        // When the offset is known, we know how many bytes are required to encode it.
        // Offset 0 requires no space
        if self.unsent != 0 {
            max_len -= VarInt::size(unsafe { VarInt::from_u64_unchecked(self.unsent) });
        }
        // LORE: `frame_end` where upstream read `self.offset`.
        let frame_end = self.offset.min(self.frame_end_limit(self.unsent));
        if frame_end - self.unsent < max_len as u64 {
            encode_length = true;
            max_len -= 8;
        }

        let end = frame_end.min((max_len as u64).saturating_add(self.unsent));
        let result = self.unsent..end;
        self.unsent = end;
        (result, encode_length)
    }

    /// Returns data which is associated with a range
    ///
    /// This function can return a subset of the range, if the data is stored
    /// in noncontiguous fashion in the send buffer. In this case callers
    /// should call the function again with an incremented start offset to
    /// retrieve more data.
    pub(super) fn get(&self, offsets: Range<u64>) -> &[u8] {
        let base_offset = self.offset - self.unacked_len as u64;

        let mut segment_offset = base_offset;
        for segment in self.unacked_segments.iter() {
            if offsets.start >= segment_offset
                && offsets.start < segment_offset + segment.len() as u64
            {
                let start = (offsets.start - segment_offset) as usize;
                let end = (offsets.end - segment_offset) as usize;

                return &segment[start..end.min(segment.len())];
            }
            segment_offset += segment.len() as u64;
        }

        &[]
    }

    /// Release abandoned data while preserving the final offset for RESET_STREAM
    pub(super) fn discard(&mut self) {
        *self = Self {
            offset: self.offset,
            unsent: self.offset,
            ..Self::default()
        };
    }

    /// Queue a range of sent but unacknowledged data to be retransmitted
    pub(super) fn retransmit(&mut self, range: Range<u64>) {
        debug_assert!(range.end <= self.unsent, "unsent data can't be lost");
        self.retransmits.insert(range);
    }

    pub(super) fn retransmit_all_for_0rtt(&mut self) {
        debug_assert_eq!(self.offset, self.unacked_len as u64);
        self.unsent = 0;
    }

    /// First stream offset unwritten by the application, i.e. the offset that the next write will
    /// begin at
    pub(super) fn offset(&self) -> u64 {
        self.offset
    }

    /// Whether all sent data has been acknowledged
    pub(super) fn is_fully_acked(&self) -> bool {
        self.unacked_len == 0
    }

    /// Whether there's data to send
    ///
    /// There may be sent unacknowledged data even when this is false.
    pub(super) fn has_unsent_data(&self) -> bool {
        self.unsent != self.offset || !self.retransmits.is_empty()
    }

    /// Bytes still retained from application writes, including acknowledged data
    pub(super) fn buffered(&self) -> u64 {
        (self.unacked_len + self.front_trimmed) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_with_length() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        buf.write(MSG.into());
        // 0 byte offset => 19 bytes left => 13 byte data isn't enough
        // with 8 bytes reserved for length 11 payload bytes will fit
        assert_eq!(buf.poll_transmit(19), (0..11, true));
        assert_eq!(
            buf.poll_transmit(MSG.len() + 16 - 11),
            (11..MSG.len() as u64, true)
        );
        assert_eq!(
            buf.poll_transmit(58),
            (MSG.len() as u64..MSG.len() as u64, true)
        );
    }

    #[test]
    fn fragment_without_length() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world with some extra data!";
        buf.write(MSG.into());
        // 0 byte offset => 19 bytes left => can be filled by 34 bytes payload
        assert_eq!(buf.poll_transmit(19), (0..19, false));
        assert_eq!(
            buf.poll_transmit(MSG.len() - 19 + 1),
            (19..MSG.len() as u64, false)
        );
        assert_eq!(
            buf.poll_transmit(58),
            (MSG.len() as u64..MSG.len() as u64, true)
        );
    }

    #[test]
    fn reserves_encoded_offset() {
        let mut buf = SendBuffer::new();

        // Pretend we have more than 1 GB of data in the buffer
        let chunk: Bytes = Bytes::from_static(&[0; 1024 * 1024]);
        for _ in 0..1025 {
            buf.write(chunk.clone());
        }

        const SIZE1: u64 = 64;
        const SIZE2: u64 = 16 * 1024;
        const SIZE3: u64 = 1024 * 1024 * 1024;

        // Offset 0 requires no space
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        buf.retransmit(0..16);
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        let mut transmitted = 16u64;

        // Offset 16 requires 1 byte
        assert_eq!(
            buf.poll_transmit((SIZE1 - transmitted + 1) as usize),
            (transmitted..SIZE1, false)
        );
        buf.retransmit(transmitted..SIZE1);
        assert_eq!(
            buf.poll_transmit((SIZE1 - transmitted + 1) as usize),
            (transmitted..SIZE1, false)
        );
        transmitted = SIZE1;

        // Offset 64 requires 2 bytes
        assert_eq!(
            buf.poll_transmit((SIZE2 - transmitted + 2) as usize),
            (transmitted..SIZE2, false)
        );
        buf.retransmit(transmitted..SIZE2);
        assert_eq!(
            buf.poll_transmit((SIZE2 - transmitted + 2) as usize),
            (transmitted..SIZE2, false)
        );
        transmitted = SIZE2;

        // Offset 16384 requires requires 4 bytes
        assert_eq!(
            buf.poll_transmit((SIZE3 - transmitted + 4) as usize),
            (transmitted..SIZE3, false)
        );
        buf.retransmit(transmitted..SIZE3);
        assert_eq!(
            buf.poll_transmit((SIZE3 - transmitted + 4) as usize),
            (transmitted..SIZE3, false)
        );
        transmitted = SIZE3;

        // Offset 1GB requires 8 bytes
        assert_eq!(
            buf.poll_transmit(chunk.len() + 8),
            (transmitted..transmitted + chunk.len() as u64, false)
        );
        buf.retransmit(transmitted..transmitted + chunk.len() as u64);
        assert_eq!(
            buf.poll_transmit(chunk.len() + 8),
            (transmitted..transmitted + chunk.len() as u64, false)
        );
    }

    #[test]
    fn multiple_segments() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        const MSG_LEN: u64 = MSG.len() as u64;

        const SEG1: &[u8] = b"He";
        buf.write(SEG1.into());
        const SEG2: &[u8] = b"llo,";
        buf.write(SEG2.into());
        const SEG3: &[u8] = b" w";
        buf.write(SEG3.into());
        const SEG4: &[u8] = b"o";
        buf.write(SEG4.into());
        const SEG5: &[u8] = b"rld!";
        buf.write(SEG5.into());

        assert_eq!(aggregate_unacked(&buf), MSG);

        assert_eq!(buf.poll_transmit(16), (0..8, true));
        assert_eq!(buf.get(0..5), SEG1);
        assert_eq!(buf.get(2..8), SEG2);
        assert_eq!(buf.get(6..8), SEG3);

        assert_eq!(buf.poll_transmit(16), (8..MSG_LEN, true));
        assert_eq!(buf.get(8..MSG_LEN), SEG4);
        assert_eq!(buf.get(9..MSG_LEN), SEG5);

        assert_eq!(buf.poll_transmit(42), (MSG_LEN..MSG_LEN, true));

        // Now drain the segments
        buf.ack(0..1);
        assert_eq!(aggregate_unacked(&buf), &MSG[1..]);
        buf.ack(0..3);
        assert_eq!(aggregate_unacked(&buf), &MSG[3..]);
        buf.ack(3..5);
        assert_eq!(aggregate_unacked(&buf), &MSG[5..]);
        buf.ack(7..9);
        assert_eq!(aggregate_unacked(&buf), &MSG[5..]);
        buf.ack(4..7);
        assert_eq!(aggregate_unacked(&buf), &MSG[9..]);
        buf.ack(0..MSG_LEN);
        assert_eq!(aggregate_unacked(&buf), &[] as &[u8]);
    }

    #[test]
    fn retransmit() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world with extra data!";
        buf.write(MSG.into());
        // Transmit two frames
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (16..23, true));
        // Lose the first, but not the second
        buf.retransmit(0..16);
        // Ensure we only retransmit the lost frame, then continue sending fresh data
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (23..MSG.len() as u64, true));
        // Lose the second frame
        buf.retransmit(16..23);
        assert_eq!(buf.poll_transmit(16), (16..23, true));
    }

    #[test]
    fn ack() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        buf.write(MSG.into());
        assert_eq!(buf.poll_transmit(16), (0..8, true));
        buf.ack(0..8);
        assert_eq!(aggregate_unacked(&buf), &MSG[8..]);
    }

    #[test]
    fn reordered_ack() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world with extra data!";
        buf.write(MSG.into());
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (16..23, true));
        buf.ack(16..23);
        assert_eq!(aggregate_unacked(&buf), MSG);
        buf.ack(0..16);
        assert_eq!(aggregate_unacked(&buf), &MSG[23..]);
        assert!(buf.acks.is_empty());
    }

    /// Writes messages of `sizes` bytes, recording each one's start. LORE: not upstream.
    fn write_messages(buf: &mut SendBuffer, sizes: &[usize]) {
        for &size in sizes {
            buf.record_message_start();
            buf.write(Bytes::from(vec![0xa5; size]));
        }
    }

    // LORE: not upstream, the tests of message starts down to `aggregate_unacked`.

    #[test]
    fn without_message_starts_no_frame_is_marked_or_cut() {
        let mut buf = SendBuffer::new();
        buf.write(Bytes::from_static(&[0; 40]));
        assert!(!buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (0..40, true));
        buf.retransmit(0..40);
        assert!(!buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (0..40, true));
    }

    #[test]
    fn a_frame_beginning_at_a_message_start_is_marked_and_carries_on_past_later_ones() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[20, 20]);
        assert!(buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (0..40, true));
        assert!(!buf.next_frame_marked());
    }

    #[test]
    fn a_frame_beginning_inside_a_message_ends_at_the_next_message_start() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[20, 20]);
        assert!(buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert!(!buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (16..20, true));
        assert!(buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (20..40, true));
    }

    #[test]
    fn a_lost_marked_frame_is_retransmitted_marked() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[20, 20]);
        assert_eq!(buf.poll_transmit(100), (0..40, true));
        buf.retransmit(0..40);
        assert!(buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (0..40, true));
    }

    #[test]
    fn a_retransmitted_range_beginning_inside_a_message_is_cut_at_the_next_message_start() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[20, 20]);
        assert_eq!(buf.poll_transmit(100), (0..40, true));
        buf.retransmit(0..40);
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert!(!buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (16..20, true));
        assert!(buf.next_frame_marked());
        assert_eq!(buf.poll_transmit(100), (20..40, true));
    }

    #[test]
    fn an_acknowledged_message_start_is_forgotten() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[20, 20]);
        assert_eq!(buf.poll_transmit(100), (0..40, true));
        buf.ack(20..40);
        assert_eq!(buf.message_starts, [0, 20]);
        buf.ack(0..20);
        assert!(buf.message_starts.is_empty());
    }

    #[test]
    fn recording_reuses_its_room_once_messages_are_acknowledged() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[10; MESSAGE_STARTS_KEPT]);
        let capacity = buf.message_starts.capacity();
        let mut acked = 0;
        for _ in 0..4 * MESSAGE_STARTS_KEPT {
            let (range, _) = buf.poll_transmit(100);
            assert!(!range.is_empty());
            buf.ack(acked..range.end);
            acked = range.end;
            write_messages(&mut buf, &[10]);
            assert_eq!(buf.message_starts.capacity(), capacity);
        }
    }

    #[test]
    fn a_burst_of_message_starts_gives_back_its_room() {
        let mut buf = SendBuffer::new();
        write_messages(&mut buf, &[1; 16 * MESSAGE_STARTS_KEPT]);
        buf.ack(0..buf.offset());
        assert!(buf.message_starts.capacity() <= 2 * MESSAGE_STARTS_KEPT);
    }

    fn aggregate_unacked(buf: &SendBuffer) -> Vec<u8> {
        let mut result = Vec::new();
        for segment in buf.unacked_segments.iter() {
            result.extend_from_slice(&segment[..]);
        }
        result
    }
}
