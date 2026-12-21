// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::mpsc::Sender;

use bytes::BytesMut;
use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use lore_transport::quic::QuicServiceError;
use lore_transport::quic::RESERVED_ERROR_CODE_START;
use lore_transport::quic::chunking::ChunkingMetric;
use lore_transport::quic::chunking::FramingRefusal;
use lore_transport::quic::chunking::ParallelChunking;
use lore_transport::quic::chunking::QuicMessage;
use lore_transport::quic::chunking::SerialChunking;
use lore_transport::quic::chunking::ThresholdSerialChunking;
use lore_transport::quic::command_header::COMMAND_HEADER_SIZE;
use lore_transport::quic::command_header::COMMAND_HEADER_SIZE_V4;
use lore_transport::quic::command_header::CommandHeader;
use quinn::Chunk;

const MAX_CHUNK: usize = 64 * 1024;

fn header_size(v4: bool) -> usize {
    if v4 {
        COMMAND_HEADER_SIZE_V4
    } else {
        COMMAND_HEADER_SIZE
    }
}

/// One message as it is written onto the wire, paired with the payload the chunker owes back.
#[derive(Clone, Debug)]
struct WireMessage {
    header: CommandHeader,
    payload: Vec<u8>,
}

impl WireMessage {
    fn success(cmd: u8, command_id: u32, session_id: u32, v4: bool, payload: Vec<u8>) -> Self {
        WireMessage {
            header: CommandHeader {
                cmd,
                error: false,
                size_or_status: payload.len() as u32,
                command_id,
                session_id,
                v4,
            },
            payload,
        }
    }

    fn failure(cmd: u8, command_id: u32, session_id: u32, v4: bool, status: u32) -> Self {
        WireMessage {
            header: CommandHeader {
                cmd,
                error: true,
                size_or_status: status,
                command_id,
                session_id,
                v4,
            },
            payload: vec![],
        }
    }

    fn encode(&self, into: &mut Vec<u8>) {
        if self.header.v4 {
            into.extend_from_slice(&self.header.to_bytes_v4());
        } else {
            into.extend_from_slice(&self.header.to_bytes());
        }
        // On an error header the size field is a status code, so no payload follows it.
        if !self.header.error {
            into.extend_from_slice(&self.payload);
        }
    }
}

/// Message flattened for comparison. Derives `Ord` so a set of messages can be compared
/// without depending on the order the chunker emitted them in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Flat {
    command_id: u32,
    cmd: u8,
    error: bool,
    size_or_status: u32,
    session_id: u32,
    v4: bool,
    payload: Option<Vec<u8>>,
}

fn flatten_expected(message: &WireMessage) -> Flat {
    let carries_payload = !message.header.error && message.header.size_or_status > 0;
    Flat {
        command_id: message.header.command_id,
        cmd: message.header.cmd,
        error: message.header.error,
        size_or_status: message.header.size_or_status,
        session_id: message.header.session_id,
        v4: message.header.v4,
        payload: carries_payload.then(|| message.payload.clone()),
    }
}

fn flatten_actual(message: &QuicMessage) -> Flat {
    Flat {
        command_id: message.header.command_id,
        cmd: message.header.cmd,
        error: message.header.error,
        size_or_status: message.header.size_or_status,
        session_id: message.header.session_id,
        v4: message.header.v4,
        payload: message.payload.as_ref().map(|payload| payload.to_vec()),
    }
}

fn into_chunks(stream: &[u8], chunk_size: usize) -> Vec<Chunk> {
    (0..stream.len())
        .step_by(chunk_size)
        .map(|start| chunk(stream, start..stream.len().min(start + chunk_size)))
        .collect()
}

/// The bytes of `stream` in `range`, in one chunk whose bytes are in a shared, reference-counted
/// buffer, as quinn's read of a datagram leaves them, so that splitting them allocates nothing.
fn chunk(stream: &[u8], range: std::ops::Range<usize>) -> Chunk {
    Chunk {
        offset: range.start as u64,
        bytes: BytesMut::from(&stream[range]).split().freeze(),
        marked: false,
    }
}

