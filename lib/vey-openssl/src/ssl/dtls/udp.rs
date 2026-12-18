/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Connected or unconnected UDP batching for the DTLS BIO.
//!
//! One `poll_send` / `poll_recv` is one `sendmmsg` / `recvmmsg` where the
//! platform has it. A peeked datagram stays in `cached` until a non-peek read
//! consumes it, so the BIO does not depend on `MSG_PEEK` clearing tokio
//! readiness.

use std::io::{self, IoSlice, IoSliceMut};
use std::net::SocketAddr;
use std::task::{Context, Poll};

use tokio::net::UdpSocket;

use vey_io_sys::udp::{RecvMsgHdr, SendMsgHdr};

use super::DtlsBatchStats;

/// OpenSSL caps one `BIO_sendmmsg` / `BIO_recvmmsg` translation at this size.
#[cfg(dtls_batch)]
pub(crate) const DTLS_BIO_MAX_MSGS: usize = 64;

const DEFAULT_MTU: u32 = 1200;

pub(crate) struct OutSlot<'a> {
    pub data: &'a [u8],
    pub peer: Option<SocketAddr>,
}

pub(crate) struct InSlot<'a> {
    pub buf: &'a mut [u8],
    pub len: usize,
    pub peer: Option<SocketAddr>,
}

struct CachedDatagram {
    data: Vec<u8>,
    peer: Option<SocketAddr>,
}

enum PeekOutcome {
    Empty,
    Packet {
        len: usize,
        peer: Option<SocketAddr>,
    },
    Err(io::Error),
    Pending,
}

pub(crate) struct BatchIo {
    socket: UdpSocket,
    mtu: u32,
    peek_mode: bool,
    would_block: bool,
    last_error: Option<io::Error>,
    waker: Option<std::task::Waker>,
    cached: Option<CachedDatagram>,
    stats: DtlsBatchStats,
}

impl BatchIo {
    pub(crate) fn new(socket: UdpSocket) -> Self {
        BatchIo {
            socket,
            mtu: DEFAULT_MTU,
            peek_mode: false,
            would_block: false,
            last_error: None,
            waker: None,
            cached: None,
            stats: DtlsBatchStats::default(),
        }
    }

    pub(crate) fn mtu(&self) -> u32 {
        self.mtu
    }

    pub(crate) fn set_mtu(&mut self, mtu: u32) {
        self.mtu = mtu;
    }

    pub(crate) fn set_peek_mode(&mut self, enabled: bool) {
        self.peek_mode = enabled;
    }

    pub(crate) fn would_block(&self) -> bool {
        self.would_block
    }

    pub(crate) fn clear_would_block(&mut self) {
        self.would_block = false;
    }

    pub(crate) fn take_error(&mut self) -> Option<io::Error> {
        self.last_error.take()
    }

    pub(crate) fn stats(&self) -> DtlsBatchStats {
        self.stats
    }

    pub(crate) fn set_waker(&mut self, waker: &std::task::Waker) {
        match &self.waker {
            Some(current) if current.will_wake(waker) => {}
            _ => self.waker = Some(waker.clone()),
        }
    }

    pub(crate) fn copy_waker(&self) -> Option<std::task::Waker> {
        self.waker.clone()
    }

