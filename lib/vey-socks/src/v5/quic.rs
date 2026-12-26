/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::cell::UnsafeCell;
use std::io::{self, IoSlice, IoSliceMut};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Instant;

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncTimer, AsyncUdpSocket, Runtime, UdpPoller};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{broadcast, oneshot};
use tokio::time::sleep_until;

use vey_io_ext::{QuinnUdpPollHelper, UdpSocketExt};
use vey_io_sys::udp::{RecvMsgHdr, SendMsgHdr};
use vey_types::net::Host;

use super::udp_io::{UDP_HEADER_LEN_IPV4, UDP_HEADER_LEN_IPV6};
use super::{UdpInput, UdpOutput};

#[derive(Debug)]
pub struct Socks5UdpTokioRuntime {
    quic_peer_addr: SocketAddr,
    ctl_close_receiver: broadcast::Receiver<Option<Arc<io::Error>>>,
    ctl_drop_receiver: oneshot::Receiver<()>,
    send_socks_header: SocksHeaderBuffer,
}

impl Drop for Socks5UdpTokioRuntime {
    fn drop(&mut self) {
        self.ctl_drop_receiver.close();
    }
}

impl Socks5UdpTokioRuntime {
    pub fn new<R>(ctl_stream: R, quic_peer_addr: SocketAddr) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        let (ctl_close_sender, ctl_close_receiver) = broadcast::channel(1);
        let (mut ctl_drop_notifier, ctl_drop_receiver) = oneshot::channel();
        tokio::spawn(async move {
            let mut stream = ctl_stream;
            let mut buf = [0u8; 4];

            tokio::select! {
                biased;

                r = stream.read(&mut buf) => {
                    let e = match r {
                        Ok(0) => None,
                        Ok(_) => Some(Arc::new(io::Error::other("unexpected data received in the ctl connection"))),
                        Err(e) => Some(Arc::new(e)),
                    };
                    let _ = ctl_close_sender.send(e);
                }
                _ = ctl_drop_notifier.closed() => {}
            }
        });
        let send_socks_header = SocksHeaderBuffer::new_filled(quic_peer_addr);

        Socks5UdpTokioRuntime {
            quic_peer_addr,
            ctl_close_receiver,
            ctl_drop_receiver,
            send_socks_header,
        }
    }
}

impl Runtime for Socks5UdpTokioRuntime {
    fn new_timer(&self, i: Instant) -> Pin<Box<dyn AsyncTimer>> {
        Box::pin(sleep_until(i.into()))
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        tokio::spawn(future);
    }

    fn wrap_udp_socket(&self, t: UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        let (sender, receiver) = oneshot::channel();
        let mut ctl_close_receiver = self.ctl_close_receiver.resubscribe();
        tokio::spawn(async move {
            match ctl_close_receiver.recv().await {
                Ok(Some(e)) => sender.send(Some(io::Error::new(e.kind(), e.to_string()))),
                Ok(None) => sender.send(None),
                Err(_) => sender.send(None),
            }
        });
        let io = tokio::net::UdpSocket::from_std(t)?;
        Ok(Arc::new(Socks5UdpSocket {
            io,
            quic_peer_addr: self.quic_peer_addr,
            ctl_close_receiver: UnsafeCell::new(receiver),
            send_socks_header: self.send_socks_header,
        }))
    }
}

#[derive(Clone, Copy, Debug)]
enum SocksHeaderBuffer {
    V4([u8; UDP_HEADER_LEN_IPV4]),
    V6([u8; UDP_HEADER_LEN_IPV6]),
}

impl SocksHeaderBuffer {
    fn new_filled(addr: SocketAddr) -> Self {
        let mut header = Self::new(addr);
        UdpOutput::generate_header2(header.as_mut(), addr);
        header
    }

    const fn new(addr: SocketAddr) -> Self {
        match addr.ip() {
            IpAddr::V4(_) => SocksHeaderBuffer::V4([0u8; UDP_HEADER_LEN_IPV4]),
            IpAddr::V6(ip6) => {
                if ip6.to_ipv4_mapped().is_some() {
                    SocksHeaderBuffer::V4([0u8; UDP_HEADER_LEN_IPV4])
                } else {
                    SocksHeaderBuffer::V6([0u8; UDP_HEADER_LEN_IPV6])
                }
            }
        }
    }
}