fn command_ids(messages: &[QuicMessage]) -> Vec<u32> {
    messages
        .iter()
        .map(|message| message.header.command_id)
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Arrival {
    InOrder,
    Reversed,
    OddsThenEvens,
    Shuffled,
}

const ARRIVALS: [Arrival; 4] = [
    Arrival::InOrder,
    Arrival::Reversed,
    Arrival::OddsThenEvens,
    Arrival::Shuffled,
];

/// Seed for the one permutation `Arrival::Shuffled` samples. Fixed, so the exhaustive sweep
/// stays reproducible.
const SHUFFLE_SEED: u64 = 0x2545_f491_4f6c_dd1d;

fn reorder(chunks: &mut Vec<Chunk>, arrival: Arrival) {
    match arrival {
        Arrival::InOrder => {}
        Arrival::Reversed => chunks.reverse(),
        Arrival::OddsThenEvens => {
            let mut slots: Vec<Option<Chunk>> = chunks.drain(..).map(Some).collect();
            for start in [1, 0] {
                let mut index = start;
                while index < slots.len() {
                    if let Some(chunk) = slots[index].take() {
                        chunks.push(chunk);
                    }
                    index += 2;
                }
            }
        }
        Arrival::Shuffled => {
            shuffle(&mut Chaos::new(SHUFFLE_SEED), chunks);
        }
    }
}

/// Lets one test drive both assemblers over the same input, rather than each assembler
/// carrying its own copy of the test.
trait ChunkAssembler {
    const NAME: &'static str;

    fn build(header_size: usize, max_chunk_size: usize) -> Self;

    fn build_with_metrics(
        header_size: usize,
        max_chunk_size: usize,
        metrics: Sender<ChunkingMetric>,
    ) -> Self;

    fn resolve_chunk(
        &mut self,
        chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader>;
}

impl ChunkAssembler for SerialChunking {
    const NAME: &'static str = "serial";

    fn build(header_size: usize, max_chunk_size: usize) -> Self {
        SerialChunking::new(header_size, max_chunk_size, None)
    }

    fn build_with_metrics(
        header_size: usize,
        max_chunk_size: usize,
        metrics: Sender<ChunkingMetric>,
    ) -> Self {
        SerialChunking::new(header_size, max_chunk_size, Some(metrics))
    }

    fn resolve_chunk(
        &mut self,
        chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        self.resolve_into(chunk, messages)
    }
}

impl ChunkAssembler for ParallelChunking {
    const NAME: &'static str = "parallel";

    fn build(header_size: usize, max_chunk_size: usize) -> Self {
        ParallelChunking::new(header_size, max_chunk_size, None)
    }

    fn build_with_metrics(
        header_size: usize,
        max_chunk_size: usize,
        metrics: Sender<ChunkingMetric>,
    ) -> Self {
        ParallelChunking::new(header_size, max_chunk_size, Some(metrics))
    }

    /// Unmarked chunks can only be refused for their header.
    fn resolve_chunk(
        &mut self,
        chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        self.resolve_into(chunk, messages)
            .map_err(|refusal| match refusal {
                FramingRefusal::BadHeader(header) => header,
                refusal @ FramingRefusal::MarkInsideMessage(_) => {
                    panic!("an unmarked chunk was refused: {refusal:?}")
                }
            })
    }
}

/// Chunks a boundary queues before it is split. Arbitrary - low enough that the test streams
/// actually cross it, so the split path is exercised rather than skipped.
const TEST_SPLIT_THRESHOLD: usize = 4;

impl ChunkAssembler for ThresholdSerialChunking {
    const NAME: &'static str = "threshold";

    fn build(header_size: usize, max_chunk_size: usize) -> Self {
        ThresholdSerialChunking::new(header_size, max_chunk_size, TEST_SPLIT_THRESHOLD, None)
    }

    fn build_with_metrics(
        header_size: usize,
        max_chunk_size: usize,
        metrics: Sender<ChunkingMetric>,
    ) -> Self {
        ThresholdSerialChunking::new(
            header_size,
            max_chunk_size,
            TEST_SPLIT_THRESHOLD,
            Some(metrics),
        )
    }

    fn resolve_chunk(
        &mut self,
        chunk: Chunk,
        messages: &mut Vec<QuicMessage>,
    ) -> Result<(), CommandHeader> {
        self.resolve_into(chunk, messages)
    }
}

/// Copies of `chunks`, as [`copy`] makes them.
fn duplicate(chunks: &[Chunk]) -> Vec<Chunk> {
    chunks.iter().map(copy).collect()
}

/// A copy of `chunk` that shares its bytes, since `quinn::Chunk` is not `Clone`. Cloning bytes in
/// a shared buffer only increments its reference count.
fn copy(chunk: &Chunk) -> Chunk {
    Chunk {
        offset: chunk.offset,
        bytes: chunk.bytes.clone(),
        marked: chunk.marked,
    }
}

/// One chunk's worth of output, for the tests that step chunk by chunk.
fn resolve_one<A: ChunkAssembler>(
    assembler: &mut A,
    chunk: Chunk,
) -> Result<Vec<QuicMessage>, CommandHeader> {
    let mut messages = Vec::new();
    assembler.resolve_chunk(chunk, &mut messages)?;
    Ok(messages)
}

fn feed<A: ChunkAssembler>(assembler: &mut A, chunks: Vec<Chunk>) -> Vec<QuicMessage> {
    let mut messages = vec![];
    for chunk in chunks {
        assembler
            .resolve_chunk(chunk, &mut messages)
            .expect("chunk accepted");
    }
    messages
}

fn assemble<A: ChunkAssembler>(
    header_size: usize,
    max_chunk_size: usize,
    chunks: Vec<Chunk>,
) -> Vec<Flat> {
    let mut assembler = A::build(header_size, max_chunk_size);
    let mut framed: Vec<Flat> = feed(&mut assembler, chunks)
        .iter()
        .map(flatten_actual)
        .collect();
    framed.sort();
    framed
}

/// Holds every assembler to the same set of messages for the same chunks. Emission order
/// differs between them, so each side is sorted.
fn assert_assemblers_agree(
    header_size: usize,
    max_chunk_size: usize,
    chunks: &[Chunk],
    expected: &[Flat],
    case: &str,
) {
    let serial = assemble::<SerialChunking>(header_size, max_chunk_size, duplicate(chunks));
    assert_same_messages(&serial, expected, &format!("{case}: serial"));

    let parallel = assemble::<ParallelChunking>(header_size, max_chunk_size, duplicate(chunks));
    assert_same_messages(&parallel, expected, &format!("{case}: parallel"));

    let threshold =
        assemble::<ThresholdSerialChunking>(header_size, max_chunk_size, duplicate(chunks));
    assert_same_messages(&threshold, expected, &format!("{case}: threshold"));
}

/// The expected set for one message, for the many tests that assemble exactly one.
fn one_message(message: &WireMessage) -> Vec<Flat> {
    vec![flatten_expected(message)]
}

fn encode_all(messages: &[WireMessage]) -> Vec<u8> {
    let mut stream = vec![];
    for message in messages {
        message.encode(&mut stream);
    }
    stream
}

/// Payload shapes that between them cover every branch the chunker takes: absent, a single
/// byte, exactly one header wide, wider than any single chunk under test, and repeated
/// payload-free messages back to back.
fn mixed_stream(v4: bool) -> Vec<WireMessage> {
    let session = |id: u32| if v4 { id } else { 0 };
    vec![
        WireMessage::success(1, 1, session(7), v4, vec![]),
        WireMessage::success(2, 2, session(7), v4, vec![0xaa]),
        WireMessage::failure(3, 3, session(7), v4, QuicServiceError::NotFound as u32),
        WireMessage::success(4, 4, session(9), v4, (0..=255u8).collect()),
        WireMessage::failure(5, 5, session(9), v4, QuicServiceError::SlowDown as u32),
        WireMessage::failure(6, 6, session(9), v4, RESERVED_ERROR_CODE_START),
        WireMessage::success(7, 7, session(0), v4, vec![0x5a; COMMAND_HEADER_SIZE_V4]),
        WireMessage::success(8, 8, session(1), v4, vec![]),
        WireMessage::success(9, 9, session(2), v4, vec![]),
        WireMessage::success(10, 10, session(3), v4, vec![0xff; 700]),
        WireMessage::success(11, 11, session(4), v4, vec![0x01, 0x02, 0x03]),
    ]
}

/// Compares two sets of messages already sorted by command id, reporting the first field that
/// differs rather than dumping whole payloads.
fn assert_same_messages(actual: &[Flat], expected: &[Flat], case: &str) {
    if actual.len() != expected.len() {
        let got: std::collections::HashSet<u32> =
            actual.iter().map(|flat| flat.command_id).collect();
        let missing: Vec<u32> = expected
            .iter()
            .map(|flat| flat.command_id)
            .filter(|id| !got.contains(id))
            .collect();
        panic!(
            "{case}: got {} of {} messages; missing ids {:?}",
            actual.len(),
            expected.len(),
            &missing[..missing.len().min(40)]
        );
    }

    for (got, want) in actual.iter().zip(expected) {
        assert_eq!(got.command_id, want.command_id, "{case}: command id");

        let command_id = want.command_id;
        assert_eq!(got.cmd, want.cmd, "{case}: command {command_id} opcode");
        assert_eq!(got.error, want.error, "{case}: command {command_id} error");
        assert_eq!(
            got.size_or_status, want.size_or_status,
            "{case}: command {command_id} size or status"
        );
        assert_eq!(
            got.session_id, want.session_id,
            "{case}: command {command_id} session id"
        );
        assert_eq!(got.v4, want.v4, "{case}: command {command_id} header width");
        assert_eq!(
            got.payload.is_some(),
            want.payload.is_some(),
            "{case}: command {command_id} payload presence"
        );

        if let (Some(got_payload), Some(want_payload)) = (&got.payload, &want.payload) {
            assert_eq!(
                got_payload.len(),
                want_payload.len(),
                "{case}: command {command_id} payload length"
            );

            let first_difference = got_payload
                .iter()
                .zip(want_payload)
                .position(|(got_byte, want_byte)| got_byte != want_byte);
            assert!(
                first_difference.is_none(),
                "{case}: command {command_id} payload differs at byte {first_difference:?}"
            );
        }
    }
}

/// xorshift64*, so a chaos case reproduces exactly from the seed the failure reports.
struct Chaos(u64);

impl Chaos {
    fn new(seed: u64) -> Self {
        // A zero state is a fixed point for xorshift and would emit nothing but zeroes.
        Chaos(if seed == 0 { 1 } else { seed })
    }

    fn next(&mut self) -> u64 {
        let mut state = self.0;
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        self.0 = state;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() >> 33) as usize % bound
    }
}

/// Fisher-Yates. Shared so a fix reaches both the fixed-seed arrival and the chaos one.
fn shuffle(chaos: &mut Chaos, chunks: &mut [Chunk]) {
    for index in (1..chunks.len()).rev() {
        chunks.swap(index, chaos.below(index + 1));
    }
}

/// Randomized message mixture. Command ids are sequential and unique so the sorted comparison
/// pairs each emitted message with the one it was built from.
fn chaos_messages(
    chaos: &mut Chaos,
    count: usize,
    v4: bool,
    max_payload: usize,
) -> Vec<WireMessage> {
    (0..count)
        .map(|index| {
            let command_id = index as u32 + 1;
            let cmd = chaos.below(256) as u8;
            let session_id = if v4 { chaos.next() as u32 } else { 0 };

            if chaos.below(4) == 0 {
                let status = chaos.below(300) as u32;
                return WireMessage::failure(cmd, command_id, session_id, v4, status);
            }

            // Weighted towards the small sizes, where the header and payload boundaries
            // interleave most densely, while still reaching payloads spanning many chunks.
            let size = match chaos.below(8) {
                0 => 0,
                1 => 1,
                2 => chaos.below(16),
                _ => chaos.below(max_payload),
            };
            let payload = (0..size).map(|_| chaos.next() as u8).collect();
            WireMessage::success(cmd, command_id, session_id, v4, payload)
        })
        .collect()
}

/// Cuts the stream at random boundaries, each chunk between one byte and `read_cap` - the
/// bound production reads under.
fn into_random_chunks(chaos: &mut Chaos, stream: &[u8], read_cap: usize) -> Vec<Chunk> {
    let mut chunks = vec![];
    let mut offset = 0;

    while offset < stream.len() {
        let size = 1 + chaos.below(read_cap.min(stream.len() - offset));
        let end = offset + size;
        chunks.push(chunk(stream, offset..end));
        offset = end;
    }

    chunks
}

#[derive(Clone, Copy, Debug)]
enum ChaosArrival {
    InOrder,
    /// Swaps only within a short window, the reordering a real network produces.
    NearbySwaps,
    FullShuffle,
}

const CHAOS_SEEDS: [u64; 8] = [
    0x0000_0000_0000_0001,
    0xdead_beef_cafe_f00d,
    0x1234_5678_9abc_def0,
    0xffff_ffff_ffff_ffff,
    0x5555_aaaa_5555_aaaa,
    0x0f1e_2d3c_4b5a_6978,
    0x8000_0000_0000_0000,
    0x0123_4567_89ab_cdef,
];

fn deliver(chaos: &mut Chaos, chunks: &mut [Chunk], arrival: ChaosArrival) {
    match arrival {
        ChaosArrival::InOrder => {}
        ChaosArrival::NearbySwaps => {
            for index in 0..chunks.len() {
                let reach = (chunks.len() - index).min(4);
                let target = index + chaos.below(reach);
                chunks.swap(index, target);
            }
        }
        ChaosArrival::FullShuffle => shuffle(chaos, chunks),
    }
}

mod serial_chunking_new {
    use super::*;

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "header_size <= COMMAND_HEADER_SIZE_V4")]
    fn header_wider_than_the_staging_buffer_is_rejected() {
        SerialChunking::new(COMMAND_HEADER_SIZE_V4 + 1, MAX_CHUNK, None);
    }

    #[test]
    fn widest_supported_header_is_accepted() {
        let mut chunker = SerialChunking::new(COMMAND_HEADER_SIZE_V4, MAX_CHUNK, None);
        let message = WireMessage::success(1, 1, 5, true, vec![0x01]);
        let mut stream = vec![];
        message.encode(&mut stream);

        let messages = feed(&mut chunker, into_chunks(&stream, stream.len()));

        assert_eq!(
            messages.iter().map(flatten_actual).collect::<Vec<_>>(),
            vec![flatten_expected(&message)]
        );
    }
}