    #[cfg(unix)]
    pub(crate) fn as_raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.socket.as_raw_fd()
    }

    /// Send `slots` in one batch. `batch_api` selects which stat counter moves.
    pub(crate) fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [OutSlot<'_>],
        batch_api: bool,
    ) -> Poll<io::Result<usize>> {
        self.would_block = false;
        if slots.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let connected = self.socket.peer_addr().is_ok();
        if connected {
            for slot in slots.iter_mut() {
                slot.peer = None;
            }
        }

        match self.drive_send(cx, slots) {
            Poll::Ready(Ok(n)) => {
                self.note_send(batch_api, n);
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => {
                self.last_error = Some(io::Error::new(e.kind(), e.to_string()));
                Poll::Ready(Err(e))
            }
            Poll::Pending => {
                self.would_block = true;
                Poll::Pending
            }
        }
    }

    pub(crate) fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [InSlot<'_>],
        batch_api: bool,
    ) -> Poll<io::Result<usize>> {
        self.would_block = false;
        if slots.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let mut filled = 0;
        if self.take_cached_into(&mut slots[0])? {
            filled = 1;
            if self.peek_mode {
                return Poll::Ready(Ok(1));
            }
        }

        if self.peek_mode {
            if filled == 1 {
                self.note_recv(batch_api, 1);
                return Poll::Ready(Ok(1));
            }
            return self.peek_one(cx, &mut slots[0], batch_api);
        }

        if filled == slots.len() {
            self.note_recv(batch_api, filled);
            return Poll::Ready(Ok(filled));
        }

        match self.drive_recv(cx, &mut slots[filled..]) {
            Poll::Ready(Ok(n)) => {
                filled += n;
                self.note_recv(batch_api, n);
                Poll::Ready(Ok(filled))
            }
            Poll::Ready(Err(_e)) if filled > 0 => Poll::Ready(Ok(filled)),
            Poll::Ready(Err(e)) => {
                self.last_error = Some(io::Error::new(e.kind(), e.to_string()));
                Poll::Ready(Err(e))
            }
            Poll::Pending if filled > 0 => Poll::Ready(Ok(filled)),
            Poll::Pending => {
                self.would_block = true;
                Poll::Pending
            }
        }
    }

    fn take_cached_into(&mut self, slot: &mut InSlot<'_>) -> io::Result<bool> {
        let Some(packet) = self.cached.as_ref() else {
            return Ok(false);
        };
        if slot.buf.len() < packet.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dtls udp receive buffer is smaller than the datagram",
            ));
        }
        let data = packet.data.clone();
        let peer = packet.peer;
        slot.buf[..data.len()].copy_from_slice(&data);
        slot.len = data.len();
        slot.peer = peer;
        if !self.peek_mode {
            self.cached = None;
        }
        Ok(true)
    }

    fn peek_one(
        &mut self,
        cx: &mut Context<'_>,
        slot: &mut InSlot<'_>,
        batch_api: bool,
    ) -> Poll<io::Result<usize>> {
        let mut buf = vec![0u8; slot.buf.len()];
        let outcome = {
            let mut one = [InSlot {
                buf: buf.as_mut_slice(),
                len: 0,
                peer: None,
            }];
            match self.drive_recv(cx, &mut one) {
                Poll::Ready(Ok(0)) => PeekOutcome::Empty,
                Poll::Ready(Ok(_)) => PeekOutcome::Packet {
                    len: one[0].len,
                    peer: one[0].peer,
                },
                Poll::Ready(Err(e)) => PeekOutcome::Err(e),
                Poll::Pending => PeekOutcome::Pending,
            }
        };
        match outcome {
            PeekOutcome::Empty => Poll::Ready(Ok(0)),
            PeekOutcome::Packet { len, peer } => {
                slot.buf[..len].copy_from_slice(&buf[..len]);
                slot.len = len;
                slot.peer = peer;
                self.cached = Some(CachedDatagram {
                    data: buf[..len].to_vec(),
                    peer,
                });
                self.note_recv(batch_api, 1);
                Poll::Ready(Ok(1))
            }
            PeekOutcome::Err(e) => {
                let kind = e.kind();
                self.last_error = Some(io::Error::new(kind, e.to_string()));
                Poll::Ready(Err(e))
            }
            PeekOutcome::Pending => {
                self.would_block = true;
                Poll::Pending
            }
        }
    }

    fn drive_send(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [OutSlot<'_>],
    ) -> Poll<io::Result<usize>> {
        loop {
            match send_batch(&self.socket, slots) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    match self.socket.poll_send_ready(cx) {
                        Poll::Ready(Ok(())) => continue,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn drive_recv(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [InSlot<'_>],
    ) -> Poll<io::Result<usize>> {
        if slots.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            match recv_batch(&self.socket, slots) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    match self.socket.poll_recv_ready(cx) {
                        Poll::Ready(Ok(())) => continue,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn note_send(&mut self, batch_api: bool, msgs: usize) {
        if msgs == 0 {
            return;
        }
        if batch_api {
            self.stats.sendmmsg_calls += 1;
            self.stats.sendmmsg_max_msgs = self.stats.sendmmsg_max_msgs.max(msgs);
        } else {
            self.stats.write_calls += 1;
        }
    }

    fn note_recv(&mut self, batch_api: bool, msgs: usize) {
        if msgs == 0 {
            return;
        }
        if batch_api {
            self.stats.recvmmsg_calls += 1;
            self.stats.recvmmsg_max_msgs = self.stats.recvmmsg_max_msgs.max(msgs);
        } else {
            self.stats.read_calls += 1;
        }
    }
}

fn send_batch(socket: &UdpSocket, slots: &mut [OutSlot<'_>]) -> io::Result<usize> {
    let mut hdrs: Vec<SendMsgHdr<'_, 1>> = slots
        .iter()
        .map(|slot| SendMsgHdr::new([IoSlice::new(slot.data)], slot.peer))
        .collect();
    let count = platform_send(socket, &mut hdrs)?;
    if count == 0 {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    let mut accepted = 0;
    for (hdr, slot) in hdrs.iter().zip(slots.iter()).take(count) {
        if hdr.n_send != slot.data.len() {
            break;
        }
        accepted += 1;
    }
    if accepted == 0 {
        return Err(io::Error::other("dtls udp datagram was truncated on send"));
    }
    Ok(accepted)
}

fn recv_batch(socket: &UdpSocket, slots: &mut [InSlot<'_>]) -> io::Result<usize> {
    let meta = {
        let mut hdrs: Vec<RecvMsgHdr<'_, 1>> = slots
            .iter_mut()
            .map(|slot| RecvMsgHdr::new([IoSliceMut::new(slot.buf)]))
            .collect();
        let count = platform_recv(socket, &mut hdrs)?;
        hdrs.into_iter()
            .take(count)
            .map(|hdr| (hdr.n_recv, hdr.src_addr()))
            .collect::<Vec<_>>()
    };
    for (slot, (len, peer)) in slots.iter_mut().zip(meta.iter()) {
        if *len > slot.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dtls udp datagram exceeds the receive buffer",
            ));
        }
        slot.len = *len;
        slot.peer = *peer;
    }
    if meta.is_empty() {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    Ok(meta.len())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
))]
fn platform_send(socket: &UdpSocket, hdrs: &mut [SendMsgHdr<'_, 1>]) -> io::Result<usize> {
    vey_io_sys::udp::with_sendmmsg_buf(hdrs, |hdrs, msgvec| {
        let count = vey_io_sys::udp::sendmmsg(socket, msgvec)?;
        for (hdr, msg) in hdrs.iter_mut().zip(msgvec.iter()).take(count) {
            hdr.n_send = msg.msg_len as usize;
        }
        Ok(count)
    })
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
))]
fn platform_recv(socket: &UdpSocket, hdrs: &mut [RecvMsgHdr<'_, 1>]) -> io::Result<usize> {
    vey_io_sys::udp::with_recvmmsg_buf(hdrs, |hdrs, msgvec| {
        let count = vey_io_sys::udp::recvmmsg(socket, msgvec)?;
        for (hdr, msg) in hdrs.iter_mut().zip(msgvec.iter()).take(count) {
            if msg.msg_hdr.msg_flags & libc::MSG_TRUNC != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "dtls udp datagram was truncated",
                ));
            }
            hdr.n_recv = msg.msg_len as usize;
        }
        Ok(count)
    })
}

#[cfg(target_os = "macos")]
fn platform_send(socket: &UdpSocket, hdrs: &mut [SendMsgHdr<'_, 1>]) -> io::Result<usize> {
    vey_io_sys::udp::with_sendmsg_x_buf(hdrs, |hdrs, msgvec| {
        let count = vey_io_sys::udp::sendmsg_x(socket, msgvec)?;
        for hdr in hdrs.iter_mut().take(count) {
            hdr.n_send = hdr.iov.iter().map(|iov| iov.len()).sum();
        }
        Ok(count)
    })
}

#[cfg(target_os = "macos")]
fn platform_recv(socket: &UdpSocket, hdrs: &mut [RecvMsgHdr<'_, 1>]) -> io::Result<usize> {
    vey_io_sys::udp::with_recvmsg_x_buf(hdrs, |hdrs, msgvec| {
        let count = vey_io_sys::udp::recvmsg_x(socket, msgvec)?;
        for (hdr, msg) in hdrs.iter_mut().zip(msgvec.iter()).take(count) {
            hdr.n_recv = msg.msg_datalen;
        }
        Ok(count)
    })
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
    target_os = "macos",
)))]
fn platform_send(socket: &UdpSocket, hdrs: &mut [SendMsgHdr<'_, 1>]) -> io::Result<usize> {
    let mut sent = 0;
    for hdr in hdrs.iter_mut() {
        let mut msg = unsafe { hdr.to_msghdr() };
        match vey_io_sys::udp::sendmsg(socket, &mut msg) {
            Ok(n) => {
                hdr.n_send = n;
                sent += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && sent > 0 => return Ok(sent),
            Err(e) => return Err(e),
        }
    }
    Ok(sent)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
    target_os = "macos",
)))]
fn platform_recv(socket: &UdpSocket, hdrs: &mut [RecvMsgHdr<'_, 1>]) -> io::Result<usize> {
    let mut got = 0;
    for hdr in hdrs.iter_mut() {
        let mut control = vey_io_sys::udp::RecvAncillaryBuffer::new();
        let mut msg = unsafe { hdr.to_msghdr(&mut control) };
        match vey_io_sys::udp::recvmsg(socket, &mut msg) {
            Ok(n) => {
                hdr.n_recv = n;
                got += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && got > 0 => return Ok(got),
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;

    async fn connected_pair() -> (BatchIo, BatchIo) {
        let left = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let right = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        left.connect(right.local_addr().unwrap()).await.unwrap();
        right.connect(left.local_addr().unwrap()).await.unwrap();
        (BatchIo::new(left), BatchIo::new(right))
    }

    #[tokio::test]
    async fn one_syscall_moves_three_datagrams() {
        let (mut sender, mut receiver) = connected_pair().await;
        let first = b"one";
        let second = b"two";
        let third = b"three";
        let n = poll_fn(|cx| {
            sender.poll_send(
                cx,
                &mut [
                    OutSlot {
                        data: first,
                        peer: None,
                    },
                    OutSlot {
                        data: second,
                        peer: None,
                    },
                    OutSlot {
                        data: third,
                        peer: None,
                    },
                ],
                true,
            )
        })
        .await
        .unwrap();
        assert_eq!(n, 3);
        assert_eq!(sender.stats().sendmmsg_calls, 1);
        assert_eq!(sender.stats().sendmmsg_max_msgs, 3);

        let mut a = [0u8; 8];
        let mut b = [0u8; 8];
        let mut c = [0u8; 8];
        let n = poll_fn(|cx| {
            receiver.poll_recv(
                cx,
                &mut [
                    InSlot {
                        buf: &mut a,
                        len: 0,
                        peer: None,
                    },
                    InSlot {
                        buf: &mut b,
                        len: 0,
                        peer: None,
                    },
                    InSlot {
                        buf: &mut c,
                        len: 0,
                        peer: None,
                    },
                ],
                true,
            )
        })
        .await
        .unwrap();
        assert_eq!(n, 3);
        assert_eq!(&a[..3], b"one");
        assert_eq!(&b[..3], b"two");
        assert_eq!(&c[..5], b"three");
        assert_eq!(receiver.stats().recvmmsg_calls, 1);
        assert_eq!(receiver.stats().recvmmsg_max_msgs, 3);
    }

    #[tokio::test]
    async fn peek_returns_the_same_datagram_until_consumed() {
        let (mut sender, mut receiver) = connected_pair().await;
        poll_fn(|cx| {
            sender.poll_send(
                cx,
                &mut [OutSlot {
                    data: b"peek",
                    peer: None,
                }],
                false,
            )
        })
        .await
        .unwrap();

        receiver.set_peek_mode(true);
        let mut buf = [0u8; 8];
        let mut got = 0;
        let messages = poll_fn(|cx| {
            let mut slots = [InSlot {
                buf: &mut buf,
                len: 0,
                peer: None,
            }];
            let polled = receiver.poll_recv(cx, &mut slots, false);
            if let Poll::Ready(Ok(1)) = polled {
                got = slots[0].len;
            }
            polled
        })
        .await
        .unwrap();
        assert_eq!(messages, 1);
        assert_eq!(&buf[..got], b"peek");
        buf.fill(0);
        got = 0;
        let messages = poll_fn(|cx| {
            let mut slots = [InSlot {
                buf: &mut buf,
                len: 0,
                peer: None,
            }];
            let polled = receiver.poll_recv(cx, &mut slots, false);
            if let Poll::Ready(Ok(1)) = polled {
                got = slots[0].len;
            }
            polled
        })
        .await
        .unwrap();
        assert_eq!(messages, 1);
        assert_eq!(&buf[..got], b"peek");

        receiver.set_peek_mode(false);
        buf.fill(0);
        got = 0;
        let messages = poll_fn(|cx| {
            let mut slots = [InSlot {
                buf: &mut buf,
                len: 0,
                peer: None,
            }];
            let polled = receiver.poll_recv(cx, &mut slots, false);
            if let Poll::Ready(Ok(1)) = polled {
                got = slots[0].len;
            }
            polled
        })
        .await
        .unwrap();
        assert_eq!(messages, 1);
        assert_eq!(&buf[..got], b"peek");

        let pending = tokio::time::timeout(std::time::Duration::from_millis(50), {
            poll_fn(|cx| {
                receiver.poll_recv(
                    cx,
                    &mut [InSlot {
                        buf: &mut buf,
                        len: 0,
                        peer: None,
                    }],
                    false,
                )
            })
        })
        .await;
        assert!(pending.is_err());
    }
}
