/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Datagram BIO state for one DTLS association, plus the UDP socket transport.
//!
//! A connected transport sends without a peer. An unconnected transport sends
//! to the address on the datagram, or to the peer learned from the last
//! receive. OpenSSL's single-datagram `BIO_write` does not carry an address.
//!
//! `UdpSocket` sends and receives with one batch syscall where the platform
//! has it. Those syscalls go through `UdpSocket::try_io`, so a `WouldBlock`
//! clears Tokio's readiness cache instead of spinning. A peeked datagram stays
//! at the front of `cached` until a non-peek read consumes it. Datagrams that
//! do not fit the next output slot during batch compaction are queued behind it.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, BorrowedSocket};
use std::task::{Context, Poll};

use openssl::ssl::{DatagramTransport, DgramIn, DgramOut, PollDescriptor};
use tokio::io::Interest;
use tokio::net::UdpSocket;

use vey_io_sys::udp::{RecvMsgHdr, SendMsgHdr};

use super::DtlsBatchStats;
use super::transport::{AsyncDatagram, RecvBatch};

const DEFAULT_MTU: u32 = 1200;

#[derive(Clone)]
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

pub(crate) struct BatchIo<T> {
    transport: T,
    mtu: u32,
    peek_mode: bool,
    would_block: bool,
    last_error: Option<io::Error>,
    waker: Option<std::task::Waker>,
    cached: VecDeque<CachedDatagram>,
    peer: Option<SocketAddr>,
    stats: DtlsBatchStats,
}

impl<T: AsyncDatagram> BatchIo<T> {
    pub(crate) fn new(transport: T) -> Self {
        BatchIo {
            transport,
            mtu: DEFAULT_MTU,
            peek_mode: false,
            would_block: false,
            last_error: None,
            waker: None,
            cached: VecDeque::new(),
            peer: None,
            stats: DtlsBatchStats::default(),
        }
    }

