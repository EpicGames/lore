//! Marked stream frames between the endpoints of a test pair: what each side sends for the
//! acceptance each side announces, how a frame of unaccepted type closes the connection, and how
//! lost data is marked when it is retransmitted.
//!
//! LORE: not upstream. Re-apply this module with `TransportConfig::accept_marked_stream_frames`
//! when re-vendoring.

use super::*;

/// The size of each message's header, which carries no meaning here.
const HEADER: usize = 8;

/// A test pair whose client accepts marked stream frames where `client_accepts`, and whose server
/// does where `server_accepts`. Neither side discovers a larger packet size, so a message's bytes
/// fall into packets in the same way on every run.
fn pair_accepting(client_accepts: bool, server_accepts: bool) -> (Pair, ClientConfig) {
    let server = ServerConfig {
        transport: Arc::new(transport_accepting(server_accepts)),
        ..server_config()
    };
    let mut client = client_config();
    client.transport_config(Arc::new(transport_accepting(client_accepts)));
    (Pair::new(Default::default(), server), client)
}

fn transport_accepting(accepts: bool) -> TransportConfig {
    let mut transport = TransportConfig::default();
    transport.mtu_discovery_config(None);
    if accepts {
        transport.accept_marked_stream_frames();
    }
    transport
}

/// The chunks of messages with payloads of `sizes`, each a header and a payload, filled with the
/// message's index, and the index of each header among them.
fn messages(sizes: &[usize]) -> (Vec<Bytes>, Vec<usize>) {
    let mut chunks = Vec::new();
    let mut starts = Vec::new();
    for (index, &size) in sizes.iter().enumerate() {
        starts.push(chunks.len());
        chunks.push(Bytes::from(vec![index as u8; HEADER]));
        chunks.push(Bytes::from(vec![index as u8; size]));
    }
    (chunks, starts)
}

/// Every chunk the stream holds, read without ordering.
fn read_chunks(recv: &mut RecvStream<'_>) -> Vec<Chunk> {
    let mut chunks = recv.read(false).unwrap();
    let mut read = Vec::new();
    while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
        read.push(chunk);
    }
    let _ = chunks.finalize();
    read
}

/// The bytes of `chunks` in stream order.
fn stream_bytes(mut chunks: Vec<Chunk>) -> Vec<u8> {
    chunks.sort_by_key(|chunk| chunk.offset);
    let mut bytes = Vec::new();
    for chunk in chunks {
        assert_eq!(chunk.offset, bytes.len() as u64);
        bytes.extend_from_slice(&chunk.bytes);
    }
    bytes
}

/// The offsets of the marked chunks among `chunks`, ascending.
fn marked_offsets(chunks: &[Chunk]) -> Vec<u64> {
    let mut marked: Vec<u64> = chunks
        .iter()
        .filter(|chunk| chunk.marked)
        .map(|chunk| chunk.offset)
        .collect();
    marked.sort_unstable();
    marked
}

/// Writes the messages of `sizes` from the client on a new stream, and the same messages back
/// from the server, delivering both, and returns the stream and the chunks each side read.
fn exchange_messages(
    pair: &mut Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
    sizes: &[usize],
) -> (StreamId, Vec<Chunk>, Vec<Chunk>) {
    let (chunks, starts) = messages(sizes);
    let s = pair.client_streams(client_ch).open(Dir::Bi).unwrap();
    pair.client_send(client_ch, s)
        .write_message_chunks(&mut chunks.clone(), starts.iter().copied())
        .unwrap();
    pair.drive();
    assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);
    let server_read = read_chunks(&mut pair.server_recv(server_ch, s));

    pair.server_send(server_ch, s)
        .write_message_chunks(&mut chunks.clone(), starts.iter().copied())
        .unwrap();
    pair.drive();
    let client_read = read_chunks(&mut pair.client_recv(client_ch, s));
    (s, server_read, client_read)
}

fn concatenated(chunks: &[Bytes]) -> Vec<u8> {
    chunks
        .iter()
        .flat_map(|chunk| chunk.iter().copied())
        .collect()
}

#[test]
fn marked_frames_go_both_ways_when_both_sides_accept_them() {
    let _guard = subscribe();
    let (mut pair, client_config) = pair_accepting(true, true);
    let (client_ch, server_ch) = pair.connect_with(client_config);
    // Three messages take three packets. The first packet's frame is marked at the first message
    // start, the second packet begins inside the second message, so its frame ends at the third
    // message start, where a marked frame carries on.
    let sizes = [1000, 1000, 1000];
    let (sent, _) = messages(&sizes);

    let (_, server_read, client_read) = exchange_messages(&mut pair, client_ch, server_ch, &sizes);

    for read in [&server_read, &client_read] {
        assert_eq!(marked_offsets(read).first(), Some(&0));
    }
    assert_eq!(stream_bytes(server_read), concatenated(&sent));
    assert_eq!(stream_bytes(client_read), concatenated(&sent));
    for stats in [
        pair.client_conn_mut(client_ch).stats(),
        pair.server_conn_mut(server_ch).stats(),
    ] {
        assert_eq!(stats.frame_tx.marked_stream, 2);
        assert_eq!(stats.frame_rx.marked_stream, 2);
    }
}