impl AsRef<[u8]> for SocksHeaderBuffer {
    fn as_ref(&self) -> &[u8] {
        match self {
            SocksHeaderBuffer::V4(b) => b.as_ref(),
            SocksHeaderBuffer::V6(b) => b.as_ref(),
        }
    }
}

impl AsMut<[u8]> for SocksHeaderBuffer {
    fn as_mut(&mut self) -> &mut [u8] {
        match self {
            SocksHeaderBuffer::V4(b) => b.as_mut(),
            SocksHeaderBuffer::V6(b) => b.as_mut(),
        }
    }
}

/// SOCKS5 UDP ASSOCIATE socket exposed as a Quinn [`AsyncUdpSocket`].
///
/// # Concurrency
///
/// Quinn requires `AsyncUdpSocket: Sync` so the socket can be shared via `Arc`
/// across connection tasks that call [`AsyncUdpSocket::try_send`]. Receive-side
/// state (`ctl_close_receiver`) is mutated through [`UnsafeCell`] inside
/// [`AsyncUdpSocket::poll_recv`], which is **not** safe to call concurrently.
///
/// This type must only be used with a Quinn [`quinn::Endpoint`]: Quinn drives
/// UDP receive from a single `EndpointDriver` task (serialized under the
/// endpoint state mutex), so `poll_recv` is never invoked concurrently.
/// Calling `poll_recv` from multiple tasks yourself is undefined behavior.
#[derive(Debug)]
pub struct Socks5UdpSocket {
    io: tokio::net::UdpSocket,
    quic_peer_addr: SocketAddr,
    ctl_close_receiver: UnsafeCell<oneshot::Receiver<Option<io::Error>>>,
    send_socks_header: SocksHeaderBuffer,
}

// SAFETY: See type-level docs. Sync is required by Quinn's AsyncUdpSocket;
// exclusive access to ctl_close_receiver is guaranteed by Quinn's single
// EndpointDriver receive path (no concurrent poll_recv).
unsafe impl Sync for Socks5UdpSocket {}

impl Socks5UdpSocket {
    fn set_meta(&self, meta: &mut RecvMeta, hdr: &RecvMsgHdr<2>) -> io::Result<()> {
        let mut len = hdr.n_recv;
        let socks_header = &hdr.iov[0];
        let socks_header_len = socks_header.as_ref().len();
        if len <= socks_header_len {
            meta.len = 0;
            meta.stride = 0;
            meta.addr = self.quic_peer_addr;
            meta.ecn = None;
            meta.dst_ip = hdr.dst_ip();
            return Ok(());
        }

        let (off, ups) = UdpInput::parse_header(socks_header.as_ref()).map_err(io::Error::other)?;
        if socks_header_len != off {
            return Err(io::Error::other(format!(
                "the received socks header length {off} is different than expected {socks_header_len}"
            )));
        }
        let ip = match ups.host() {
            Host::Ip(ip) => *ip,
            Host::Domain(_) => {
                // invalid reply packet, default to use the peer ip
                self.quic_peer_addr.ip()
            }
        };
        let port = ups.port();
        let port = if port == 0 {
            self.quic_peer_addr.port()
        } else {
            port
        };

        len -= off;
        meta.len = len;
        meta.stride = len;
        meta.addr = SocketAddr::new(ip, port);
        meta.ecn = None;
        meta.dst_ip = hdr.dst_ip();
        Ok(())
    }
}

