/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::any::Any;
use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;

use vey_daemon::stat::remote::{ArcTcpConnectionTaskRemoteStats, ArcUdpConnectTaskRemoteStats};
use vey_types::collection::{SelectiveItem, SelectivePickPolicy, SelectiveVec};
use vey_types::metrics::NodeName;
use vey_types::net::{Host, HttpForwardCapability, UpstreamAddr};

use crate::audit::AuditContext;
use crate::config::escaper::AnyEscaperConfig;
use crate::module::ftp_over_http::{
    ArcFtpTaskRemoteControlStats, ArcFtpTaskRemoteTransferStats, BoxFtpConnectContext,
    BoxFtpRemoteConnection,
};
use crate::module::http_forward::{
    ArcHttpForwardTaskRemoteStats, BoxHttpForwardConnection, BoxHttpForwardContext,
};
use crate::module::tcp_connect::{
    NestedTcpConnectResult, TcpConnectError, TcpConnectResult, TcpConnectTaskConf, TcpConnection,
    TlsConnectTaskConf,
};
use crate::module::udp_connect::{UdpConnectResult, UdpConnectTaskConf};
use crate::module::udp_relay::{ArcUdpRelayTaskRemoteStats, UdpRelaySetupResult, UdpRelayTaskConf};
use crate::serve::ServerTaskNotes;

mod registry;
use registry::EscaperRegistry;
pub(crate) use registry::{foreach as foreach_escaper, get_names, get_or_insert_default};

mod peer_health;
pub(crate) use peer_health::PeerHealth;
use peer_health::PeerHealthTable;

mod stats;
pub(crate) use stats::{
    ArcEscaperStats, EscaperForbiddenSnapshot, EscaperForbiddenStats, EscaperStats,
    EscaperTcpConnectSnapshot, EscaperTcpStats, EscaperTlsSnapshot, EscaperTlsStats,
    EscaperUdpStats, RouteEscaperSnapshot, RouteEscaperStats,
};

mod egress_path;
pub(crate) use egress_path::EgressPathSelection;

mod egress_notes;
pub(crate) use egress_notes::{EgressNotes, EgressSocketType};

mod comply_audit;
mod comply_context;
mod direct_fixed;
mod direct_float;
mod divert_tcp;
mod dummy_deny;
mod proxy_float;
mod proxy_http;
mod proxy_https;
mod proxy_socks5;
mod proxy_socks5s;
mod route_client;
mod route_failover;
mod route_geoip;
mod route_mapping;
mod route_query;
mod route_resolved;
mod route_select;
mod route_upstream;
mod stack_http;
mod stack_https;
mod stack_socks5;
mod stack_socks5s;
mod trick_float;

mod ops;
pub use ops::load_all;
pub(crate) use ops::{
    get_escaper, reload, update_dependency_to_auditor, update_dependency_to_resolver,
};

/// Functions in this trait should only be called from registry module,
/// as Escaper and its reload notifier should be locked together.
/// If not locked, there may be reload notify during getting Escaper and
/// its notifier, which will lead to missing of the notification.
#[async_trait]
pub(crate) trait EscaperInternal {
    fn _resolver(&self) -> &NodeName;
    fn _auditor(&self) -> Option<&NodeName> {
        None
    }
    fn _depend_on_escaper(&self, name: &NodeName) -> bool;

    fn _clone_config(&self) -> AnyEscaperConfig;

    fn _reload(
        &self,
        config: AnyEscaperConfig,
        registry: &mut EscaperRegistry,
    ) -> anyhow::Result<ArcEscaper>;

    fn _clean_to_offline(&self) {}

    fn _local_http_forward_capability(&self) -> HttpForwardCapability {
        HttpForwardCapability::default()
    }

    async fn _check_out_next_escaper(
        &self,
        _task_notes: &ServerTaskNotes,
        _upstream: &UpstreamAddr,
    ) -> Option<ArcEscaper> {
        None
    }
    fn _update_audit_context(&self, _audit_ctx: &mut AuditContext) {}
    fn _update_egress_path(&self, _task_notes: &ServerTaskNotes) {}