mod resolve {
    use super::*;

    /// The headline property: both assemblers reproduce exactly the set of messages written
    /// onto the wire, for every chunk size from one byte upwards and every arrival order.
    #[test]
    fn mixed_stream_round_trips_under_every_split_and_arrival_order() {
        for v4 in [false, true] {
            let messages = mixed_stream(v4);
            let stream = encode_all(&messages);

            let mut expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();
            expected.sort();

            for chunk_size in 1..=stream.len() {
                for arrival in ARRIVALS {
                    let mut chunks = into_chunks(&stream, chunk_size);
                    reorder(&mut chunks, arrival);

                    assert_assemblers_agree(
                        header_size(v4),
                        MAX_CHUNK,
                        &chunks,
                        &expected,
                        &format!("v4 {v4}, chunk size {chunk_size}, {arrival:?}"),
                    );
                }
            }
        }
    }

    /// Chaos at volume: a few thousand messages of randomized shape per case, cut at random
    /// chunk boundaries and delivered with the local reordering a real network produces. The
    /// seed is reported on failure so a case reproduces.
    #[test]
    fn chaos_large_mixture_reconstructs_every_message() {
        const MESSAGE_COUNT: usize = 3000;
        const MAX_PAYLOAD: usize = 8192;
        const READ_CAP: usize = 1400;
        const CHUNK_CAP: usize = 16384;

        each_chaos_case(|seed, v4| {
            let mut chaos = Chaos::new(seed);
            let messages = chaos_messages(&mut chaos, MESSAGE_COUNT, v4, MAX_PAYLOAD);
            let stream = encode_all(&messages);

            let mut expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();
            expected.sort();

            for arrival in [ChaosArrival::InOrder, ChaosArrival::NearbySwaps] {
                let mut chunks = into_random_chunks(&mut chaos, &stream, READ_CAP);
                deliver(&mut chaos, &mut chunks, arrival);

                assert_assemblers_agree(
                    header_size(v4),
                    CHUNK_CAP,
                    &chunks,
                    &expected,
                    &format!(
                        "seed {seed:#018x}, v4 {v4}, {arrival:?}, {} bytes",
                        stream.len()
                    ),
                );
            }
        });
    }

    /// The same property under total reordering, where every chunk but the first has to be
    /// queued before anything can be assembled. Smaller than the volume case above because
    /// both assemblers rescan what they are holding as each chunk arrives.
    #[test]
    fn chaos_full_shuffle_reconstructs_every_message() {
        const MESSAGE_COUNT: usize = 1200;
        const MAX_PAYLOAD: usize = 2048;
        const READ_CAP: usize = 256;
        const CHUNK_CAP: usize = 4096;

        each_chaos_case(|seed, v4| {
            let mut chaos = Chaos::new(seed);
            let messages = chaos_messages(&mut chaos, MESSAGE_COUNT, v4, MAX_PAYLOAD);
            let stream = encode_all(&messages);

            let mut chunks = into_random_chunks(&mut chaos, &stream, READ_CAP);
            deliver(&mut chaos, &mut chunks, ChaosArrival::FullShuffle);

            let mut expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();
            expected.sort();

            assert_assemblers_agree(
                header_size(v4),
                CHUNK_CAP,
                &chunks,
                &expected,
                &format!("seed {seed:#018x}, v4 {v4}, {} bytes", stream.len()),
            );
        });
    }

    /// Runs `case` for each of [`CHAOS_SEEDS`] with each header version, each on a thread of its
    /// own, so that the cases run in parallel. A case that panics fails the test.
    fn each_chaos_case(case: impl Fn(u64, bool) + Sync) {
        std::thread::scope(|scope| {
            for seed in CHAOS_SEEDS {
                for v4 in [false, true] {
                    let case = &case;
                    scope.spawn(move || case(seed, v4));
                }
            }
        });
    }

    /// Payload sizes that land exactly on a chunk boundary, and payloads large enough to span
    /// many chunks - up to the fragment maximum a real payload can reach. Delivered out of
    /// order, so a long run of chunks has to be held before any of it can be framed.
    #[test]
    fn boundary_and_large_payloads_reassemble_out_of_order() {
        const READ_CAP: usize = 1400;

        let sizes = [
            0,
            1,
            COMMAND_HEADER_SIZE,
            255,
            256,
            READ_CAP - 1,
            READ_CAP,
            READ_CAP + 1,
            2 * READ_CAP,
            2 * READ_CAP + 1,
            65_535,
            65_536,
            65_537,
            FRAGMENT_SIZE_THRESHOLD - 1,
            FRAGMENT_SIZE_THRESHOLD,
        ];

        for v4 in [false, true] {
            let messages: Vec<WireMessage> = sizes
                .iter()
                .enumerate()
                .map(|(index, &size)| {
                    WireMessage::success(
                        index as u8,
                        index as u32 + 1,
                        if v4 { 7 } else { 0 },
                        v4,
                        vec![0xa5; size],
                    )
                })
                .collect();
            let stream = encode_all(&messages);

            let mut expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();
            expected.sort();

            for arrival in [
                ChaosArrival::InOrder,
                ChaosArrival::NearbySwaps,
                ChaosArrival::FullShuffle,
            ] {
                for seed in [CHAOS_SEEDS[0], CHAOS_SEEDS[3]] {
                    let mut chaos = Chaos::new(seed);
                    let mut chunks = into_random_chunks(&mut chaos, &stream, READ_CAP);
                    deliver(&mut chaos, &mut chunks, arrival);

                    assert_assemblers_agree(
                        header_size(v4),
                        FRAGMENT_SIZE_THRESHOLD,
                        &chunks,
                        &expected,
                        &format!(
                            "v4 {v4}, {arrival:?}, seed {seed:#018x}, {} chunks",
                            chunks.len()
                        ),
                    );
                }
            }
        }
    }

