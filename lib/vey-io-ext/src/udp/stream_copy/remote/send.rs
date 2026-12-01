/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures_util::FutureExt;
#[cfg(feature = "log")]
use slog::Logger;
use tokio::time::{Instant, Sleep};

use vey_io_sys::udp::SendMsgHdr;

use super::UdpCopyRemoteError;
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "macos",
    target_os = "solaris",
))]
use crate::UdpCopyPacket;
use crate::{ArcLimitedSendStats, DatagramLimitAction, DatagramLimiter, GlobalDatagramLimit};

pub trait UdpCopyRemoteSend {
    #[cfg(feature = "log")]
    fn error_logger(&self) -> Option<&Logger>;

    /// return `nw`, which should be greater than 0
    ///
    /// Not cancel safe: the implementation may have buffered `buf` before returning
    /// `Pending`, so the caller has to retry with the same packet, or the buffered one
    /// will be sent in place of the new one.
    fn poll_send_buf(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, UdpCopyRemoteError>>;

    fn poll_send_iov<const C: usize>(
        &mut self,
        cx: &mut Context<'_>,
        hdr: &SendMsgHdr<'_, C>,
    ) -> Poll<Result<usize, UdpCopyRemoteError>>;

    /// return the count of accepted packets, which may be less than `packets.len()`
    ///
    /// Not cancel safe: the implementation may have buffered some packets before
    /// returning `Pending`, so the caller has to retry with a batch that still begins
    /// with those packets in the same order, and may only append new ones to the tail.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_many_packets(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[UdpCopyPacket],
    ) -> Poll<Result<usize, UdpCopyRemoteError>>;

    /// See [`Self::poll_send_many_packets`] for the return value and the cancel safety
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_many_bytes(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[bytes::Bytes],
    ) -> Poll<Result<usize, UdpCopyRemoteError>>;
}

impl<T: ?Sized + UdpCopyRemoteSend> UdpCopyRemoteSend for Box<T> {
    #[cfg(feature = "log")]
    fn error_logger(&self) -> Option<&Logger> {
        self.as_ref().error_logger()
    }

    fn poll_send_buf(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        self.as_mut().poll_send_buf(cx, buf)
    }

