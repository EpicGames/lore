// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A UDP socket for a test's QUIC client that holds back the datagrams it sends until the test
//! sends or discards them, to arrange what a peer receives and in what order.

use std::fmt;
use std::io;
use std::io::IoSliceMut;
use std::net::SocketAddr;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use quinn::AsyncUdpSocket;
use quinn::Runtime;
use quinn::TokioRuntime;
use quinn::UdpPoller;
use quinn::udp::RecvMeta;
use quinn::udp::Transmit;

/// The size above which a [`HoldingSocket`] holds a datagram. Acknowledgements are far smaller,
/// and a packet filling a datagram of the smallest size QUIC allows, 1200 bytes, far larger.
pub const DATA_PACKET: usize = 600;

/// A UDP socket for a test's QUIC client that, once [`Self::hold`] is called, holds each datagram
/// longer than [`DATA_PACKET`] bytes it is asked to send, until the test sends it with
/// [`Self::send`], discards it with [`Self::discard`], or sends every datagram still held with
/// [`Self::release`]. Shorter datagrams always pass: acknowledgements, and data packets too, such
/// as the end of a burst, so a test sizes the data packets it means to hold past
/// [`DATA_PACKET`]. A test turns off the client's MTU discovery, whose probes are longer than
/// [`DATA_PACKET`] and would be held among its data packets. Data the client sends again, once it declares a packet lost, can be cut at a
/// packet's end and its rest sent in a datagram short enough to pass, so a test whose data must
/// stay held keeps the client from declaring packets lost, with its packet and time thresholds. A
/// held datagram is named by its position among those held since the first [`Self::hold`], from
/// zero. The socket takes one packet per transmit, so each held datagram is one packet.
pub struct HoldingSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    holding: parking_lot::Mutex<Holding>,
}

#[derive(Debug, Default)]
struct Holding {
    on: bool,
    /// Each datagram held since the first [`HoldingSocket::hold`], with its destination, or `None`
    /// once sent or discarded.
    packets: Vec<Option<(SocketAddr, Vec<u8>)>>,
}

impl fmt::Debug for HoldingSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HoldingSocket")
            .field("holding", &*self.holding.lock())
            .finish()
    }
}

impl HoldingSocket {
    /// A socket on an unused port of the IPv4 loopback address, registered with the current tokio
    /// runtime.
    pub fn bind_loopback() -> io::Result<Arc<Self>> {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
        Ok(Arc::new(Self {
            inner: TokioRuntime.wrap_udp_socket(socket)?,
            holding: parking_lot::Mutex::default(),
        }))
    }

    /// Holds each datagram longer than [`DATA_PACKET`] bytes sent from now on.
    pub fn hold(&self) {
        self.holding.lock().on = true;
    }

    /// How many datagrams have been held since the first [`Self::hold`], whether sent or discarded
    /// since or not.
    pub fn held(&self) -> usize {
        self.holding.lock().packets.len()
    }

    /// Waits until [`Self::held`] reaches `datagrams`.
    pub async fn until_held(&self, datagrams: usize) {
        while self.held() < datagrams {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Sends, in order and at once, the datagrams at `positions` still held. Panics where
    /// `positions` runs past the datagrams held.
    pub fn send(&self, positions: Range<usize>) -> io::Result<()> {
        let packets: Vec<_> = self.holding.lock().packets[positions]
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        self.send_now(&packets)
    }

    /// Discards the datagrams at `positions`, as if lost on the way. Panics where `positions` runs
    /// past the datagrams held.
    pub fn discard(&self, positions: Range<usize>) {
        self.holding.lock().packets[positions].fill(None);
    }

    /// Sends every datagram still held, and lets every later one through.
    pub fn release(&self) -> io::Result<()> {
        let packets: Vec<_> = {
            let mut holding = self.holding.lock();
            holding.on = false;
            holding
                .packets
                .iter_mut()
                .filter_map(Option::take)
                .collect()
        };
        self.send_now(&packets)
    }

    fn send_now(&self, packets: &[(SocketAddr, Vec<u8>)]) -> io::Result<()> {
        packets.iter().try_for_each(|(destination, contents)| {
            self.inner.try_send(&Transmit {
                destination: *destination,
                ecn: None,
                contents,
                segment_size: None,
                src_ip: None,
            })
        })
    }
}

impl AsyncUdpSocket for HoldingSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        {
            let mut holding = self.holding.lock();
            if holding.on && transmit.contents.len() > DATA_PACKET {
                holding
                    .packets
                    .push(Some((transmit.destination, transmit.contents.to_vec())));
                return Ok(());
            }
        }
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}