    #[test]
    fn message_and_payload_arriving_in_one_chunk() {
        let message = WireMessage::success(9, 4, 0, false, vec![0xde, 0xad, 0xbe, 0xef]);
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            MAX_CHUNK,
            &into_chunks(&stream, stream.len()),
            &one_message(&message),
            "whole message in one chunk",
        );
    }

    #[test]
    fn zero_length_payload_yields_no_payload() {
        let message = WireMessage::success(3, 1, 0, false, vec![]);
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            MAX_CHUNK,
            &into_chunks(&stream, stream.len()),
            &one_message(&message),
            "zero length payload",
        );
    }

    /// An error header's size field is a status code, so the assembler must not read payload
    /// bytes for it - the next bytes on the wire belong to the following message.
    #[test]
    fn error_header_yields_its_status_and_consumes_no_payload() {
        let failed = WireMessage::failure(2, 1, 0, false, QuicServiceError::NotFound as u32);
        let followed = WireMessage::success(3, 2, 0, false, vec![0x77; 5]);
        let messages = [failed, followed];
        let stream = encode_all(&messages);

        let expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            MAX_CHUNK,
            &into_chunks(&stream, stream.len()),
            &expected,
            "error header followed by a message",
        );
    }

    #[test]
    fn header_split_one_byte_per_chunk() {
        fn check<A: ChunkAssembler>(message: &WireMessage, stream: &[u8]) {
            let mut assembler = A::build(COMMAND_HEADER_SIZE, MAX_CHUNK);
            let chunks = into_chunks(stream, 1);
            let (last, leading) = chunks.split_last().expect("header splits into chunks");

            for chunk in leading {
                let partial =
                    resolve_one(&mut assembler, copy(chunk)).expect("partial header accepted");
                assert!(
                    partial.is_empty(),
                    "{}: no message before the header completes",
                    A::NAME
                );
            }

            let framed =
                resolve_one(&mut assembler, copy(last)).expect("final header byte accepted");

            assert_eq!(
                framed.iter().map(flatten_actual).collect::<Vec<_>>(),
                one_message(message),
                "{}",
                A::NAME
            );
        }

        let message = WireMessage::success(5, 3, 0, false, vec![]);
        let stream = encode_all(std::slice::from_ref(&message));

        check::<SerialChunking>(&message, &stream);
        check::<ParallelChunking>(&message, &stream);
        check::<ThresholdSerialChunking>(&message, &stream);
    }

    /// Payload bytes are concatenated in stream order even though message emission order is
    /// not part of either assembler's contract.
    #[test]
    fn payload_split_across_chunks_keeps_its_byte_order() {
        let message = WireMessage::success(6, 1, 0, false, (0..=255u8).collect());
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            MAX_CHUNK,
            &into_chunks(&stream, 7),
            &one_message(&message),
            "payload split across chunks",
        );
    }

    #[test]
    fn several_messages_in_one_chunk_are_all_emitted() {
        let messages = [
            WireMessage::success(1, 1, 0, false, vec![0x01]),
            WireMessage::success(2, 2, 0, false, vec![]),
            WireMessage::failure(3, 3, 0, false, QuicServiceError::Failed as u32),
            WireMessage::success(4, 4, 0, false, vec![0x02, 0x03]),
        ];
        let stream = encode_all(&messages);

        let expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            MAX_CHUNK,
            &into_chunks(&stream, stream.len()),
            &expected,
            "four messages in one chunk",
        );
    }

    /// With the message's own header missing, neither assembler can frame anything, however
    /// much of the payload has arrived.
    #[test]
    fn a_chunk_past_the_gap_is_held_until_the_gap_is_filled() {
        fn check<A: ChunkAssembler>(message: &WireMessage, stream: &[u8]) {
            let mut assembler = A::build(COMMAND_HEADER_SIZE, MAX_CHUNK);
            let chunks = into_chunks(stream, 8);
            let (first, rest) = chunks.split_first().expect("stream splits into chunks");

            for chunk in rest {
                let held =
                    resolve_one(&mut assembler, copy(chunk)).expect("out of order chunk accepted");
                assert!(
                    held.is_empty(),
                    "{}: nothing emitted while offset 0 is missing",
                    A::NAME
                );
            }

            let framed =
                resolve_one(&mut assembler, copy(first)).expect("gap-filling chunk accepted");

            assert_eq!(
                framed.iter().map(flatten_actual).collect::<Vec<_>>(),
                one_message(message),
                "{}",
                A::NAME
            );
        }

        let message = WireMessage::success(1, 1, 0, false, vec![0x42; 24]);
        let stream = encode_all(std::slice::from_ref(&message));

        check::<SerialChunking>(&message, &stream);
        check::<ParallelChunking>(&message, &stream);
        check::<ThresholdSerialChunking>(&message, &stream);
    }

    /// The cap bounds a payload allocation, and an error header carries a status code in place of
    /// a length, so a status above the cap does not make the message oversized.
    #[test]
    fn an_error_status_above_the_chunk_cap_is_accepted() {
        const CAP: usize = 64;
        let message = WireMessage::failure(3, 5, 0, false, RESERVED_ERROR_CODE_START);
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            CAP,
            &into_chunks(&stream, stream.len()),
            &one_message(&message),
            "error status above the cap",
        );
    }

    #[test]
    fn payload_larger_than_the_chunk_cap_is_rejected() {
        fn check<A: ChunkAssembler>(stream: &[u8], cap: usize) {
            let mut assembler = A::build(COMMAND_HEADER_SIZE, cap);
            let rejected = resolve_one(&mut assembler, chunk(stream, 0..stream.len()))
                .expect_err("payload over the cap is rejected");

            assert_eq!(rejected.command_id, 12, "{}", A::NAME);
            assert_eq!(rejected.cmd, 7, "{}", A::NAME);
            assert_eq!(rejected.size_or_status, cap as u32 + 1, "{}", A::NAME);
        }

        const CAP: usize = 64;
        let stream = encode_all(&[WireMessage::success(7, 12, 0, false, vec![0x00; CAP + 1])]);

        check::<SerialChunking>(&stream, CAP);
        check::<ParallelChunking>(&stream, CAP);
        check::<ThresholdSerialChunking>(&stream, CAP);
    }

    #[test]
    fn payload_exactly_at_the_chunk_cap_is_accepted() {
        const CAP: usize = 64;
        let message = WireMessage::success(7, 12, 0, false, vec![0x31; CAP]);
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            CAP,
            &into_chunks(&stream, 16),
            &one_message(&message),
            "payload exactly at the cap",
        );
    }

    #[test]
    fn wide_header_carries_the_session_id() {
        let message = WireMessage::success(1, 1, 0xabcd, true, vec![0x09]);
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE_V4,
            MAX_CHUNK,
            &into_chunks(&stream, stream.len()),
            &one_message(&message),
            "wide header",
        );
    }

    #[test]
    fn narrow_header_reports_no_session_id() {
        let message = WireMessage::success(1, 1, 0, false, vec![0x09]);
        let stream = encode_all(std::slice::from_ref(&message));

        assert_assemblers_agree(
            COMMAND_HEADER_SIZE,
            MAX_CHUNK,
            &into_chunks(&stream, stream.len()),
            &one_message(&message),
            "narrow header",
        );
    }

    #[test]
    fn out_of_order_arrival_reports_the_queue_depth_and_one_stall() {
        fn check<A: ChunkAssembler>(stream: &[u8]) {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut assembler = A::build_with_metrics(COMMAND_HEADER_SIZE, MAX_CHUNK, sender);

            let chunks = into_chunks(stream, 8);
            let (first, rest) = chunks.split_first().expect("stream splits into chunks");
            for chunk in rest {
                resolve_one(&mut assembler, copy(chunk)).expect("out of order chunk accepted");
            }
            resolve_one(&mut assembler, copy(first)).expect("gap-filling chunk accepted");

            let mut depths = vec![];
            let mut stalls = 0;
            while let Ok(metric) = receiver.try_recv() {
                match metric {
                    ChunkingMetric::PendingChunks(depth) => depths.push(depth),
                    ChunkingMetric::Stall(_) => stalls += 1,
                }
            }

            assert_eq!(depths, vec![1, 2, 3, 0], "{}", A::NAME);
            assert_eq!(
                stalls,
                1,
                "{}: one stall spanning the whole queued period",
                A::NAME
            );
        }

        let stream = encode_all(&[WireMessage::success(1, 1, 0, false, vec![0x11; 24])]);

        check::<SerialChunking>(&stream);
        check::<ParallelChunking>(&stream);
    }

    #[test]
    fn in_order_arrival_reports_no_metrics() {
        fn check<A: ChunkAssembler>(stream: &[u8]) {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut assembler = A::build_with_metrics(COMMAND_HEADER_SIZE, MAX_CHUNK, sender);

            feed(&mut assembler, into_chunks(stream, 8));

            assert!(
                receiver.try_recv().is_err(),
                "{}: no stall or queue to report",
                A::NAME
            );
        }

        let stream = encode_all(&[WireMessage::success(1, 1, 0, false, vec![0x11; 24])]);

        check::<SerialChunking>(&stream);
        check::<ParallelChunking>(&stream);
    }

    /// Behaviour that only appears once a run has split, so it has no counterpart in the
    /// serial assembler it is built from.
    mod threshold_only {
        use super::*;

        /// A gap inside the message a run is already waiting on gives a second run nothing to
        /// frame, so no split happens however many chunks queue up behind it.
        #[test]
        fn a_gap_within_the_waiting_message_opens_no_further_runs() {
            const CHUNK: usize = 8;

            // One message long enough that every chunk after the gap still falls inside it.
            let message = WireMessage::success(1, 1, 0, false, vec![0xaa; CHUNK * 40]);
            let stream = encode_all(std::slice::from_ref(&message));

            let mut chunker = ThresholdSerialChunking::new(
                COMMAND_HEADER_SIZE,
                MAX_CHUNK,
                TEST_SPLIT_THRESHOLD,
                None,
            );

            let chunks = into_chunks(&stream, CHUNK);
            let (header_chunk, rest) = chunks.split_first().expect("stream splits into chunks");
            let (gap_chunk, after_gap) = rest.split_first().expect("a chunk follows the header");

            resolve_one(&mut chunker, copy(header_chunk)).expect("header chunk accepted");
            for chunk in after_gap {
                resolve_one(&mut chunker, copy(chunk)).expect("out of order chunk accepted");
            }

            assert_eq!(
                chunker.open_run_count(),
                1,
                "{} chunks queued behind a gap inside one message opened extra runs",
                after_gap.len()
            );

            let framed =
                resolve_one(&mut chunker, copy(gap_chunk)).expect("gap-filling chunk accepted");
            assert_eq!(
                framed.iter().map(flatten_actual).collect::<Vec<_>>(),
                vec![flatten_expected(&message)]
            );
        }

        /// Once enough chunks pile up behind a gap the run splits, and the messages after the
        /// stalled one are framed without waiting for it. Below the threshold the assembler is
        /// serial and blocks exactly as the serial one does.
        #[test]
        fn a_split_run_frames_messages_past_an_incomplete_earlier_one() {
            const CHUNK: usize = 8;

            let blocked = WireMessage::success(1, 1, 0, false, vec![0xaa; 32]);
            let following: Vec<WireMessage> = (2..=6)
                .map(|id| WireMessage::success(2, id, 0, false, vec![]))
                .collect();

            let mut messages = vec![blocked.clone()];
            messages.extend(following.iter().cloned());
            let stream = encode_all(&messages);

            let chunks = into_chunks(&stream, CHUNK);
            let (header_chunk, rest) = chunks.split_first().expect("stream splits into chunks");
            let (gap_chunk, after_gap) = rest.split_first().expect("a chunk follows the header");

            let mut chunker = ThresholdSerialChunking::new(
                COMMAND_HEADER_SIZE,
                MAX_CHUNK,
                TEST_SPLIT_THRESHOLD,
                None,
            );
            let mut serial = SerialChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);

            let mut deliver = vec![copy(header_chunk)];
            deliver.extend(after_gap.iter().map(copy));

            let framed = feed(&mut chunker, duplicate(&deliver));
            let mut framed: Vec<Flat> = framed.iter().map(flatten_actual).collect();
            framed.sort();
            let mut expected: Vec<Flat> = following.iter().map(flatten_expected).collect();
            expected.sort();
            assert_same_messages(&framed, &expected, "past the gap");

            assert!(
                feed(&mut serial, duplicate(&deliver)).is_empty(),
                "the serial assembler blocks on the missing chunk"
            );

            // The blocked message is framed once its missing bytes arrive.
            let completed =
                resolve_one(&mut chunker, copy(gap_chunk)).expect("gap-filling chunk accepted");
            assert_eq!(
                completed.iter().map(flatten_actual).collect::<Vec<_>>(),
                vec![flatten_expected(&blocked)]
            );
        }
    }

    /// `ThresholdSerialChunking` defines a stall as a run of chunks that frame nothing, so its
    /// metrics are not comparable with the other assemblers' and are held on their own.
    mod threshold_metrics {
        use super::*;

        fn drain(receiver: &std::sync::mpsc::Receiver<ChunkingMetric>) -> (Vec<usize>, usize) {
            let mut pending = vec![];
            let mut stalls = 0;
            while let Ok(metric) = receiver.try_recv() {
                match metric {
                    ChunkingMetric::PendingChunks(count) => pending.push(count),
                    ChunkingMetric::Stall(_) => stalls += 1,
                }
            }
            (pending, stalls)
        }

        /// Chunks arriving in order are consumed as they land, so a message spanning many of
        /// them never stalls.
        #[test]
        fn an_in_order_multi_chunk_message_reports_no_stall() {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut chunker = ThresholdSerialChunking::new(
                COMMAND_HEADER_SIZE,
                MAX_CHUNK,
                TEST_SPLIT_THRESHOLD,
                Some(sender),
            );
            let stream = encode_all(std::slice::from_ref(&WireMessage::success(
                1,
                1,
                0,
                false,
                vec![0x11; 24],
            )));

            let framed = feed(&mut chunker, into_chunks(&stream, 8));

            assert_eq!(framed.len(), 1);
            let (pending, stalls) = drain(&receiver);
            assert_eq!(stalls, 0, "nothing was ever held behind a gap");
            assert_eq!(
                pending.last(),
                Some(&0),
                "nothing is part-way through once the message is framed"
            );
        }

        /// A chunk carrying whole messages frames on every arrival, so nothing stalls.
        #[test]
        fn whole_messages_per_chunk_report_no_stall() {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut chunker = ThresholdSerialChunking::new(
                COMMAND_HEADER_SIZE,
                MAX_CHUNK,
                TEST_SPLIT_THRESHOLD,
                Some(sender),
            );
            let messages: Vec<WireMessage> = (0..4)
                .map(|index| WireMessage::success(1, index + 1, 0, false, vec![0x22; 4]))
                .collect();
            let stream = encode_all(&messages);

            let framed = feed(&mut chunker, into_chunks(&stream, COMMAND_HEADER_SIZE + 4));

            assert_eq!(framed.len(), 4);
            let (_, stalls) = drain(&receiver);
            assert_eq!(stalls, 0);
        }

        /// Each run holding a part-assembled message counts once.
        #[test]
        fn pending_counts_runs_part_way_through_a_message() {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut chunker = ThresholdSerialChunking::new(
                COMMAND_HEADER_SIZE,
                MAX_CHUNK,
                TEST_SPLIT_THRESHOLD,
                Some(sender),
            );
            let stream = encode_all(std::slice::from_ref(&WireMessage::success(
                1,
                1,
                0,
                false,
                vec![0x33; 64],
            )));

            let chunks = into_chunks(&stream, 8);
            let (first, rest) = chunks.split_first().expect("stream splits into chunks");
            for chunk in rest {
                resolve_one(&mut chunker, copy(chunk)).expect("out of order chunk accepted");
            }

            let (pending, _) = drain(&receiver);
            assert_eq!(pending.last(), Some(&1), "one run is mid-message");

            resolve_one(&mut chunker, copy(first)).expect("gap-filling chunk accepted");

            let (pending, stalls) = drain(&receiver);
            assert_eq!(pending.last(), Some(&0), "the run drains once framed");
            assert_eq!(stalls, 1);
        }
    }

    /// Behaviour only the parallel assembler offers, so there is nothing to compare against.
    mod parallel_only {
        use lore_transport::quic::chunking::KEPT_QUEUE_CHUNKS;

        use super::*;

        #[test]
        fn a_message_without_payload_followed_by_more_bytes_frames_without_allocating() {
            let stream = encode_all(&[
                WireMessage::success(9, 1, 0, false, vec![]),
                WireMessage::failure(9, 2, 0, false, 7),
            ]);
            let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
            let mut messages = Vec::with_capacity(2);
            let whole = chunk(&stream, 0..stream.len());

            let counting = lore_base::allocator::count_allocations();
            let before = lore_base::allocator::thread_allocation_count();
            chunker
                .resolve_into(whole, &mut messages)
                .expect("a valid stream");
            let allocations = lore_base::allocator::thread_allocation_count() - before;
            drop(counting);

            assert_eq!(command_ids(&messages), [1, 2]);
            assert_eq!(allocations, 0, "framing allocated");
        }

        #[test]
        fn a_message_with_payload_after_another_frames_without_allocating() {
            let stream = encode_all(&[
                WireMessage::success(9, 1, 0, false, vec![0xab; 32]),
                WireMessage::success(9, 2, 0, false, vec![0xcd; 32]),
            ]);
            let split = COMMAND_HEADER_SIZE + 32;
            let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
            let mut messages = Vec::with_capacity(2);
            let second = chunk(&stream, split..stream.len());
            chunker
                .resolve_into(chunk(&stream, 0..split), &mut messages)
                .expect("a valid stream");

            let counting = lore_base::allocator::count_allocations();
            let before = lore_base::allocator::thread_allocation_count();
            chunker
                .resolve_into(second, &mut messages)
                .expect("a valid stream");
            let allocations = lore_base::allocator::thread_allocation_count() - before;
            drop(counting);

            assert_eq!(command_ids(&messages), [1, 2]);
            assert_eq!(allocations, 0, "framing allocated");
        }

        #[test]
        fn a_message_in_more_chunks_than_the_room_kept_leaves_no_more_room_than_that() {
            let payload_chunks = 2 * KEPT_QUEUE_CHUNKS;
            let stream = encode_all(&[WireMessage::success(
                9,
                1,
                0,
                false,
                vec![0xab; payload_chunks * COMMAND_HEADER_SIZE],
            )]);
            let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);

            let messages = feed(&mut chunker, into_chunks(&stream, COMMAND_HEADER_SIZE));

            assert_eq!(messages.len(), 1, "got {messages:?}");
            assert!(
                chunker.tail_queue_room() <= KEPT_QUEUE_CHUNKS,
                "room for {} chunks kept",
                chunker.tail_queue_room()
            );
        }

        /// The property that motivates the algorithm: a message whose bytes have all arrived
        /// is framed even while an earlier message is still short of its payload.
        #[test]
        fn a_message_is_framed_past_an_incomplete_earlier_one() {
            let first = WireMessage::success(1, 1, 0, false, vec![0xaa; 32]);
            let second = WireMessage::success(2, 2, 0, false, vec![0xbb; 4]);
            let stream = encode_all(&[first, second.clone()]);

            // The first message's header plus half its payload, then everything from the
            // second message onwards. The gap in the first payload is never filled.
            let tail_offset = COMMAND_HEADER_SIZE + 32;
            let chunks = vec![
                chunk(&stream, 0..COMMAND_HEADER_SIZE + 16),
                chunk(&stream, tail_offset..stream.len()),
            ];

            assert_eq!(
                assemble::<ParallelChunking>(COMMAND_HEADER_SIZE, MAX_CHUNK, chunks),
                one_message(&second)
            );
        }
    }
}