    #[allow(unused)]
    async fn _nested_tcp_connect(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
    ) -> NestedTcpConnectResult;

    #[allow(unused)]
    async fn _nested_udp_connect(
        &self,
        task_conf: &UdpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
    ) -> UdpConnectResult;

    async fn _new_http_forward_connection(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> Result<BoxHttpForwardConnection, TcpConnectError>;

    async fn _new_https_forward_connection(
        &self,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> Result<BoxHttpForwardConnection, TcpConnectError>;

    async fn _new_ftp_control_connection(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcFtpTaskRemoteControlStats,
    ) -> Result<BoxFtpRemoteConnection, TcpConnectError>;
    async fn _new_ftp_transfer_connection(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        transfer_egress_notes: &mut EgressNotes,
        control_egress_notes: &EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcFtpTaskRemoteTransferStats,
        ftp_server: &UpstreamAddr,
    ) -> Result<BoxFtpRemoteConnection, TcpConnectError>;

    fn _trick_float_weight(&self) -> u8 {
        0
    }
}

/// Recovers a concrete `Arc<T>` from [`ArcEscaper`].
///
/// The blanket impl covers sized values only, so a call on `Arc<dyn Escaper>`
/// goes through the concrete vtable and `Arc::downcast` sees the real type.
pub(crate) trait EscaperAny: Any + Send + Sync {
    fn into_arc_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

impl<T> EscaperAny for T
where
    T: Any + Send + Sync,
{
    fn into_arc_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

#[async_trait]
pub(crate) trait Escaper: EscaperInternal + EscaperAny {
    fn name(&self) -> &NodeName;
    fn get_escape_stats(&self) -> Option<ArcEscaperStats> {
        None
    }
    fn ref_route_stats(&self) -> Option<&Arc<RouteEscaperStats>> {
        None
    }

    fn prepare_reused_http_forward_connection(
        &self,
        mut connection: BoxHttpForwardConnection,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> BoxHttpForwardConnection {
        let all_user_stats = if let Some(escaper_stats) = self.get_escape_stats() {
            task_notes.fetch_upstream_traffic_stats(
                escaper_stats.name(),
                escaper_stats.share_extra_tags(),
            )
        } else {
            Default::default()
        };
        connection
            .0
            .update_stats(&task_stats, all_user_stats.clone());
        connection.1.update_stats(&task_stats, all_user_stats);
        connection
    }

    async fn publish(&self, data: &str) -> anyhow::Result<()>;

    async fn tcp_setup_connection(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcTcpConnectionTaskRemoteStats,
        audit_ctx: &mut AuditContext,
    ) -> TcpConnectResult;

    /// TLS connect when the application protocol is already fixed.
    ///
    /// Handshake, then attach task + user stats on the TLS plaintext. Use this
    /// when ALPN is a single known protocol (`tls_stream`, HTTPS forward, and
    /// other tasks that will not branch after the handshake). Escaper IO stats
    /// stay on the TCP layer under TLS.
    async fn tls_setup_connection(
        &self,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcTcpConnectionTaskRemoteStats,
        audit_ctx: &mut AuditContext,
    ) -> TcpConnectResult;

    /// TLS handshake, then HTTP/2 or HTTP/1 from the selected ALPN.
    ///
    /// `escaper` is the `Arc` of this escaper. A route passes the next hop's
    /// `Arc` when it delegates. HTTP/1 carries the leaf that connected.
    async fn tls_setup_http_connection(
        &self,
        escaper: ArcEscaper,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        audit_ctx: &mut AuditContext,
    ) -> Result<TlsHttpConnection, TcpConnectError>;

    async fn udp_setup_connection(
        &self,
        task_conf: &UdpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcUdpConnectTaskRemoteStats,
    ) -> UdpConnectResult;

    async fn udp_setup_relay(
        &self,
        task_conf: &UdpRelayTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcUdpRelayTaskRemoteStats,
    ) -> UdpRelaySetupResult;

    fn new_http_forward_context(&self, escaper: ArcEscaper) -> BoxHttpForwardContext;

    async fn new_ftp_connect_context(
        &self,
        escaper: ArcEscaper,
        task_conf: &TcpConnectTaskConf<'_>,
        task_notes: &ServerTaskNotes,
    ) -> BoxFtpConnectContext;
}

pub(crate) type ArcEscaper = Arc<dyn Escaper + Send + Sync>;

impl dyn Escaper + Send + Sync {
    /// Downcast to `Arc<T>` when the concrete escaper is `T`.
    ///
    /// The returned arc shares this allocation. A type mismatch yields `None`.
    pub(crate) fn downcast<T>(self: &Arc<Self>) -> Option<Arc<T>>
    where
        T: Escaper,
    {
        Arc::clone(self).into_arc_any().downcast().ok()
    }
}

/// HTTP connection produced by [`Escaper::tls_setup_http_connection`].
pub(crate) enum TlsHttpConnection {
    /// HTTP/2 over the negotiated TLS session. Interface count is `tcp_connect`.
    H2(TcpConnection),
    /// HTTP/1 over the negotiated TLS session. Interface count is HTTPS forward.
    ///
    /// The escaper is the leaf that connected, so a later keepalive checkout
    /// counts on that leaf.
    H1(BoxHttpForwardConnection, ArcEscaper),
}

pub(crate) trait EscaperExt: Escaper {
    fn select_consistent<'a, 'b, T>(
        &'a self,
        nodes: &'b SelectiveVec<T>,
        pick_policy: SelectivePickPolicy,
        task_notes: &'a ServerTaskNotes,
        host: &'a Host,
    ) -> &'b T
    where
        T: SelectiveItem,
    {
        #[derive(Hash)]
        struct ConsistentKey<'a> {
            client_ip: IpAddr,
            user: Option<&'a str>,
            host: &'a Host,
        }

        match pick_policy {
            SelectivePickPolicy::Random => nodes.pick_random(),
            SelectivePickPolicy::Serial => nodes.pick_serial(),
            SelectivePickPolicy::RoundRobin => nodes.pick_round_robin(),
            SelectivePickPolicy::Ketama => {
                let key = ConsistentKey {
                    client_ip: task_notes.client_ip(),
                    user: task_notes.raw_user_name().map(|s| s.as_ref()),
                    host,
                };
                nodes.pick_ketama(&key)
            }
            SelectivePickPolicy::Rendezvous => {
                let key = ConsistentKey {
                    client_ip: task_notes.client_ip(),
                    user: task_notes.raw_user_name().map(|s| s.as_ref()),
                    host,
                };
                nodes.pick_rendezvous(&key)
            }
            SelectivePickPolicy::JumpHash => {
                let key = ConsistentKey {
                    client_ip: task_notes.client_ip(),
                    user: task_notes.raw_user_name().map(|s| s.as_ref()),
                    host,
                };
                nodes.pick_jump(&key)
            }
        }
    }
}

#[cfg(test)]
#[test]
fn arc_escaper_downcast_to_concrete_arc() {
    let escaper = dummy_deny::DummyDenyEscaper::prepare_default(&NodeName::new_static("dummy"));

    let concrete = escaper
        .downcast::<dummy_deny::DummyDenyEscaper>()
        .expect("concrete escaper");
    let restored: ArcEscaper = Arc::<dummy_deny::DummyDenyEscaper>::clone(&concrete);
    assert!(Arc::ptr_eq(&escaper, &restored));
    assert_eq!(
        concrete.get_escape_stats().unwrap().name().as_str(),
        "dummy"
    );

    assert!(escaper.downcast::<proxy_http::ProxyHttpEscaper>().is_none());
}