    pub(crate) fn set_mtu(&mut self, mtu: u32) {
        self.mtu = mtu;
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

    /// Send `slots` in one batch. `batch_api` selects which stat counter moves.
    pub(crate) fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [DgramOut<'_>],
        batch_api: bool,
    ) -> Poll<io::Result<usize>> {
        self.would_block = false;
        if slots.is_empty() {
            return Poll::Ready(Ok(0));
        }

        if self.transport.is_connected() {
            for slot in slots.iter_mut() {
                slot.peer = None;
            }
        } else if let Some(peer) = self.peer {
            for slot in slots.iter_mut() {
                if slot.peer.is_none() {
                    slot.peer = Some(peer);
                }
            }
        }

        match self.transport.poll_send_batch(cx, slots) {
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
        slots: &mut [DgramIn<'_>],
        batch_api: bool,
    ) -> Poll<io::Result<usize>> {
        self.would_block = false;
        if slots.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let mut filled = 0;
        while filled < slots.len() {
            match self.take_cached_into(&mut slots[filled]) {
                Ok(true) => {
                    filled += 1;
                    if self.peek_mode {
                        return Poll::Ready(Ok(filled));
                    }
                }
                Ok(false) => break,
                Err(err) => {
                    // The next cached datagram does not fit this slot. Deliver
                    // the prefix already copied and leave the rest queued.
                    if filled > 0 {
                        return Poll::Ready(Ok(filled));
                    }
                    return Poll::Ready(Err(self.fail(err)));
                }
            }
        }

        if self.peek_mode {
            return self.peek_one(cx, &mut slots[0], batch_api);
        }

        if filled == slots.len() {
            self.note_recv(batch_api, filled);
            return Poll::Ready(Ok(filled));
        }

        match self.transport.poll_recv_batch(cx, &mut slots[filled..]) {
            Poll::Ready(Ok(batch)) => {
                let n = batch.count;
                self.cached.extend(cache_overflow(batch.overflow));
                if n == 0 {
                    if filled > 0 {
                        return Poll::Ready(Ok(filled));
                    }
                    return Poll::Ready(Err(self.fail(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "dtls udp datagram exceeds the receive buffer",
                    ))));
                }
                self.remember_peers(&slots[filled..filled + n]);
                filled += n;
                self.note_recv(batch_api, n);
                Poll::Ready(Ok(filled))
            }
            Poll::Ready(Err(err)) if filled > 0 => {
                // Put the cached prefix back so the error does not drop it.
                self.restore_cached(&slots[..filled]);
                Poll::Ready(Err(self.fail(err)))
            }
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

    fn take_cached_into(&mut self, slot: &mut DgramIn<'_>) -> io::Result<bool> {
        let Some(len) = self.cached.front().map(|packet| packet.data.len()) else {
            return Ok(false);
        };
        if slot.buf.len() < len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dtls udp receive buffer is smaller than the datagram",
            ));
        }
        let packet = if self.peek_mode {
            self.cached.front().expect("cached datagram").clone()
        } else {
            self.cached.pop_front().expect("cached datagram")
        };
        slot.buf[..packet.data.len()].copy_from_slice(&packet.data);
        slot.len = packet.data.len();
        slot.peer = packet.peer;
        Ok(true)
    }

    fn peek_one(
        &mut self,
        cx: &mut Context<'_>,
        slot: &mut DgramIn<'_>,
        batch_api: bool,
    ) -> Poll<io::Result<usize>> {
        let mut buf = vec![0u8; slot.buf.len()];
        let outcome = {
            let mut one = [DgramIn {
                buf: buf.as_mut_slice(),
                len: 0,
                peer: None,
            }];
            match self.transport.poll_recv_batch(cx, &mut one) {
                Poll::Ready(Ok(batch)) => {
                    let count = batch.count;
                    let overflow = cache_overflow(batch.overflow);
                    if count == 0 {
                        self.cached.extend(overflow);
                        if self.cached.is_empty() {
                            PeekOutcome::Empty
                        } else {
                            PeekOutcome::Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "dtls udp datagram exceeds the receive buffer",
                            ))
                        }
                    } else {
                        let packet = PeekOutcome::Packet {
                            len: one[0].len,
                            peer: one[0].peer,
                        };
                        self.cached.extend(overflow);
                        packet
                    }
                }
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
                self.remember_peer(peer);
                self.cached.push_front(CachedDatagram {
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

    fn restore_cached(&mut self, slots: &[DgramIn<'_>]) {
        for slot in slots.iter().rev() {
            self.cached.push_front(CachedDatagram {
                data: slot.buf[..slot.len].to_vec(),
                peer: slot.peer,
            });
        }
    }

    fn remember_peer(&mut self, peer: Option<SocketAddr>) {
        if let Some(peer) = peer {
            self.peer = Some(peer);
        }
    }

    fn remember_peers(&mut self, slots: &[DgramIn<'_>]) {
        if let Some(peer) = slots.iter().rev().find_map(|slot| slot.peer) {
            self.peer = Some(peer);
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

    fn block(&mut self) -> io::Error {
        self.would_block = true;
        io::Error::new(io::ErrorKind::WouldBlock, "dtls udp bio")
    }

    fn fail(&mut self, err: io::Error) -> io::Error {
        let kind = err.kind();
        self.last_error = Some(io::Error::new(kind, err.to_string()));
        err
    }

    fn finish_batch(
        &mut self,
        op: impl FnOnce(&mut Self, &mut Context<'_>) -> Poll<io::Result<usize>>,
    ) -> io::Result<usize> {
        let waker = self
            .copy_waker()
            .ok_or_else(|| io::Error::other("dtls udp bio has no waker"))?;
        let mut cx = Context::from_waker(&waker);
        match op(self, &mut cx) {
            Poll::Ready(result) => result,
            Poll::Pending => Err(self.block()),
        }
    }
}

impl<T: AsyncDatagram> DatagramTransport for BatchIo<T> {
    fn send(&mut self, data: &[u8], peer: Option<SocketAddr>) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let waker = self
            .copy_waker()
            .ok_or_else(|| io::Error::other("dtls datagram bio has no waker"))?;
        let mut cx = Context::from_waker(&waker);
        self.would_block = false;
        let connected = self.transport.is_connected();
        let dest = if connected { None } else { peer.or(self.peer) };
        if !connected && dest.is_none() {
            return Err(self.fail(io::Error::new(
                io::ErrorKind::NotConnected,
                "dtls transport is not connected and no peer address is known",
            )));
        }
        match self.transport.poll_send(&mut cx, data, dest) {
            Poll::Ready(Ok(n)) if n == data.len() => {
                self.note_send(false, 1);
                Ok(n)
            }
            Poll::Ready(Ok(_)) => {
                Err(self.fail(io::Error::other("dtls datagram was truncated on send")))
            }
            Poll::Ready(Err(err)) => Err(self.fail(err)),
            Poll::Pending => Err(self.block()),
        }
    }

    fn recv(&mut self, buf: &mut [u8]) -> io::Result<(usize, Option<SocketAddr>)> {
        if buf.is_empty() {
            return Ok((0, None));
        }
        {
            let mut slot = DgramIn {
                buf,
                len: 0,
                peer: None,
            };
            match self.take_cached_into(&mut slot) {
                Ok(true) => return Ok((slot.len, slot.peer)),
                Ok(false) => {}
                Err(err) => return Err(self.fail(err)),
            }
        }
        let waker = self
            .copy_waker()
            .ok_or_else(|| io::Error::other("dtls datagram bio has no waker"))?;
        let mut cx = Context::from_waker(&waker);
        self.would_block = false;
        match self.transport.poll_recv(&mut cx, buf) {
            Poll::Ready(Ok((n, peer))) => {
                self.remember_peer(peer);
                if self.peek_mode {
                    self.cached.push_front(CachedDatagram {
                        data: buf[..n].to_vec(),
                        peer,
                    });
                }
                self.note_recv(false, 1);
                Ok((n, peer))
            }
            Poll::Ready(Err(err)) => Err(self.fail(err)),
            Poll::Pending => Err(self.block()),
        }
    }

    fn send_mmsg(&mut self, msgs: &mut [DgramOut<'_>]) -> io::Result<usize> {
        self.finish_batch(|io, cx| io.poll_send(cx, msgs, true))
    }

    fn recv_mmsg(&mut self, msgs: &mut [DgramIn<'_>]) -> io::Result<usize> {
        self.finish_batch(|io, cx| io.poll_recv(cx, msgs, true))
    }

    fn mtu(&self) -> u32 {
        self.mtu
    }

    fn set_mtu(&mut self, mtu: u32) {
        self.mtu = mtu;
    }

    fn set_peek_mode(&mut self, enabled: bool) {
        self.peek_mode = enabled;
    }

    fn poll_descriptor(&self, write: bool) -> Option<PollDescriptor> {
        self.transport.poll_descriptor(write)
    }
}

fn cache_overflow(
    packets: Vec<(Vec<u8>, Option<SocketAddr>)>,
) -> impl Iterator<Item = CachedDatagram> {
    packets
        .into_iter()
        .map(|(data, peer)| CachedDatagram { data, peer })
}

#[cfg(unix)]
trait DatagramSocket: std::os::fd::AsRawFd {}
#[cfg(unix)]
impl<T: std::os::fd::AsRawFd> DatagramSocket for T {}

#[cfg(windows)]
trait DatagramSocket: AsRawSocket {}
#[cfg(windows)]
impl<T: AsRawSocket> DatagramSocket for T {}

struct InMsg {
    len: usize,
    peer: Option<SocketAddr>,
    truncated: bool,
}

fn send_batch(socket: impl DatagramSocket, slots: &mut [DgramOut<'_>]) -> io::Result<usize> {
    // `sendmsg_x` batches only a connected socket, whose destination is the
    // connection itself. An explicit peer goes out through `sendmsg`.
    if slots.iter().any(|slot| slot.peer.is_some()) {
        return send_to_peers(&socket, slots);
    }
    let mut hdrs: Vec<SendMsgHdr<'_, 1>> = slots
        .iter()
        .map(|slot| SendMsgHdr::new([IoSlice::new(slot.data)], None))
        .collect();
    let count = platform_send(&socket, &mut hdrs)?;
    accepted_datagrams(&hdrs, slots, count)
}

#[cfg(not(target_os = "macos"))]
fn send_to_peers(socket: &impl DatagramSocket, slots: &mut [DgramOut<'_>]) -> io::Result<usize> {
    let mut hdrs: Vec<SendMsgHdr<'_, 1>> = slots
        .iter()
        .map(|slot| SendMsgHdr::new([IoSlice::new(slot.data)], slot.peer))
        .collect();
    let count = platform_send(socket, &mut hdrs)?;
    accepted_datagrams(&hdrs, slots, count)
}

#[cfg(target_os = "macos")]
fn send_to_peers(socket: &impl DatagramSocket, slots: &mut [DgramOut<'_>]) -> io::Result<usize> {
    let mut hdrs: Vec<SendMsgHdr<'_, 1>> = slots
        .iter()
        .map(|slot| SendMsgHdr::new([IoSlice::new(slot.data)], slot.peer))
        .collect();
    let mut sent = 0;
    for hdr in hdrs.iter_mut() {
        let mut msg = unsafe { hdr.to_msghdr() };
        match vey_io_sys::udp::sendmsg(socket, &mut msg) {
            Ok(n) => {
                hdr.n_send = n;
                sent += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && sent > 0 => {
                return accepted_datagrams(&hdrs, slots, sent);
            }
            Err(e) => return Err(e),
        }
    }
    accepted_datagrams(&hdrs, slots, sent)
}

fn accepted_datagrams(
    hdrs: &[SendMsgHdr<'_, 1>],
    slots: &[DgramOut<'_>],
    count: usize,
) -> io::Result<usize> {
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

#[cfg(not(target_os = "macos"))]
fn read_into_slots(
    socket: &impl DatagramSocket,
    slots: &mut [DgramIn<'_>],
) -> io::Result<Vec<InMsg>> {
    let mut hdrs: Vec<RecvMsgHdr<'_, 1>> = slots
        .iter_mut()
        .map(|slot| RecvMsgHdr::new([IoSliceMut::new(slot.buf)]))
        .collect();
    platform_recv(socket, &mut hdrs)
}

#[cfg(target_os = "macos")]
fn read_into_slots(
    socket: &impl DatagramSocket,
    slots: &mut [DgramIn<'_>],
) -> io::Result<Vec<InMsg>> {
    // `recvmsg_x` copies only what fits and leaves `msg_flags` clear, so a
    // short buffer is indistinguishable from a datagram of that exact size.
    // One extra byte makes a datagram that does not fit report a longer length.
    let sizes: Vec<usize> = slots
        .iter()
        .map(|slot| slot.buf.len().saturating_add(1))
        .collect();
    let mut storage = vec![0u8; sizes.iter().sum::<usize>()];
    let mut chunks = Vec::with_capacity(sizes.len());
    let mut rest = storage.as_mut_slice();
    for size in &sizes {
        let (chunk, tail) = rest.split_at_mut(*size);
        rest = tail;
        chunks.push(chunk);
    }
    let mut hdrs: Vec<RecvMsgHdr<'_, 1>> = chunks
        .iter_mut()
        .map(|chunk| RecvMsgHdr::new([IoSliceMut::new(&mut chunk[..])]))
        .collect();
    let mut metas = platform_recv(socket, &mut hdrs)?;
    for (hdr, (meta, slot)) in hdrs.iter().zip(metas.iter_mut().zip(slots.iter_mut())) {
        if meta.truncated || meta.len > slot.buf.len() {
            meta.truncated = true;
            continue;
        }
        slot.buf[..meta.len].copy_from_slice(&hdr.iov[0][..meta.len]);
    }
    Ok(metas)
}

fn recv_batch(
    socket: impl DatagramSocket,
    slots: &mut [DgramIn<'_>],
) -> io::Result<(usize, Vec<CachedDatagram>)> {
    let metas = read_into_slots(&socket, slots)?;
    if metas.is_empty() {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    let mut kept = 0;
    let mut overflow = Vec::new();
    for (index, meta) in metas.iter().enumerate() {
        if meta.truncated || meta.len > slots[index].buf.len() {
            continue;
        }
        // Once a datagram does not fit the next output slot, every later
        // datagram has to wait too. Delivering past it would reorder records.
        if !overflow.is_empty() || meta.len > slots[kept].buf.len() {
            overflow.push(CachedDatagram {
                data: slots[index].buf[..meta.len].to_vec(),
                peer: meta.peer,
            });
            continue;
        }
        if index != kept {
            let len = meta.len;
            let (left, right) = slots.split_at_mut(index);
            left[kept].buf[..len].copy_from_slice(&right[0].buf[..len]);
            left[kept].len = len;
            left[kept].peer = meta.peer;
        } else {
            slots[kept].len = meta.len;
            slots[kept].peer = meta.peer;
        }
        kept += 1;
    }
    if kept == 0 && overflow.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dtls udp datagram was truncated",
        ));
    }
    Ok((kept, overflow))
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
))]
fn platform_send(
    socket: &impl DatagramSocket,
    hdrs: &mut [SendMsgHdr<'_, 1>],
) -> io::Result<usize> {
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
fn platform_recv(
    socket: &impl DatagramSocket,
    hdrs: &mut [RecvMsgHdr<'_, 1>],
) -> io::Result<Vec<InMsg>> {
    let mut accepted = Vec::new();
    vey_io_sys::udp::with_recvmmsg_buf(hdrs, |hdrs, msgvec| -> io::Result<()> {
        let count = vey_io_sys::udp::recvmmsg(socket, msgvec)?;
        for (hdr, msg) in hdrs.iter_mut().zip(msgvec.iter()).take(count) {
            let len = msg.msg_len as usize;
            hdr.n_recv = len;
            accepted.push(InMsg {
                len,
                peer: hdr.src_addr(),
                truncated: msg.msg_hdr.msg_flags & libc::MSG_TRUNC != 0,
            });
        }
        Ok(())
    })?;
    Ok(accepted)
}

#[cfg(target_os = "macos")]
fn platform_send(
    socket: &impl DatagramSocket,
    hdrs: &mut [SendMsgHdr<'_, 1>],
) -> io::Result<usize> {
    vey_io_sys::udp::with_sendmsg_x_buf(hdrs, |hdrs, msgvec| {
        let count = vey_io_sys::udp::sendmsg_x(socket, msgvec)?;
        for hdr in hdrs.iter_mut().take(count) {
            hdr.n_send = hdr.iov.iter().map(|iov| iov.len()).sum();
        }
        Ok(count)
    })
}

#[cfg(target_os = "macos")]
fn platform_recv(
    socket: &impl DatagramSocket,
    hdrs: &mut [RecvMsgHdr<'_, 1>],
) -> io::Result<Vec<InMsg>> {
    let mut accepted = Vec::new();
    vey_io_sys::udp::with_recvmsg_x_buf(hdrs, |hdrs, msgvec| -> io::Result<()> {
        let count = vey_io_sys::udp::recvmsg_x(socket, msgvec)?;
        for (hdr, msg) in hdrs.iter_mut().zip(msgvec.iter()).take(count) {
            let len = msg.msg_datalen;
            hdr.n_recv = len;
            accepted.push(InMsg {
                len,
                peer: hdr.src_addr(),
                truncated: msg.msg_flags & libc::MSG_TRUNC != 0,
            });
        }
        Ok(())
    })?;
    Ok(accepted)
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
fn platform_send(
    socket: &impl DatagramSocket,
    hdrs: &mut [SendMsgHdr<'_, 1>],
) -> io::Result<usize> {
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
fn platform_recv(
    socket: &impl DatagramSocket,
    hdrs: &mut [RecvMsgHdr<'_, 1>],
) -> io::Result<Vec<InMsg>> {
    let mut accepted = Vec::new();
    for hdr in hdrs.iter_mut() {
        let mut control = vey_io_sys::udp::RecvAncillaryBuffer::new();
        let mut msg = unsafe { hdr.to_msghdr(&mut control) };
        match vey_io_sys::udp::recvmsg(socket, &mut msg) {
            Ok(n) => {
                hdr.n_recv = n;
                accepted.push(InMsg {
                    len: n,
                    peer: hdr.src_addr(),
                    truncated: datagram_truncated(&msg),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && !accepted.is_empty() => {
                return Ok(accepted);
            }
            #[cfg(windows)]
            Err(e) if message_larger_than_buffer(&e) => {
                // Winsock fails the call with WSAEMSGSIZE and discards the tail.
                // The datagram is already consumed, so record it as truncated and
                // keep the datagrams that follow it.
                accepted.push(InMsg {
                    len: 0,
                    peer: hdr.src_addr(),
                    truncated: true,
                });
            }
            Err(e) => return Err(e),
        }
    }
    Ok(accepted)
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "solaris",
        target_os = "macos",
    )),
))]
fn datagram_truncated(msg: &libc::msghdr) -> bool {
    msg.msg_flags & libc::MSG_TRUNC != 0
}

#[cfg(windows)]
fn datagram_truncated(msg: &windows_sys::Win32::Networking::WinSock::WSAMSG) -> bool {
    // Winsock reports a short datagram with MSG_TRUNC in `dwFlags`.
    const MSG_TRUNC: u32 = 0x0100;
    msg.dwFlags & MSG_TRUNC != 0
}

#[cfg(windows)]
fn message_larger_than_buffer(err: &io::Error) -> bool {
    err.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE)
}

impl AsyncDatagram for UdpSocket {
    fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        data: &[u8],
        peer: Option<SocketAddr>,
    ) -> Poll<io::Result<usize>> {
        loop {
            let sent = if let Some(dest) = peer {
                self.try_send_to(data, dest)
            } else {
                self.try_send(data)
            };
            match sent {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    match self.poll_send_ready(cx) {
                        Poll::Ready(Ok(())) => continue,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, Option<SocketAddr>)>> {
        loop {
            match self.try_recv_from(buf) {
                Ok((n, peer)) => return Poll::Ready(Ok((n, Some(peer)))),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    match self.poll_recv_ready(cx) {
                        Poll::Ready(Ok(())) => continue,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }

    fn poll_send_batch(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [DgramOut<'_>],
    ) -> Poll<io::Result<usize>> {
        // The raw handle is copied so the `try_io` closure does not borrow the socket.
        cfg_select! {
            unix => {
                let fd = self.as_raw_fd();
                drive_socket(self, cx, false, || send_batch(fd, slots))
            }
            _ => {
                // The `UdpSocket` stays borrowed for this call, so the handle
                // remains open.
                let sock = unsafe { BorrowedSocket::borrow_raw(self.as_raw_socket()) };
                drive_socket(self, cx, false, || send_batch(sock, slots))
            }
        }
    }

    fn poll_recv_batch(
        &mut self,
        cx: &mut Context<'_>,
        slots: &mut [DgramIn<'_>],
    ) -> Poll<io::Result<RecvBatch>> {
        if slots.is_empty() {
            return Poll::Ready(Ok(RecvBatch::from_parts(0, Vec::new())));
        }
        cfg_select! {
            unix => {
                let fd = self.as_raw_fd();
                match drive_socket(self, cx, true, || recv_batch(fd, slots)) {
                    Poll::Ready(Ok((count, overflow))) => {
                        Poll::Ready(Ok(recv_batch_result(count, overflow)))
                    }
                    Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                    Poll::Pending => Poll::Pending,
                }
            }
            _ => {
                let sock = unsafe { BorrowedSocket::borrow_raw(self.as_raw_socket()) };
                match drive_socket(self, cx, true, || recv_batch(sock, slots)) {
                    Poll::Ready(Ok((count, overflow))) => {
                        Poll::Ready(Ok(recv_batch_result(count, overflow)))
                    }
                    Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }

    fn is_connected(&self) -> bool {
        self.peer_addr().is_ok()
    }

    fn poll_descriptor(&self, _write: bool) -> Option<PollDescriptor> {
        cfg_select! {
            unix => Some(PollDescriptor::Fd(self.as_raw_fd())),
            _ => Some(PollDescriptor::Socket(self.as_raw_socket())),
        }
    }
}

fn recv_batch_result(count: usize, overflow: Vec<CachedDatagram>) -> RecvBatch {
    RecvBatch::from_parts(
        count,
        overflow
            .into_iter()
            .map(|packet| (packet.data, packet.peer))
            .collect(),
    )
}

/// Run one socket operation through `try_io` so `WouldBlock` clears Tokio's
/// readiness bit. Polling readiness alone leaves that bit set and spins.
fn drive_socket<T>(
    socket: &UdpSocket,
    cx: &mut Context<'_>,
    read: bool,
    mut op: impl FnMut() -> io::Result<T>,
) -> Poll<io::Result<T>> {
    let interest = if read {
        Interest::READABLE
    } else {
        Interest::WRITABLE
    };
    loop {
        match if read {
            socket.poll_recv_ready(cx)
        } else {
            socket.poll_send_ready(cx)
        } {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {}
        }
        match socket.try_io(interest, &mut op) {
            Ok(value) => return Poll::Ready(Ok(value)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Poll::Ready(Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use openssl::ssl::DatagramTransport;

    use super::*;
    use std::future::poll_fn;

    async fn connected_pair() -> (BatchIo<UdpSocket>, BatchIo<UdpSocket>) {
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
                    DgramOut {
                        data: first,
                        peer: None,
                    },
                    DgramOut {
                        data: second,
                        peer: None,
                    },
                    DgramOut {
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
                    DgramIn {
                        buf: &mut a,
                        len: 0,
                        peer: None,
                    },
                    DgramIn {
                        buf: &mut b,
                        len: 0,
                        peer: None,
                    },
                    DgramIn {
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
                &mut [DgramOut {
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
            let mut slots = [DgramIn {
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
            let mut slots = [DgramIn {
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
            let mut slots = [DgramIn {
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
                    &mut [DgramIn {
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

    #[tokio::test]
    async fn cached_datagram_survives_a_truncated_followup() {
        let (mut sender, mut receiver) = connected_pair().await;
        poll_fn(|cx| {
            sender.poll_send(
                cx,
                &mut [
                    DgramOut {
                        data: b"keep",
                        peer: None,
                    },
                    DgramOut {
                        data: &[0u8; 64],
                        peer: None,
                    },
                ],
                true,
            )
        })
        .await
        .unwrap();

        receiver.set_peek_mode(true);
        let mut peek_buf = [0u8; 8];
        poll_fn(|cx| {
            receiver.poll_recv(
                cx,
                &mut [DgramIn {
                    buf: &mut peek_buf,
                    len: 0,
                    peer: None,
                }],
                false,
            )
        })
        .await
        .unwrap();
        assert_eq!(&peek_buf[..4], b"keep");

        receiver.set_peek_mode(false);
        let mut first = [0u8; 8];
        let mut second = [0u8; 8];
        let err = poll_fn(|cx| {
            receiver.poll_recv(
                cx,
                &mut [
                    DgramIn {
                        buf: &mut first,
                        len: 0,
                        peer: None,
                    },
                    DgramIn {
                        buf: &mut second,
                        len: 0,
                        peer: None,
                    },
                ],
                true,
            )
        })
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut again = [0u8; 8];
        let mut got = 0;
        let n = poll_fn(|cx| {
            let mut slots = [DgramIn {
                buf: &mut again,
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
        assert_eq!(n, 1);
        assert_eq!(&again[..got], b"keep");
    }

    #[tokio::test]
    async fn compaction_keeps_prefix_when_a_later_datagram_does_not_fit() {
        let (mut sender, mut receiver) = connected_pair().await;
        let wide = [b'w'; 24];
        poll_fn(|cx| {
            sender.poll_send(
                cx,
                &mut [
                    DgramOut {
                        data: b"keep",
                        peer: None,
                    },
                    DgramOut {
                        data: &[0u8; 16],
                        peer: None,
                    },
                    DgramOut {
                        data: &wide,
                        peer: None,
                    },
                ],
                true,
            )
        })
        .await
        .unwrap();

        // Slot 1 is shorter than `wide`, and the middle datagram is truncated,
        // so compaction would have to move `wide` into that short slot.
        let mut first = [0u8; 32];
        let mut short = [0u8; 8];
        let mut third = [0u8; 32];
        let mut first_len = 0;
        let n = poll_fn(|cx| {
            let mut slots = [
                DgramIn {
                    buf: &mut first,
                    len: 0,
                    peer: None,
                },
                DgramIn {
                    buf: &mut short,
                    len: 0,
                    peer: None,
                },
                DgramIn {
                    buf: &mut third,
                    len: 0,
                    peer: None,
                },
            ];
            let polled = receiver.poll_recv(cx, &mut slots, true);
            if let Poll::Ready(Ok(_)) = polled {
                first_len = slots[0].len;
            }
            polled
        })
        .await
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(&first[..first_len], b"keep");

        let mut again = [0u8; 32];
        let mut got = 0;
        let n = poll_fn(|cx| {
            let mut slots = [DgramIn {
                buf: &mut again,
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
        assert_eq!(n, 1);
        assert_eq!(&again[..got], &wide);
    }

    #[tokio::test]
    async fn recv_after_drain_is_pending() {
        let (mut sender, mut receiver) = connected_pair().await;
        poll_fn(|cx| {
            sender.poll_send(
                cx,
                &mut [DgramOut {
                    data: b"once",
                    peer: None,
                }],
                false,
            )
        })
        .await
        .unwrap();

        let mut buf = [0u8; 8];
        poll_fn(|cx| {
            receiver.poll_recv(
                cx,
                &mut [DgramIn {
                    buf: &mut buf,
                    len: 0,
                    peer: None,
                }],
                true,
            )
        })
        .await
        .unwrap();

        let mut cx = Context::from_waker(std::task::Waker::noop());
        let polled = receiver.poll_recv(
            &mut cx,
            &mut [DgramIn {
                buf: &mut buf,
                len: 0,
                peer: None,
            }],
            true,
        );
        assert!(polled.is_pending());
    }

    #[tokio::test]
    async fn unconnected_send_uses_the_peer_from_the_last_recv() {
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver_addr = receiver.local_addr().unwrap();
        let mut sender = BatchIo::new(sender);
        let mut receiver = BatchIo::new(receiver);

        poll_fn(|cx| {
            sender.poll_send(
                cx,
                &mut [DgramOut {
                    data: b"ping",
                    peer: Some(receiver_addr),
                }],
                false,
            )
        })
        .await
        .unwrap();

        let mut buf = [0u8; 8];
        poll_fn(|cx| {
            receiver.set_waker(cx.waker());
            receiver.poll_recv(
                cx,
                &mut [DgramIn {
                    buf: &mut buf,
                    len: 0,
                    peer: None,
                }],
                false,
            )
        })
        .await
        .unwrap();

        receiver.send(b"pong", None).unwrap();
        let mut reply = [0u8; 8];
        let mut got = 0;
        let n = poll_fn(|cx| {
            let mut slots = [DgramIn {
                buf: &mut reply,
                len: 0,
                peer: None,
            }];
            let polled = sender.poll_recv(cx, &mut slots, false);
            if let Poll::Ready(Ok(1)) = polled {
                got = slots[0].len;
            }
            polled
        })
        .await
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(&reply[..got], b"pong");
    }

    #[cfg(dtls_batch)]
    #[tokio::test]
    async fn sendmmsg_and_recvmmsg_move_three_datagrams() {
        use std::ptr;

        use openssl::foreign_types::ForeignTypeRef;
        use openssl::ssl::{Ssl, SslContext, SslDgram, SslMethod};
        use openssl_sys::{BIO, BIO_recvmmsg, BIO_sendmmsg, SSL_get_rbio};

        fn attach(socket: UdpSocket) -> SslDgram<BatchIo<UdpSocket>> {
            let ctx = SslContext::builder(SslMethod::dtls_server())
                .unwrap()
                .build();
            let ssl = Ssl::new(&ctx).unwrap();
            SslDgram::new(ssl, BatchIo::new(socket)).unwrap()
        }

        fn bio_of(session: &SslDgram<BatchIo<UdpSocket>>) -> *mut BIO {
            unsafe { SSL_get_rbio(session.ssl().as_ptr()) }
        }

        let left = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let right = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        left.connect(right.local_addr().unwrap()).await.unwrap();
        right.connect(left.local_addr().unwrap()).await.unwrap();
        let mut sender = attach(left);
        let mut receiver = attach(right);

        let mut payloads = [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()];
        let mut msgs: Vec<openssl_sys::BIO_MSG> = payloads
            .iter_mut()
            .map(|payload| openssl_sys::BIO_MSG {
                data: payload.as_mut_ptr().cast(),
                data_len: payload.len(),
                peer: ptr::null_mut(),
                local: ptr::null_mut(),
                flags: 0,
            })
            .collect();
        let sent = poll_fn(|cx| {
            sender.get_mut().set_waker(cx.waker());
            let mut processed = 0;
            let rc = unsafe {
                BIO_sendmmsg(
                    bio_of(&sender),
                    msgs.as_mut_ptr(),
                    size_of::<openssl_sys::BIO_MSG>(),
                    msgs.len(),
                    0,
                    &mut processed,
                )
            };
            if rc == 1 && processed == 3 {
                return Poll::Ready(processed);
            }
            if sender.get_ref().would_block() {
                return Poll::Pending;
            }
            panic!("BIO_sendmmsg rc={rc} processed={processed}");
        })
        .await;
        assert_eq!(sent, 3);
        let stats = sender.get_ref().stats();
        assert_eq!(stats.sendmmsg_calls, 1);
        assert_eq!(stats.sendmmsg_max_msgs, 3);
        assert_eq!(stats.write_calls, 0);

        let mut bufs = [vec![0u8; 8], vec![0u8; 8], vec![0u8; 8]];
        let mut incoming: Vec<openssl_sys::BIO_MSG> = bufs
            .iter_mut()
            .map(|buf| openssl_sys::BIO_MSG {
                data: buf.as_mut_ptr().cast(),
                data_len: buf.len(),
                peer: ptr::null_mut(),
                local: ptr::null_mut(),
                flags: 0,
            })
            .collect();
        let got = poll_fn(|cx| {
            receiver.get_mut().set_waker(cx.waker());
            let mut processed = 0;
            let rc = unsafe {
                BIO_recvmmsg(
                    bio_of(&receiver),
                    incoming.as_mut_ptr(),
                    size_of::<openssl_sys::BIO_MSG>(),
                    incoming.len(),
                    0,
                    &mut processed,
                )
            };
            if rc == 1 && processed == 3 {
                return Poll::Ready(processed);
            }
            if receiver.get_ref().would_block() {
                return Poll::Pending;
            }
            panic!("BIO_recvmmsg rc={rc} processed={processed}");
        })
        .await;
        assert_eq!(got, 3);
        assert_eq!(&bufs[0][..incoming[0].data_len], b"one");
        assert_eq!(&bufs[1][..incoming[1].data_len], b"two");
        assert_eq!(&bufs[2][..incoming[2].data_len], b"three");
        let stats = receiver.get_ref().stats();
        assert_eq!(stats.recvmmsg_calls, 1);
        assert_eq!(stats.recvmmsg_max_msgs, 3);
        assert_eq!(stats.read_calls, 0);
    }
}