mod resolve_arrived_into {
    use std::time::Duration;
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_header_is_dated_from_the_chunk_completing_it() {
        let message = WireMessage::success(9, 1, 0, false, vec![0xab; 32]);
        let stream = encode_all(std::slice::from_ref(&message));
        let first = Instant::now();
        let second = first + Duration::from_millis(5);
        let last = second + Duration::from_millis(5);
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();

        for (range, arrived) in [
            (0..COMMAND_HEADER_SIZE / 2, first),
            (COMMAND_HEADER_SIZE / 2..COMMAND_HEADER_SIZE + 4, second),
            (COMMAND_HEADER_SIZE + 4..stream.len(), last),
        ] {
            chunker
                .resolve_arrived_into(chunk(&stream, range), Some(arrived), &mut messages)
                .expect("a valid stream");
        }

        let [message] = messages.as_slice() else {
            panic!("expected one message, got {messages:?}");
        };
        assert_eq!(message.header_at, Some(second));
    }

    #[test]
    fn a_header_arriving_ahead_of_the_one_before_it_is_dated_when_that_one_completes() {
        let earlier = WireMessage::success(9, 1, 0, false, vec![0xab; 32]);
        let later = WireMessage::success(9, 2, 0, false, vec![0xcd; 32]);
        let stream = encode_all(&[earlier.clone(), later]);
        let split = COMMAND_HEADER_SIZE + earlier.payload.len();
        let first = Instant::now();
        let second = first + Duration::from_millis(5);
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();

        chunker
            .resolve_arrived_into(
                chunk(&stream, split..stream.len()),
                Some(first),
                &mut messages,
            )
            .expect("a valid stream");
        chunker
            .resolve_arrived_into(chunk(&stream, 0..split), Some(second), &mut messages)
            .expect("a valid stream");

        let header_times: Vec<_> = messages
            .iter()
            .map(|message| (message.header.command_id, message.header_at))
            .collect();
        assert_eq!(header_times, vec![(1, Some(second)), (2, Some(second))]);
    }