/// Exchanges messages where only one side accepts marked stream frames, and checks that neither
/// sends one and both read every message.
fn only_plain_frames_go_either_way(client_accepts: bool, server_accepts: bool) {
    let _guard = subscribe();
    let (mut pair, client_config) = pair_accepting(client_accepts, server_accepts);
    let (client_ch, server_ch) = pair.connect_with(client_config);
    let sizes = [1000, 1000, 1000];
    let (sent, _) = messages(&sizes);

    let (_, server_read, client_read) = exchange_messages(&mut pair, client_ch, server_ch, &sizes);

    assert!(marked_offsets(&server_read).is_empty());
    assert!(marked_offsets(&client_read).is_empty());
    assert_eq!(stream_bytes(server_read), concatenated(&sent));
    assert_eq!(stream_bytes(client_read), concatenated(&sent));
    for stats in [
        pair.client_conn_mut(client_ch).stats(),
        pair.server_conn_mut(server_ch).stats(),
    ] {
        assert_eq!(stats.frame_tx.marked_stream, 0);
        assert_eq!(stats.frame_rx.marked_stream, 0);
        assert!(stats.frame_rx.stream > 0);
    }
}

#[test]
fn a_client_that_does_not_accept_marked_frames_exchanges_plain_frames() {
    only_plain_frames_go_either_way(false, true);
}

#[test]
fn a_server_that_does_not_accept_marked_frames_exchanges_plain_frames() {
    only_plain_frames_go_either_way(true, false);
}

#[test]
fn a_marked_frame_to_a_peer_that_does_not_accept_them_closes_with_a_frame_encoding_error() {
    let _guard = subscribe();
    let (mut pair, client_config) = pair_accepting(true, false);
    let (client_ch, server_ch) = pair.connect_with(client_config);
    pair.client_conn_mut(client_ch)
        .send_marked_stream_frames_to_any_peer();

    let (mut chunks, starts) = messages(&[100]);
    let s = pair.client_streams(client_ch).open(Dir::Bi).unwrap();
    pair.client_send(client_ch, s)
        .write_message_chunks(&mut chunks, starts.iter().copied())
        .unwrap();
    pair.drive();

    let server_lost = std::iter::from_fn(|| pair.server_conn_mut(server_ch).poll()).find_map(
        |event| match event {
            Event::ConnectionLost { reason } => Some(reason),
            _ => None,
        },
    );
    assert_matches!(
        server_lost,
        Some(ConnectionError::TransportError(TransportError { code, .. }))
            if code == TransportErrorCode::FRAME_ENCODING_ERROR
    );
    let client_lost = std::iter::from_fn(|| pair.client_conn_mut(client_ch).poll()).find_map(
        |event| match event {
            Event::ConnectionLost { reason } => Some(reason),
            _ => None,
        },
    );
    assert_matches!(
        client_lost,
        Some(ConnectionError::ConnectionClosed(close))
            if close.error_code == TransportErrorCode::FRAME_ENCODING_ERROR
    );
}

#[test]
fn a_lost_marked_frame_is_retransmitted_marked() {
    let _guard = subscribe();
    let (mut pair, client_config) = pair_accepting(true, true);
    let (client_ch, server_ch) = pair.connect_with(client_config);

    let (mut chunks, starts) = messages(&[100, 100]);
    let sent = concatenated(&chunks);
    let s = pair.client_streams(client_ch).open(Dir::Bi).unwrap();
    pair.client_send(client_ch, s)
        .write_message_chunks(&mut chunks, starts.iter().copied())
        .unwrap();
    pair.drive_client();
    pair.server.inbound.clear();
    pair.drive();

    assert!(pair.client_conn_mut(client_ch).stats().path.lost_packets > 0);
    assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);
    let read = read_chunks(&mut pair.server_recv(server_ch, s));
    assert_eq!(marked_offsets(&read), [0]);
    assert_eq!(stream_bytes(read), sent);
}

#[test]
fn a_retransmitted_range_beginning_inside_a_message_is_cut_at_the_next_message_start() {
    let _guard = subscribe();
    let (mut pair, client_config) = pair_accepting(true, true);
    let (client_ch, server_ch) = pair.connect_with(client_config);

    // The first message fills the first packet and runs into the second, which carries the rest
    // of it in one frame and the second message in a marked frame. Losing the second packet
    // queues both frames' data as one range for retransmission, beginning inside the first
    // message.
    let sizes = [1500, 100];
    let (mut chunks, starts) = messages(&sizes);
    let sent = concatenated(&chunks);
    let s = pair.client_streams(client_ch).open(Dir::Bi).unwrap();
    pair.client_send(client_ch, s)
        .write_message_chunks(&mut chunks, starts.iter().copied())
        .unwrap();
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 2);
    pair.server.inbound.pop_back();
    pair.drive();

    assert!(pair.client_conn_mut(client_ch).stats().path.lost_packets > 0);
    // The first packet's frame, and the retransmitted frame at the second message start, which
    // was lost with the frame marked there in the second packet.
    assert_eq!(
        pair.server_conn_mut(server_ch)
            .stats()
            .frame_rx
            .marked_stream,
        2
    );
    assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);
    let read = read_chunks(&mut pair.server_recv(server_ch, s));
    assert_eq!(stream_bytes(read), sent);
}
