/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use jiff::Timestamp;
use serde_json::Value;
use tokio::time::Instant;

use vey_daemon::stat::remote::{ArcTcpConnectionTaskRemoteStats, ArcUdpConnectTaskRemoteStats};
use vey_types::auth::{Password, Username};
use vey_types::net::{EgressInfo, TcpSockSpeedLimitConfig, UpstreamAddr};

use super::{
    ArcNextProxyPeer, NextProxyPeer, NextProxyPeerInternal, ProxyFloatEscaper,
    ProxyFloatEscaperStats,
};
use crate::escape::{ArcEscaper, EgressNotes, EgressSocketType, TlsHttpConnection};
use crate::module::http_forward::{ArcHttpForwardTaskRemoteStats, BoxHttpForwardConnection};
use crate::module::tcp_connect::{
    NestedTcpConnectResult, TcpConnectError, TcpConnectResult, TcpConnectTaskConf,
    TlsConnectTaskConf,
};
use crate::module::udp_connect::{UdpConnectError, UdpConnectResult, UdpConnectTaskConf};
use crate::module::udp_relay::{ArcUdpRelayTaskRemoteStats, UdpRelaySetupResult, UdpRelayTaskConf};
use crate::serve::ServerTaskNotes;

mod http_connect;
mod http_connect_udp;
mod http_forward;

pub(crate) use http_forward::HttpPeerHttpForwardReader;

#[derive(Clone, Default)]
pub(crate) struct ProxyFloatHttpPeerSharedConfig {
    pub(crate) tcp_sock_speed_limit: TcpSockSpeedLimitConfig,
    pub(crate) expire_datetime: Option<Timestamp>,
    pub(crate) expire_instant: Option<Instant>,
    pub(crate) append_http_headers: Vec<String>,
}

impl ProxyFloatHttpPeerSharedConfig {
    pub(crate) fn set_user(&mut self, username: &Username, password: &Password) {
        self.append_http_headers
            .push(vey_http::header::proxy_authorization_basic(
                username, password,
            ));
    }

    pub(crate) fn set_header(&mut self, name: &str, value: &str) {
        self.append_http_headers
            .push(format!("{name}: {value}\r\n"));
    }
}

pub(super) struct ProxyFloatHttpPeer {
    addr: SocketAddr,
    http_host: UpstreamAddr,
    username: Username,
    password: Password,
    egress_info: EgressInfo,
    http_connect_rsp_hdr_max_size: usize,
    shared_config: Arc<ProxyFloatHttpPeerSharedConfig>,
}

impl ProxyFloatHttpPeer {
    pub(super) fn new_obj(addr: SocketAddr) -> ArcNextProxyPeer {
        let http_host = UpstreamAddr::new(addr.ip(), addr.port());
        Arc::new(ProxyFloatHttpPeer {
            addr,
            http_host,
            username: Username::empty(),
            password: Password::empty(),
            egress_info: Default::default(),
            http_connect_rsp_hdr_max_size: 4096,
            shared_config: Arc::new(Default::default()),
        })
    }
}

impl NextProxyPeerInternal for ProxyFloatHttpPeer {
    fn egress_info_mut(&mut self) -> &mut EgressInfo {
        &mut self.egress_info
    }

    fn set_expire(&mut self, expire_datetime: Timestamp, expire_instant: Instant) {
        let shared_config = Arc::make_mut(&mut self.shared_config);
        shared_config.expire_datetime = Some(expire_datetime);
        shared_config.expire_instant = Some(expire_instant);
    }

    fn set_tcp_sock_speed_limit(&mut self, speed_limit: TcpSockSpeedLimitConfig) {
        let shared_config = Arc::make_mut(&mut self.shared_config);
        shared_config.tcp_sock_speed_limit = speed_limit;
    }