    #[test]
    fn resolving_without_arrival_times_dates_nothing() {
        let message = WireMessage::success(9, 1, 0, false, vec![0xab; 32]);
        let stream = encode_all(std::slice::from_ref(&message));
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();

        chunker
            .resolve_into(chunk(&stream, 0..stream.len()), &mut messages)
            .expect("a valid stream");

        let [message] = messages.as_slice() else {
            panic!("expected one message, got {messages:?}");
        };
        assert_eq!(message.header_at, None);
    }
}

mod distribute_chunk {
    use super::*;

    #[test]
    fn a_tail_with_a_framed_header_and_missing_bytes_is_not_left_queued() {
        let stream = encode_all(&[WireMessage::success(9, 1, 0, false, vec![0xab; 32])]);
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();
        let header_and_some_payload = chunk(&stream, 0..COMMAND_HEADER_SIZE + 4);

        chunker
            .distribute_chunk(header_and_some_payload, &mut messages)
            .expect("a valid stream");

        assert!(messages.is_empty(), "got {messages:?}");
        assert!(!chunker.tail_is_queued());
    }
}

mod resolve_capped_into {
    use lore_transport::quic::chunking::ChunkRefusal;
    use lore_transport::quic::chunking::Held;

    use super::*;

    const UNCAPPED: Held = Held {
        bytes: u64::MAX,
        chunks: u64::MAX,
    };

    fn chunk_at(offset: usize, bytes: &[u8]) -> Chunk {
        Chunk {
            offset: offset as u64,
            ..chunk(bytes, 0..bytes.len())
        }
    }

    /// Asserts that `chunker`, given every byte of a stream `stream_len` long, holds nothing.
    fn assert_nothing_held(chunker: &mut ParallelChunking, stream_len: usize) {
        let held = chunker.resolve_capped_into(
            chunk_at(stream_len, &[]),
            Held::default(),
            &mut Vec::new(),
        );
        assert!(held.is_ok(), "got {held:?}");
    }

    #[test]
    fn bytes_past_a_missing_header_byte_are_held_up_to_the_cap_and_not_one_more() {
        const CAP: usize = 4096;
        let cap = Held {
            bytes: CAP as u64,
            ..UNCAPPED
        };
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();

        chunker
            .resolve_capped_into(chunk_at(1, &[0x5a; CAP]), cap, &mut messages)
            .expect("bytes up to the cap are held");

        let refused = chunker.resolve_capped_into(chunk_at(1 + CAP, &[0x5a]), cap, &mut messages);
        assert!(
            matches!(
                refused,
                Err(ChunkRefusal::HeldOverCap(Held { bytes, chunks: 2 })) if bytes == CAP as u64 + 1
            ),
            "one byte past the cap is refused, got {refused:?}"
        );
        assert!(messages.is_empty());
    }

    #[test]
    fn chunks_past_a_missing_header_byte_are_held_up_to_the_cap_and_not_one_more() {
        const CAP: usize = 64;
        let cap = Held {
            chunks: CAP as u64,
            ..UNCAPPED
        };
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();

        for offset in 1..=CAP {
            chunker
                .resolve_capped_into(chunk_at(offset, &[0x5a]), cap, &mut messages)
                .expect("chunks up to the cap are held");
        }

        let refused = chunker.resolve_capped_into(chunk_at(1 + CAP, &[0x5a]), cap, &mut messages);
        assert!(
            matches!(
                refused,
                Err(ChunkRefusal::HeldOverCap(Held { bytes, chunks })) if bytes == chunks && chunks == CAP as u64 + 1
            ),
            "one chunk past the cap is refused, got {refused:?}"
        );
        assert!(messages.is_empty());
    }

    #[test]
    fn a_gap_filled_within_the_cap_frames_every_message_and_releases_what_it_held() {
        for v4 in [false, true] {
            let expected = mixed_stream(v4);
            let stream = encode_all(&expected);
            let split = header_size(v4) / 2;
            let later = into_chunks(&stream[split..], 7);
            let cap = Held {
                bytes: (stream.len() - split) as u64,
                chunks: later.len() as u64,
            };
            let mut chunker = ParallelChunking::new(header_size(v4), MAX_CHUNK, None);
            let mut messages = Vec::new();

            for chunk in later {
                chunker
                    .resolve_capped_into(
                        Chunk {
                            offset: split as u64 + chunk.offset,
                            ..chunk
                        },
                        cap,
                        &mut messages,
                    )
                    .expect("what is held behind the gap fits the cap");
            }
            assert!(messages.is_empty(), "nothing frames before the gap fills");
            chunker
                .resolve_capped_into(chunk_at(0, &stream[..split]), cap, &mut messages)
                .expect("filling the gap frames what is held");

            let actual: Vec<Flat> = messages.iter().map(flatten_actual).collect();
            let wanted: Vec<Flat> = expected.iter().map(flatten_expected).collect();
            assert_same_messages(&actual, &wanted, "gap filled within the cap");
            assert_nothing_held(&mut chunker, stream.len());
        }
    }

