/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Datagram transport under one DTLS association.
//!
//! [`AsyncDatagram`] is the poll interface. A UDP socket implements it with
//! `sendmmsg` / `recvmmsg` where the platform has those calls. Any other
//! packet source implements [`AsyncDatagram::poll_send`] and
//! [`AsyncDatagram::poll_recv`]; the batch methods then move one datagram at
//! a time.

use std::io;
use std::net::SocketAddr;
use std::task::{Context, Poll};

use openssl::ssl::{DgramIn, DgramOut, PollDescriptor};

/// One DTLS association's packet source.
///
/// `poll_send` and `poll_recv` move one datagram. `Pending` means the
/// caller should wait and poll again; the waker on `cx` is registered.
/// A connected transport, including a connected UDP socket, reports
/// [`AsyncDatagram::is_connected`] so outbound records do not need a peer.
pub trait AsyncDatagram {
    fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        data: &[u8],
        peer: Option<SocketAddr>,
    ) -> Poll<io::Result<usize>>;

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, Option<SocketAddr>)>>;

    /// Send `slots` in order. The default sends one datagram at a time.
    fn poll_send_batch(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [DgramOut<'_>],
    ) -> Poll<io::Result<usize>> {
        let mut sent = 0;
        for slot in slots {
            match self.poll_send(cx, slot.data, slot.peer) {
                Poll::Ready(Ok(0)) => break,
                Poll::Ready(Ok(n)) if n == slot.data.len() => sent += 1,
                Poll::Ready(Ok(_)) if sent == 0 => {
                    return Poll::Ready(Err(io::Error::other(
                        "dtls datagram was truncated on send",
                    )));
                }
                Poll::Ready(Ok(_)) => break,
                Poll::Ready(Err(_err)) if sent > 0 => break,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending if sent > 0 => break,
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(sent))
    }

    /// Receive into `slots`. Datagrams that do not fit the next slot are
    /// returned in [`RecvBatch::overflow`], in order.
    fn poll_recv_batch(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [DgramIn<'_>],
    ) -> Poll<io::Result<RecvBatch>> {
        if slots.is_empty() {
            return Poll::Ready(Ok(RecvBatch::from_parts(0, Vec::new())));
        }
        match self.poll_recv(cx, slots[0].buf) {
            Poll::Ready(Ok((len, peer))) => {
                slots[0].len = len;
                slots[0].peer = peer;
                Poll::Ready(Ok(RecvBatch::one()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => Poll::Pending,
        }
    }

    /// `true` when `poll_send` already knows the peer and `peer` may be `None`.
    fn is_connected(&self) -> bool {
        false
    }

    /// Descriptor OpenSSL reports for one direction.
    ///
    /// `write` is false for the read descriptor and true for the write
    /// descriptor. The two may be different handles. `None` leaves that
    /// control unanswered. A socket reports its native handle; any other
    /// pollable object uses [`PollDescriptor::Custom`].
    fn poll_descriptor(&self, write: bool) -> Option<PollDescriptor> {
        let _ = write;
        None
    }
}

/// Result of [`AsyncDatagram::poll_recv_batch`].
#[derive(Debug)]
pub struct RecvBatch {
    pub(crate) count: usize,
    pub(crate) overflow: Vec<(Vec<u8>, Option<SocketAddr>)>,
}

impl RecvBatch {
    /// `count` datagrams were written into the front of the slot slice.
    /// `overflow` holds later datagrams that did not fit, in receive order.
    pub fn from_parts(count: usize, overflow: Vec<(Vec<u8>, Option<SocketAddr>)>) -> Self {
        RecvBatch { count, overflow }
    }

    pub(crate) fn one() -> Self {
        RecvBatch {
            count: 1,
            overflow: Vec::new(),
        }
    }
}