    fn poll_send_iov<const C: usize>(
        &mut self,
        cx: &mut Context<'_>,
        hdr: &SendMsgHdr<'_, C>,
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        self.as_mut().poll_send_iov(cx, hdr)
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_many_packets(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[UdpCopyPacket],
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        self.as_mut().poll_send_many_packets(cx, packets)
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_many_bytes(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[bytes::Bytes],
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        self.as_mut().poll_send_many_bytes(cx, packets)
    }
}

pub struct LimitedUdpCopyRemoteSend<T> {
    inner: T,
    delay: Pin<Box<Sleep>>,
    started: Instant,
    limit: DatagramLimiter,
    stats: ArcLimitedSendStats,
}

impl<T: UdpCopyRemoteSend> LimitedUdpCopyRemoteSend<T> {
    pub fn unlimited(inner: T, stats: ArcLimitedSendStats) -> Self {
        LimitedUdpCopyRemoteSend {
            inner,
            delay: Box::pin(tokio::time::sleep(Duration::from_millis(0))),
            started: Instant::now(),
            limit: DatagramLimiter::default(),
            stats,
        }
    }

    pub fn local_limited(
        inner: T,
        shift_millis: u8,
        max_packets: usize,
        max_bytes: usize,
        stats: ArcLimitedSendStats,
    ) -> Self {
        LimitedUdpCopyRemoteSend {
            inner,
            delay: Box::pin(tokio::time::sleep(Duration::from_millis(0))),
            started: Instant::now(),
            limit: DatagramLimiter::with_local(shift_millis, max_packets, max_bytes),
            stats,
        }
    }

    #[inline]
    pub fn add_global_limiter<L>(&mut self, limiter: Arc<L>)
    where
        L: GlobalDatagramLimit + Send + Sync + 'static,
    {
        self.limit.add_global(limiter);
    }

    pub fn reset_stats(&mut self, stats: ArcLimitedSendStats) {
        self.stats = stats;
    }
}

impl<T> UdpCopyRemoteSend for LimitedUdpCopyRemoteSend<T>
where
    T: UdpCopyRemoteSend + Unpin,
{
    #[cfg(feature = "log")]
    fn error_logger(&self) -> Option<&Logger> {
        self.inner.error_logger()
    }

    fn poll_send_buf(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        if self.limit.is_set() {
            let dur_millis = self.started.elapsed().as_millis() as u64;
            match self.limit.check_packet(dur_millis, buf.len()) {
                DatagramLimitAction::Advance(_) => match self.inner.poll_send_buf(cx, buf) {
                    Poll::Ready(Ok(nw)) => {
                        if nw > 0 {
                            self.limit.set_advance(1, nw);
                            self.stats.add_send_packet();
                            self.stats.add_send_bytes(nw);
                        } else {
                            self.limit.release_global();
                        }
                        Poll::Ready(Ok(nw))
                    }
                    Poll::Ready(Err(e)) => {
                        self.limit.release_global();
                        Poll::Ready(Err(e))
                    }
                    Poll::Pending => {
                        self.limit.release_global();
                        Poll::Pending
                    }
                },
                DatagramLimitAction::DelayUntil(t) => {
                    self.delay.as_mut().reset(t);
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
                DatagramLimitAction::DelayFor(ms) => {
                    self.delay
                        .as_mut()
                        .reset(self.started + Duration::from_millis(dur_millis + ms));
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
            }
        } else {
            let nw = ready!(self.inner.poll_send_buf(cx, buf))?;
            if nw > 0 {
                self.stats.add_send_packet();
                self.stats.add_send_bytes(nw);
            }
            Poll::Ready(Ok(nw))
        }
    }

    fn poll_send_iov<const C: usize>(
        &mut self,
        cx: &mut Context<'_>,
        hdr: &SendMsgHdr<'_, C>,
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        if self.limit.is_set() {
            let dur_millis = self.started.elapsed().as_millis() as u64;
            let packet_len = hdr.iov.iter().map(|b| b.len()).sum();
            match self.limit.check_packet(dur_millis, packet_len) {
                DatagramLimitAction::Advance(_) => match self.inner.poll_send_iov(cx, hdr) {
                    Poll::Ready(Ok(nw)) => {
                        if nw > 0 {
                            self.limit.set_advance(1, nw);
                            self.stats.add_send_packet();
                            self.stats.add_send_bytes(nw);
                        } else {
                            self.limit.release_global();
                        }
                        Poll::Ready(Ok(nw))
                    }
                    Poll::Ready(Err(e)) => {
                        self.limit.release_global();
                        Poll::Ready(Err(e))
                    }
                    Poll::Pending => {
                        self.limit.release_global();
                        Poll::Pending
                    }
                },
                DatagramLimitAction::DelayUntil(t) => {
                    self.delay.as_mut().reset(t);
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
                DatagramLimitAction::DelayFor(ms) => {
                    self.delay
                        .as_mut()
                        .reset(self.started + Duration::from_millis(dur_millis + ms));
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
            }
        } else {
            let nw = ready!(self.inner.poll_send_iov(cx, hdr))?;
            if nw > 0 {
                self.stats.add_send_packet();
                self.stats.add_send_bytes(nw);
            }
            Poll::Ready(Ok(nw))
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_many_packets(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[UdpCopyPacket],
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        use smallvec::SmallVec;

        if self.limit.is_set() {
            let dur_millis = self.started.elapsed().as_millis() as u64;
            let mut total_size_v = SmallVec::<[usize; 32]>::with_capacity(packets.len());
            let mut total_size = 0;
            for packet in packets.iter() {
                total_size += packet.payload_len();
                total_size_v.push(total_size);
            }
            match self.limit.check_packets(dur_millis, total_size_v.as_ref()) {
                DatagramLimitAction::Advance(n) => {
                    match self.inner.poll_send_many_packets(cx, &packets[0..n]) {
                        Poll::Ready(Ok(0)) => {
                            self.limit.release_global();
                            Poll::Ready(Ok(0))
                        }
                        Poll::Ready(Ok(count)) => {
                            let len = total_size_v[count - 1];
                            self.limit.set_advance(count, len);
                            self.stats.add_send_packets(count);
                            self.stats.add_send_bytes(len);
                            Poll::Ready(Ok(count))
                        }
                        Poll::Ready(Err(e)) => {
                            self.limit.release_global();
                            Poll::Ready(Err(e))
                        }
                        Poll::Pending => {
                            self.limit.release_global();
                            Poll::Pending
                        }
                    }
                }
                DatagramLimitAction::DelayUntil(t) => {
                    self.delay.as_mut().reset(t);
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
                DatagramLimitAction::DelayFor(ms) => {
                    self.delay
                        .as_mut()
                        .reset(self.started + Duration::from_millis(dur_millis + ms));
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
            }
        } else {
            let count = ready!(self.inner.poll_send_many_packets(cx, packets))?;
            self.stats.add_send_packets(count);
            self.stats
                .add_send_bytes(packets.iter().take(count).map(|h| h.payload_len()).sum());
            Poll::Ready(Ok(count))
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_many_bytes(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[bytes::Bytes],
    ) -> Poll<Result<usize, UdpCopyRemoteError>> {
        use smallvec::SmallVec;

        if self.limit.is_set() {
            let dur_millis = self.started.elapsed().as_millis() as u64;
            let mut total_size_v = SmallVec::<[usize; 32]>::with_capacity(packets.len());
            let mut total_size = 0;
            for packet in packets.iter() {
                total_size += packet.len();
                total_size_v.push(total_size);
            }
            match self.limit.check_packets(dur_millis, total_size_v.as_ref()) {
                DatagramLimitAction::Advance(n) => {
                    match self.inner.poll_send_many_bytes(cx, &packets[0..n]) {
                        Poll::Ready(Ok(0)) => {
                            self.limit.release_global();
                            Poll::Ready(Ok(0))
                        }
                        Poll::Ready(Ok(count)) => {
                            let len = total_size_v[count - 1];
                            self.limit.set_advance(count, len);
                            self.stats.add_send_packets(count);
                            self.stats.add_send_bytes(len);
                            Poll::Ready(Ok(count))
                        }
                        Poll::Ready(Err(e)) => {
                            self.limit.release_global();
                            Poll::Ready(Err(e))
                        }
                        Poll::Pending => {
                            self.limit.release_global();
                            Poll::Pending
                        }
                    }
                }
                DatagramLimitAction::DelayUntil(t) => {
                    self.delay.as_mut().reset(t);
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
                DatagramLimitAction::DelayFor(ms) => {
                    self.delay
                        .as_mut()
                        .reset(self.started + Duration::from_millis(dur_millis + ms));
                    match self.delay.poll_unpin(cx) {
                        Poll::Ready(_) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
            }
        } else {
            let count = ready!(self.inner.poll_send_many_bytes(cx, packets))?;
            self.stats.add_send_packets(count);
            self.stats
                .add_send_bytes(packets.iter().take(count).map(|h| h.len()).sum());
            Poll::Ready(Ok(count))
        }
    }
}