    #[test]
    fn in_order_traffic_far_larger_than_the_cap_is_never_refused() {
        let whole_message = COMMAND_HEADER_SIZE + MAX_CHUNK;
        let expected: Vec<WireMessage> = (0..64)
            .map(|index| WireMessage::success(1, index, 0, false, vec![index as u8; MAX_CHUNK]))
            .collect();
        let stream = encode_all(&expected);
        for chunk_size in [MAX_CHUNK - 3, 97] {
            let chunks = into_chunks(&stream, chunk_size);
            let cap = Held {
                bytes: whole_message as u64,
                chunks: whole_message.div_ceil(chunk_size) as u64 + 1,
            };
            assert!(stream.len() as u64 > 50 * cap.bytes);
            assert!(chunk_size > 100 || chunks.len() as u64 > 50 * cap.chunks);
            let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
            let mut messages = Vec::new();

            for chunk in chunks {
                chunker
                    .resolve_capped_into(chunk, cap, &mut messages)
                    .expect("what is framed and handed on never counts against the cap");
            }

            assert_eq!(messages.len(), expected.len());
            assert_nothing_held(&mut chunker, stream.len());
        }
    }

    #[test]
    fn framed_messages_release_what_they_held() {
        for v4 in [false, true] {
            let cap = Held {
                bytes: (header_size(v4) + MAX_CHUNK) as u64,
                chunks: 256,
            };
            let mut block: Vec<WireMessage> = (0..1024)
                .flat_map(|index| {
                    [
                        WireMessage::success(1, index, 0, v4, vec![]),
                        WireMessage::failure(2, index, 0, v4, 404),
                    ]
                })
                .collect();
            block.extend(mixed_stream(v4));
            let repeats = 50 * cap.bytes as usize / encode_all(&block).len() + 1;
            let expected: Vec<WireMessage> = block
                .iter()
                .cycle()
                .take(block.len() * repeats)
                .cloned()
                .collect();
            let stream = encode_all(&expected);
            for arrival in ARRIVALS {
                let mut in_order = into_chunks(&stream, 7).into_iter();
                let mut chunks = Vec::new();
                loop {
                    let mut window: Vec<Chunk> = in_order.by_ref().take(16).collect();
                    if window.is_empty() {
                        break;
                    }
                    reorder(&mut window, arrival);
                    chunks.extend(window);
                }
                let mut chunker = ParallelChunking::new(header_size(v4), MAX_CHUNK, None);
                let mut messages = Vec::new();

                for chunk in chunks {
                    chunker
                        .resolve_capped_into(chunk, cap, &mut messages)
                        .expect("framed messages release what they held");
                }

                assert_eq!(messages.len(), expected.len(), "{arrival:?}");
                assert_nothing_held(&mut chunker, stream.len());
            }
        }
    }

    #[test]
    fn a_refused_chunk_is_taken_and_framing_resumes_at_a_higher_cap() {
        let earlier = WireMessage::success(1, 1, 0, false, vec![0x11; 100]);
        let later = WireMessage::success(2, 2, 0, false, vec![0x22; 2000]);
        let stream = encode_all(&[earlier.clone(), later.clone()]);
        let later_start = stream.len() - encode_all(std::slice::from_ref(&later)).len();
        let cap = Held {
            bytes: (stream.len() - later_start - 2) as u64,
            ..UNCAPPED
        };
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        let mut messages = Vec::new();

        chunker
            .resolve_capped_into(
                chunk_at(later_start + 2, &stream[later_start + 2..]),
                cap,
                &mut messages,
            )
            .expect("the bytes behind the gap fit the cap");
        let refused = chunker.resolve_capped_into(
            chunk_at(0, &stream[..later_start + 1]),
            cap,
            &mut messages,
        );
        assert!(
            matches!(refused, Err(ChunkRefusal::HeldOverCap(held)) if held.bytes == cap.bytes + 1),
            "got {refused:?}"
        );
        assert_eq!(
            messages.iter().map(flatten_actual).collect::<Vec<_>>(),
            one_message(&earlier),
            "a message the refused chunk completes is appended"
        );

        chunker
            .resolve_capped_into(
                chunk_at(later_start + 1, &stream[later_start + 1..later_start + 2]),
                UNCAPPED,
                &mut messages,
            )
            .expect("framing resumes at a higher cap");

        let actual: Vec<Flat> = messages.iter().map(flatten_actual).collect();
        let wanted: Vec<Flat> = [earlier, later].iter().map(flatten_expected).collect();
        assert_same_messages(&actual, &wanted, "framing resumed after a refusal");
        assert_nothing_held(&mut chunker, stream.len());
    }

    #[test]
    fn a_bad_header_is_refused_as_a_bad_header() {
        let oversized = CommandHeader::new(1, 1, MAX_CHUNK + 1).to_bytes();
        let mut chunker = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);

        let refused =
            chunker.resolve_capped_into(chunk_at(0, &oversized), UNCAPPED, &mut Vec::new());

        assert!(
            matches!(
                refused,
                Err(ChunkRefusal::Framing(FramingRefusal::BadHeader(header)))
                    if header.command_id == 1
            ),
            "an oversized payload is a bad header, got {refused:?}"
        );
    }
}

mod marked_chunks {
    use lore_transport::quic::chunking::Held;

    use super::*;

    /// The pieces a stream of `messages` arrives in, as frames of at most `room` bytes from a
    /// sender that marks each frame beginning at a message start, and ends at the next message
    /// start each frame beginning inside a message.
    fn marked_pieces(messages: &[WireMessage], room: usize) -> Vec<Chunk> {
        let mut stream = Vec::new();
        let mut starts = Vec::new();
        for message in messages {
            starts.push(stream.len());
            message.encode(&mut stream);
        }
        let mut pieces = Vec::new();
        let mut offset = 0;
        while offset < stream.len() {
            let marked = starts.contains(&offset);
            let next_start = starts
                .iter()
                .copied()
                .find(|&start| start > offset)
                .unwrap_or(stream.len());
            let end = if marked {
                stream.len().min(offset + room)
            } else {
                next_start.min(offset + room)
            };
            pieces.push(chunk_marked(&stream, offset..end, marked));
            offset = end;
        }
        pieces
    }

    /// Splits each piece into parts of at most `max_length` bytes, as reads of that length do, only
    /// the first part keeping its mark.
    fn split_reads(pieces: Vec<Chunk>, max_length: usize) -> Vec<Chunk> {
        let mut split = Vec::new();
        for mut piece in pieces {
            while piece.bytes.len() > max_length {
                let head = piece.bytes.split_to(max_length);
                split.push(Chunk {
                    offset: piece.offset,
                    bytes: head,
                    marked: piece.marked,
                });
                piece.offset += max_length as u64;
                piece.marked = false;
            }
            split.push(piece);
        }
        split
    }

    /// A message of `command_id` with a payload of `size` bytes.
    fn message(command_id: u32, size: usize) -> WireMessage {
        WireMessage::success(1, command_id, 0, false, vec![command_id as u8; size])
    }

    fn resolve(assembler: &mut ParallelChunking, piece: Chunk) -> Vec<QuicMessage> {
        let mut messages = Vec::new();
        assembler
            .resolve_into(piece, &mut messages)
            .expect("piece accepted");
        messages
    }

    /// A long first message, whose header is in the first piece, then short ones behind it.
    fn long_then_short() -> Vec<WireMessage> {
        vec![
            message(1, 100),
            message(2, 20),
            message(3, 0),
            message(4, 20),
            message(5, 20),
        ]
    }

    #[test]
    fn later_messages_are_handed_on_before_a_withheld_header_arrives() {
        let pieces = marked_pieces(&long_then_short(), 64);
        let mut pieces = pieces.into_iter();
        let withheld = pieces.next().expect("a first piece");
        assert!(withheld.marked);
        let withheld_len = withheld.bytes.len() as u64;
        let (metrics, reported) = std::sync::mpsc::channel();
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, Some(metrics));

        let mut framed = Vec::new();
        for piece in pieces {
            framed.extend(resolve(&mut assembler, piece));
        }