impl AsyncUdpSocket for Socks5UdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(QuinnUdpPollHelper::new(move || {
            let socket = self.clone();
            async move { socket.io.writable().await }
        }))
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        if self.quic_peer_addr != transmit.destination {
            return Err(io::Error::other(format!(
                "the transmit destination {} is different than the quic peer address {}",
                transmit.destination, self.quic_peer_addr
            )));
        }

        let hdr = SendMsgHdr::new(
            [
                IoSlice::new(self.send_socks_header.as_ref()),
                IoSlice::new(transmit.contents),
            ],
            None,
        );
        self.io.try_sendmsg(&hdr).map(|_| ())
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
    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        use smallvec::SmallVec;

        // SAFETY: poll_recv is only driven by Quinn's single EndpointDriver
        // (see type-level docs); no concurrent &mut to ctl_close_receiver.
        let ctl_close_receiver = unsafe { self.ctl_close_receiver.as_mut_unchecked() };
        match Pin::new(ctl_close_receiver).poll(cx) {
            Poll::Pending => {}
            Poll::Ready(Ok(Some(e))) => {
                return Poll::Ready(Err(io::Error::other(format!("ctl socket closed: {e:?}"))));
            }
            Poll::Ready(Ok(None)) => {
                return Poll::Ready(Err(io::Error::other("ctl socket closed")));
            }
            Poll::Ready(Err(_)) => {
                return Poll::Ready(Err(io::Error::other("ctl socket closed")));
            }
        }

        let mut recv_socks_headers: SmallVec<SocksHeaderBuffer, 32> = SmallVec::new();
        recv_socks_headers.resize(bufs.len(), SocksHeaderBuffer::new(self.quic_peer_addr));
        let mut hdr_v = Vec::with_capacity(meta.len());
        for (b, s) in bufs.iter_mut().zip(recv_socks_headers.iter_mut()) {
            hdr_v.push(RecvMsgHdr::new([
                IoSliceMut::new(s.as_mut()),
                IoSliceMut::new(b.as_mut()),
            ]))
        }

        match ready!(self.io.poll_batch_recvmsg(cx, &mut hdr_v)) {
            Ok(count) => {
                for (h, m) in hdr_v.iter_mut().take(count).zip(meta.iter_mut()) {
                    self.set_meta(m, h)?;
                }
                Poll::Ready(Ok(count))
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    }

    #[cfg(any(windows, target_os = "dragonfly", target_os = "illumos"))]
    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        // logics from quinn-udp::fallback.rs
        // SAFETY: poll_recv is only driven by Quinn's single EndpointDriver
        // (see type-level docs); no concurrent &mut to ctl_close_receiver.
        let ctl_close_receiver = unsafe { self.ctl_close_receiver.as_mut_unchecked() };
        match Pin::new(ctl_close_receiver).poll(cx) {
            Poll::Pending => {}
            Poll::Ready(Ok(Some(e))) => {
                return Poll::Ready(Err(io::Error::other(format!("ctl socket closed: {e:?}"))));
            }
            Poll::Ready(Ok(None)) => {
                return Poll::Ready(Err(io::Error::other("ctl socket closed")));
            }
            Poll::Ready(Err(_)) => {
                return Poll::Ready(Err(io::Error::other("ctl socket closed")));
            }
        }

        let Some(buf) = bufs.get_mut(0) else {
            return Poll::Ready(Ok(0));
        };
        let mut recv_socks_header = SocksHeaderBuffer::new(self.quic_peer_addr);

        let mut hdr = RecvMsgHdr::new([
            IoSliceMut::new(recv_socks_header.as_mut()),
            IoSliceMut::new(buf),
        ]);

        ready!(self.io.poll_recvmsg(cx, &mut hdr))?;
        self.set_meta(&mut meta[0], &hdr)?;
        Poll::Ready(Ok(1))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn mapped_ipv6_uses_ipv4_header() {
        let addr = SocketAddr::new(IpAddr::V6(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped()), 80);
        let header = SocksHeaderBuffer::new_filled(addr);
        assert_eq!(header.as_ref().len(), UDP_HEADER_LEN_IPV4);
        assert_eq!(header.as_ref()[3], 0x01);
        assert_eq!(&header.as_ref()[4..8], &[192, 0, 2, 1]);
        assert_eq!(
            SocksHeaderBuffer::new(addr).as_ref().len(),
            UDP_HEADER_LEN_IPV4
        );
    }
}