    fn set_kv(&mut self, k: &str, v: &Value) -> anyhow::Result<()> {
        match k {
            "username" => {
                self.username = vey_json::value::as_username(v)
                    .context(format!("invalid username value for key {k}"))?;
                Ok(())
            }
            "password" => {
                self.password = vey_json::value::as_password(v)
                    .context(format!("invalid password value for key {k}"))?;
                Ok(())
            }
            "host_name" | "hostname" | "tls_name" => {
                let host = vey_json::value::as_host(v)
                    .context(format!("invalid server host name value for key {k}"))?;
                self.http_host.set_host(host);
                Ok(())
            }
            "http_connect_rsp_header_max_size" => {
                self.http_connect_rsp_hdr_max_size = vey_json::humanize::as_usize(v)?;
                Ok(())
            }
            "extra_append_headers" => {
                if let Value::Object(map) = v {
                    let shared_config = Arc::make_mut(&mut self.shared_config);
                    for (name, value) in map {
                        let value = vey_json::value::as_ascii(value).context(format!(
                            "invalid ascii string value for extra header {name}"
                        ))?;
                        shared_config.set_header(name, value.as_str());
                    }
                    Ok(())
                } else {
                    Err(anyhow!("invalid map value for key {k}"))
                }
            }
            _ => Ok(()),
        }
    }

    fn finalize(&mut self) -> anyhow::Result<()> {
        let shared_config = Arc::make_mut(&mut self.shared_config);
        if !self.username.is_empty() {
            shared_config.set_user(&self.username, &self.password);
        }
        Ok(())
    }

    #[inline]
    fn expire_instant(&self) -> Option<Instant> {
        self.shared_config.expire_instant
    }
}

#[async_trait]
impl NextProxyPeer for ProxyFloatHttpPeer {
    #[inline]
    fn peer_addr(&self) -> SocketAddr {
        self.addr
    }

    #[inline]
    fn egress_socket_type(&self) -> EgressSocketType {
        EgressSocketType::Http
    }

    #[inline]
    fn tcp_sock_speed_limit(&self) -> &TcpSockSpeedLimitConfig {
        &self.shared_config.tcp_sock_speed_limit
    }

    #[inline]
    fn expire_datetime(&self) -> Option<Timestamp> {
        self.shared_config.expire_datetime
    }

    #[inline]
    fn egress_info(&self) -> EgressInfo {
        self.egress_info.clone()
    }

    async fn tcp_setup_connection(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcTcpConnectionTaskRemoteStats,
    ) -> TcpConnectResult {
        self.http_connect_new_tcp_connection(
            escaper,
            task_conf,
            egress_notes,
            task_notes,
            task_stats,
        )
        .await
    }

    async fn nested_tcp_connect(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
    ) -> NestedTcpConnectResult {
        self.http_connect_nested_tcp_connect(escaper, task_conf, egress_notes, task_notes)
            .await
    }

    async fn tls_setup_connection(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcTcpConnectionTaskRemoteStats,
    ) -> TcpConnectResult {
        self.http_connect_new_tls_connection(
            escaper,
            task_conf,
            egress_notes,
            task_notes,
            task_stats,
        )
        .await
    }

    async fn open_tls_http_connection(
        &self,
        escaper: &ProxyFloatEscaper,
        escaper_arc: ArcEscaper,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
    ) -> Result<TlsHttpConnection, TcpConnectError> {
        self.open_tls_http_connection(escaper, escaper_arc, task_conf, egress_notes, task_notes)
            .await
    }

    async fn new_http_forward_connection(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> Result<BoxHttpForwardConnection, TcpConnectError> {
        self.http_forward_new_connection(escaper, task_conf, egress_notes, task_notes, task_stats)
            .await
    }

    async fn new_https_forward_connection(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> Result<BoxHttpForwardConnection, TcpConnectError> {
        self.https_forward_new_connection(escaper, task_conf, egress_notes, task_notes, task_stats)
            .await
    }

    async fn udp_setup_connection(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &UdpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcUdpConnectTaskRemoteStats,
    ) -> UdpConnectResult {
        self.http_upgrade_new_udp_connection(
            escaper,
            task_conf,
            egress_notes,
            task_notes,
            task_stats,
        )
        .await
    }

    async fn nested_udp_connect(
        &self,
        escaper: &ProxyFloatEscaper,
        task_conf: &UdpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
    ) -> UdpConnectResult {
        self.http_upgrade_nested_udp_connect(escaper, task_conf, egress_notes, task_notes)
            .await
    }

    async fn udp_setup_relay(
        &self,
        _escaper: &ProxyFloatEscaper,
        _task_conf: &UdpRelayTaskConf<'_>,
        _egress_notes: &mut EgressNotes,
        _task_notes: &ServerTaskNotes,
        _task_stats: ArcUdpRelayTaskRemoteStats,
    ) -> UdpRelaySetupResult {
        Err(UdpConnectError::MethodUnavailable)
    }
}