        assert_eq!(command_ids(&framed), [2, 3, 4, 5]);
        let first_message_len = (COMMAND_HEADER_SIZE + 100) as u64;
        // The withheld message's chunk, and the withheld message itself, tracked past the open one.
        assert_eq!(
            assembler.held(),
            Held {
                bytes: first_message_len - withheld_len,
                chunks: 2,
            }
        );
        let pending: Vec<usize> = reported
            .try_iter()
            .filter_map(|metric| match metric {
                ChunkingMetric::PendingChunks(pending) => Some(pending),
                ChunkingMetric::Stall(_) => None,
            })
            .collect();
        assert_eq!(pending.last(), Some(&1));
    }

    #[test]
    fn a_withheld_header_completes_its_message_and_its_end_confirms_the_next_mark() {
        let messages = long_then_short();
        let pieces = marked_pieces(&messages, 64);
        let mut pieces = pieces.into_iter();
        let withheld = pieces.next().expect("a first piece");
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        for piece in pieces {
            resolve(&mut assembler, piece);
        }

        let framed = resolve(&mut assembler, withheld);

        assert_eq!(command_ids(&framed), [1]);
        assert_eq!(framed[0].payload.as_deref(), Some(&messages[0].payload[..]));
        assert_eq!(assembler.held(), Held::default());
        assert_eq!(assembler.tracked_messages(), 1);
    }

    #[test]
    fn a_mark_inside_a_message_whose_header_was_read_is_refused() {
        let mut stream = Vec::new();
        message(1, 100).encode(&mut stream);
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        resolve(&mut assembler, chunk_marked(&stream, 0..40, true));

        let refused = assembler.resolve_into(chunk_marked(&stream, 50..60, true), &mut Vec::new());

        assert!(matches!(
            refused,
            Err(FramingRefusal::MarkInsideMessage(50))
        ));
    }

    #[test]
    fn a_mark_inside_the_header_of_the_message_before_it_is_refused() {
        let mut stream = Vec::new();
        message(1, 100).encode(&mut stream);
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);

        let refused = assembler.resolve_into(chunk_marked(&stream, 4..20, true), &mut Vec::new());

        assert!(matches!(refused, Err(FramingRefusal::MarkInsideMessage(4))));
    }

    #[test]
    fn a_mark_too_close_before_the_next_mark_for_a_header_is_refused() {
        // Zeros read as the header of an empty message wherever a mark lands.
        let mut stream = Vec::new();
        WireMessage::success(1, 1, 0, false, vec![0; 400]).encode(&mut stream);
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        resolve(&mut assembler, chunk_marked(&stream, 300..310, true));

        let refused =
            assembler.resolve_into(chunk_marked(&stream, 295..300, true), &mut Vec::new());

        assert!(matches!(
            refused,
            Err(FramingRefusal::MarkInsideMessage(295))
        ));
    }

    #[test]
    fn a_message_whose_end_runs_past_the_next_mark_is_refused() {
        // Zeros read as the header of an empty message wherever the false mark lands.
        let mut stream = Vec::new();
        WireMessage::success(1, 1, 0, false, vec![0; 100]).encode(&mut stream);
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        resolve(&mut assembler, chunk_marked(&stream, 60..70, true));

        let refused = assembler.resolve_into(chunk_marked(&stream, 0..20, true), &mut Vec::new());

        assert!(matches!(
            refused,
            Err(FramingRefusal::MarkInsideMessage(60))
        ));
    }

    #[test]
    fn a_message_ending_too_close_before_the_next_mark_for_a_header_is_refused() {
        let mut stream = Vec::new();
        message(1, 100).encode(&mut stream);
        message(2, 10).encode(&mut stream);
        let end = COMMAND_HEADER_SIZE + 100;
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        resolve(
            &mut assembler,
            chunk_marked(&stream, end + 2..end + 10, true),
        );

        let refused = assembler.resolve_into(chunk_marked(&stream, 0..20, true), &mut Vec::new());

        assert!(
            matches!(refused, Err(FramingRefusal::MarkInsideMessage(mark)) if mark == end as u64 + 2)
        );
    }

    #[test]
    fn a_mark_at_the_start_of_a_tracked_message_changes_nothing() {
        let mut stream = Vec::new();
        message(1, 30).encode(&mut stream);
        message(2, 30).encode(&mut stream);
        let second_start = COMMAND_HEADER_SIZE + 30;
        let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, MAX_CHUNK, None);
        resolve(&mut assembler, chunk_marked(&stream, 0..20, true));
        assert_eq!(assembler.tracked_messages(), 1);

        // Bytes past the first message's end track the second message where the first one's
        // header says it starts.
        let framed = resolve(
            &mut assembler,
            chunk(&stream, second_start + 10..stream.len()),
        );
        assert!(framed.is_empty());
        assert_eq!(assembler.tracked_messages(), 2);

        let framed = resolve(
            &mut assembler,
            chunk_marked(&stream, second_start..second_start + 10, true),
        );
        assert_eq!(command_ids(&framed), [2]);
        assert_eq!(assembler.tracked_messages(), 2);

        let framed = resolve(&mut assembler, chunk(&stream, 20..second_start));
        assert_eq!(command_ids(&framed), [1]);
        assert_eq!(assembler.tracked_messages(), 1);
        assert_eq!(assembler.held(), Held::default());
    }

    /// Every message of every stream shape, framed from pieces arriving in every order the
    /// arrival patterns give, through pieces split by reads, and with every mark kept or dropped.
    #[test]
    fn marked_pieces_in_any_order_frame_every_message_once() {
        for v4 in [false, true] {
            let messages = mixed_stream(v4);
            let expected: Vec<Flat> = {
                let mut expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();
                expected.sort();
                expected
            };
            for room in [5, 16, 37, 64, 300, 4096] {
                for max_length in [3, 11, usize::MAX] {
                    let pieces = marked_pieces(&messages, room);
                    let pieces = split_reads(pieces, max_length);
                    for arrival in ARRIVALS {
                        let mut ordered = duplicate(&pieces);
                        reorder(&mut ordered, arrival);
                        assert_frames_every_message(
                            header_size(v4),
                            ordered,
                            &expected,
                            &format!("v4 {v4}, room {room}, reads of {max_length}, {arrival:?}"),
                        );
                    }
                    for seed in 0..8 {
                        let mut shuffled = duplicate(&pieces);
                        shuffle(&mut Chaos::new(seed), &mut shuffled);
                        assert_frames_every_message(
                            header_size(v4),
                            shuffled,
                            &expected,
                            &format!("v4 {v4}, room {room}, reads of {max_length}, seed {seed}"),
                        );
                    }
                }
            }
        }
    }

    /// Every order of a few pieces, each mark carried or dropped, as a receiver that defragmented
    /// its buffers keeps only some of them.
    #[test]
    fn every_order_of_a_few_marked_pieces_frames_every_message_once() {
        let messages = vec![
            message(1, 30),
            message(2, 0),
            message(3, 12),
            message(4, 40),
        ];
        let expected: Vec<Flat> = {
            let mut expected: Vec<Flat> = messages.iter().map(flatten_expected).collect();
            expected.sort();
            expected
        };
        let pieces = marked_pieces(&messages, 24);
        let marked: Vec<usize> = (0..pieces.len())
            .filter(|&index| pieces[index].marked)
            .collect();
        let mut order: Vec<usize> = (0..pieces.len()).collect();
        for kept in 0..1usize << marked.len() {
            let mut kept_pieces = duplicate(&pieces);
            for (bit, &index) in marked.iter().enumerate() {
                kept_pieces[index].marked = kept & (1 << bit) != 0;
            }
            for_each_permutation(&mut order, &mut |order| {
                let ordered = order
                    .iter()
                    .map(|&index| copy(&kept_pieces[index]))
                    .collect();
                assert_frames_every_message(
                    COMMAND_HEADER_SIZE,
                    ordered,
                    &expected,
                    &format!("marks kept {kept:b}, order {order:?}"),
                );
            });
        }
    }

    /// Calls `visit` with each permutation of `items`, which it leaves as it found them.
    fn for_each_permutation(items: &mut [usize], visit: &mut impl FnMut(&[usize])) {
        fn permute(items: &mut [usize], fixed: usize, visit: &mut impl FnMut(&[usize])) {
            if fixed == items.len() {
                visit(items);
                return;
            }
            for index in fixed..items.len() {
                items.swap(fixed, index);
                permute(items, fixed + 1, visit);
                items.swap(fixed, index);
            }
        }
        permute(items, 0, visit);
    }

    fn assert_frames_every_message(
        header_size: usize,
        pieces: Vec<Chunk>,
        expected: &[Flat],
        case: &str,
    ) {
        let mut assembler = ParallelChunking::new(header_size, MAX_CHUNK, None);
        let mut framed = Vec::new();
        for piece in pieces {
            if let Err(refusal) = assembler.resolve_into(piece, &mut framed) {
                panic!("{case}: refused {refusal:?}");
            }
        }
        let mut framed: Vec<Flat> = framed.iter().map(flatten_actual).collect();
        framed.sort();
        assert_same_messages(&framed, expected, case);
        assert_eq!(assembler.held(), Held::default(), "{case}: held");
        assert_eq!(assembler.tracked_messages(), 1, "{case}: tracked");
    }

    fn chunk_marked(stream: &[u8], range: std::ops::Range<usize>, marked: bool) -> Chunk {
        Chunk {
            marked,
            ..chunk(stream, range)
        }
    }
}
