/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::hash::Hash;
use std::io;
use std::net::{IpAddr, SocketAddr};

use vey_io_ext::haproxy::ProxyAddr;
use vey_socket::RawSocket;
use vey_socket::util::AddressFamily;
use vey_std_ext::net::SocketAddrExt;
use vey_types::net::TcpMiscSockOpts;

#[derive(Clone, Debug)]
pub struct ClientConnectionInfo {
    worker_id: Option<usize>,
    client_addr: SocketAddr,
    server_addr: SocketAddr,
    sock_peer_addr: SocketAddr,
    sock_local_addr: SocketAddr,
    tcp_raw_socket: Option<RawSocket>,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct ClientConnectionKey {
    pub client_addr: SocketAddr,
    pub server_addr: SocketAddr,
    pub sock_peer_addr: SocketAddr,
    pub sock_local_addr: SocketAddr,
}

impl ClientConnectionInfo {
    pub fn new(peer_addr: SocketAddr, local_addr: SocketAddr) -> Self {
        ClientConnectionInfo {
            worker_id: None,
            client_addr: peer_addr,
            server_addr: local_addr,
            sock_peer_addr: peer_addr,
            sock_local_addr: local_addr,
            tcp_raw_socket: None,
        }
    }

    /// UDP dual-stack sockets report IPv4 peers as IPv4-mapped IPv6 addresses.
    /// Policy uses the canonical address; replies keep the socket address.
    pub fn from_udp_addrs(peer_addr: SocketAddr, local_addr: SocketAddr) -> Self {
        ClientConnectionInfo {
            worker_id: None,
            client_addr: peer_addr.to_canonical(),
            server_addr: local_addr.to_canonical(),
            sock_peer_addr: peer_addr,
            sock_local_addr: local_addr,
            tcp_raw_socket: None,
        }
    }

    pub fn connection_key(&self) -> ClientConnectionKey {
        ClientConnectionKey {
            client_addr: self.client_addr,
            server_addr: self.server_addr,
            sock_peer_addr: self.sock_peer_addr,
            sock_local_addr: self.sock_local_addr,
        }
    }

    #[inline]
    pub fn set_tcp_raw_socket(&mut self, raw_fd: RawSocket) {
        self.tcp_raw_socket = Some(raw_fd);
    }

    #[inline]
    pub fn set_proxy_addr(&mut self, addr: ProxyAddr) {
        self.client_addr = addr.src_addr;
        self.server_addr = addr.dst_addr;
    }

    #[inline]
    pub fn set_worker_id(&mut self, worker_id: Option<usize>) {
        self.worker_id = worker_id;
    }

    #[inline]
    pub fn worker_id(&self) -> Option<usize> {
        self.worker_id
    }

    #[inline]
    pub fn client_addr(&self) -> SocketAddr {
        self.client_addr
    }

    #[inline]
    pub fn client_ip(&self) -> IpAddr {
        self.client_addr.ip()
    }

    #[inline]
    pub fn server_addr(&self) -> SocketAddr {
        self.server_addr
    }

    #[inline]
    pub fn server_ip(&self) -> IpAddr {
        self.server_addr.ip()
    }

    #[inline]
    pub fn sock_peer_addr(&self) -> SocketAddr {
        self.sock_peer_addr
    }

    #[inline]
    pub fn sock_peer_ip(&self) -> IpAddr {
        self.sock_peer_addr.ip()
    }

    #[inline]
    pub fn sock_local_addr(&self) -> SocketAddr {
        self.sock_local_addr
    }

    pub fn tcp_sock_set_raw_opts(
        &self,
        opts: &TcpMiscSockOpts,
        default_set_nodelay: bool,
    ) -> io::Result<()> {
        if let Some(raw_socket) = &self.tcp_raw_socket {
            raw_socket.set_tcp_misc_opts(
                AddressFamily::from(&self.sock_local_addr),
                opts,
                default_set_nodelay,
            )
        } else {
            Ok(())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "illumos"))]
    pub fn tcp_sock_try_quick_ack(&self) {
        if let Some(raw_socket) = &self.tcp_raw_socket {
            let _ = raw_socket.trigger_tcp_quick_ack();
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "illumos")))]
    pub fn tcp_sock_try_quick_ack(&self) {}

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn tcp_sock_incoming_cpu(&self) -> Option<usize> {
        if let Some(raw_socket) = &self.tcp_raw_socket {
            match raw_socket.tcp_incoming_cpu() {
                Ok(v) => Some(v),
                Err(e) => {
                    log::debug!("failed to get incoming cpu of socket: {e}");
                    None
                }
            }
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    #[test]
    fn udp_addrs_canonicalize_mapped_ipv4_and_keep_socket_addrs() {
        let peer = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::new(192, 0, 2, 10).to_ipv6_mapped(),
            5300,
            0,
            0,
        ));
        let local = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
            5353,
            0,
            0,
        ));
        let info = ClientConnectionInfo::from_udp_addrs(peer, local);
        assert_eq!(
            info.client_addr(),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 10), 5300))
        );
        assert_eq!(
            info.server_addr(),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5353))
        );
        assert_eq!(info.sock_peer_addr(), peer);
        assert_eq!(info.sock_local_addr(), local);

        let native = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 9, 0, 0));
        let info = ClientConnectionInfo::from_udp_addrs(native, native);
        assert_eq!(info.client_addr(), native);
        assert_eq!(info.sock_peer_addr(), native);
    }
}
