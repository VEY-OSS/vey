/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use slog::Logger;

use vey_daemon::stat::remote::{ArcTcpConnectionTaskRemoteStats, ArcUdpConnectTaskRemoteStats};
use vey_types::collection::{SelectiveVec, SelectiveVecBuilder};
use vey_types::metrics::NodeName;
use vey_types::net::{
    Host, HttpForwardCapability, OpensslClientConfig, SocksAuth, UpstreamAddr, WeightedUpstreamAddr,
};

use super::{
    ArcEscaper, ArcEscaperStats, EgressNotes, Escaper, EscaperExt, EscaperInternal,
    EscaperRegistry, EscaperStats, TlsHttpConnection,
};
use crate::audit::AuditContext;
use crate::auth::UserUpstreamTrafficStatsList;
use crate::config::escaper::stack_socks5s::StackSocks5sEscaperConfig;
use crate::config::escaper::{AnyEscaperConfig, EscaperConfig};
use crate::escape::proxy_socks5s::ProxySocks5sEscaperStats;
use crate::module::ftp_over_http::{
    ArcFtpTaskRemoteControlStats, ArcFtpTaskRemoteTransferStats, BoxFtpConnectContext,
    BoxFtpRemoteConnection, DirectFtpConnectContext,
};
use crate::module::http_forward::{
    ArcHttpForwardTaskRemoteStats, BoxHttpForwardConnection, BoxHttpForwardContext,
    DirectHttpForwardContext,
};
use crate::module::tcp_connect::{
    NestedTcpConnectResult, TcpConnectError, TcpConnectResult, TcpConnectTaskConf,
    TlsConnectTaskConf,
};
use crate::module::udp_connect::{UdpConnectError, UdpConnectResult, UdpConnectTaskConf};
use crate::module::udp_relay::{ArcUdpRelayTaskRemoteStats, UdpRelaySetupResult, UdpRelayTaskConf};
use crate::serve::ServerTaskNotes;

mod http_forward;
mod socks5_connect;
mod tcp_connect;
mod tls_handshake;

pub(super) struct StackSocks5sEscaper {
    config: Arc<StackSocks5sEscaperConfig>,
    stats: Arc<ProxySocks5sEscaperStats>,
    next: ArcEscaper,
    proxy_nodes: SelectiveVec<WeightedUpstreamAddr>,
    auth_info: SocksAuth,
    tls_config: OpensslClientConfig,
    escape_logger: Option<Logger>,
}

impl StackSocks5sEscaper {
    fn new_obj<F>(
        config: StackSocks5sEscaperConfig,
        stats: Arc<ProxySocks5sEscaperStats>,
        mut fetch_escaper: F,
    ) -> anyhow::Result<ArcEscaper>
    where
        F: FnMut(&NodeName) -> ArcEscaper,
    {
        let next = fetch_escaper(&config.next);
        let mut nodes_builder = SelectiveVecBuilder::new();
        for node in &config.proxy_nodes {
            nodes_builder.insert(node.clone());
        }
        let proxy_nodes = nodes_builder
            .build()
            .ok_or_else(|| anyhow!("no next proxy node set"))?;
        let auth_info = config.auth_info();

        let tls_config = config
            .tls_config
            .build()
            .context("failed to build tls config")?;

        let escape_logger = config.get_escape_logger();

        stats.set_extra_tags(config.extra_metrics_tags.clone());

        let escaper = StackSocks5sEscaper {
            config: Arc::new(config),
            stats,
            next,
            proxy_nodes,
            auth_info,
            tls_config,
            escape_logger,
        };

        Ok(Arc::new(escaper))
    }

    pub(super) fn prepare_initial(config: StackSocks5sEscaperConfig) -> anyhow::Result<ArcEscaper> {
        let stats = Arc::new(ProxySocks5sEscaperStats::new(config.name()));
        StackSocks5sEscaper::new_obj(config, stats, super::registry::get_or_insert_default)
    }

    fn prepare_reload(
        config: StackSocks5sEscaperConfig,
        stats: Arc<ProxySocks5sEscaperStats>,
        registry: &mut EscaperRegistry,
    ) -> anyhow::Result<ArcEscaper> {
        StackSocks5sEscaper::new_obj(config, stats, |name| registry.get_or_insert_default(name))
    }

    fn get_next_proxy(&self, task_notes: &ServerTaskNotes, target_host: &Host) -> &UpstreamAddr {
        self.select_consistent(
            &self.proxy_nodes,
            self.config.proxy_pick_policy,
            task_notes,
            target_host,
        )
        .inner()
    }

    fn fetch_user_upstream_io_stats(
        &self,
        task_notes: &ServerTaskNotes,
    ) -> UserUpstreamTrafficStatsList {
        task_notes.fetch_upstream_traffic_stats(self.name(), self.stats.share_extra_tags())
    }
}

impl EscaperExt for StackSocks5sEscaper {}

#[async_trait]
impl Escaper for StackSocks5sEscaper {
    fn name(&self) -> &NodeName {
        self.config.name()
    }

    fn get_escape_stats(&self) -> Option<ArcEscaperStats> {
        Some(Arc::clone(&self.stats) as ArcEscaperStats)
    }

    async fn publish(&self, _data: &str) -> anyhow::Result<()> {
        Err(anyhow!("not implemented"))
    }

    async fn tcp_setup_connection(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcTcpConnectionTaskRemoteStats,
        _audit_ctx: &mut AuditContext,
    ) -> TcpConnectResult {
        egress_notes.escaper.clone_from(&self.config.name);
        self.socks5_new_tcp_connection(task_conf, egress_notes, task_notes, task_stats)
            .await
    }

    async fn tls_setup_connection(
        &self,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcTcpConnectionTaskRemoteStats,
        _audit_ctx: &mut AuditContext,
    ) -> TcpConnectResult {
        egress_notes.escaper.clone_from(&self.config.name);
        self.socks5_new_tls_connection(task_conf, egress_notes, task_notes, task_stats)
            .await
    }

    async fn tls_setup_http_connection(
        &self,
        escaper: ArcEscaper,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        _audit_ctx: &mut AuditContext,
    ) -> Result<TlsHttpConnection, TcpConnectError> {
        egress_notes.escaper.clone_from(&self.config.name);
        self.open_tls_http_connection(escaper, task_conf, egress_notes, task_notes)
            .await
    }

    async fn udp_setup_connection(
        &self,
        _task_conf: &UdpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        _task_notes: &ServerTaskNotes,
        _task_stats: ArcUdpConnectTaskRemoteStats,
    ) -> UdpConnectResult {
        egress_notes.escaper.clone_from(&self.config.name);
        Err(UdpConnectError::MethodUnavailable)
    }

    async fn udp_setup_relay(
        &self,
        _task_conf: &UdpRelayTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        _task_notes: &ServerTaskNotes,
        _task_stats: ArcUdpRelayTaskRemoteStats,
    ) -> UdpRelaySetupResult {
        egress_notes.escaper.clone_from(&self.config.name);
        Err(UdpConnectError::MethodUnavailable)
    }

    fn new_http_forward_context(&self, escaper: ArcEscaper) -> BoxHttpForwardContext {
        let ctx = DirectHttpForwardContext::new(escaper);
        Box::new(ctx)
    }

    async fn new_ftp_connect_context(
        &self,
        escaper: ArcEscaper,
        task_conf: &TcpConnectTaskConf<'_>,
        _task_notes: &ServerTaskNotes,
    ) -> BoxFtpConnectContext {
        Box::new(DirectFtpConnectContext::new(
            escaper,
            task_conf.upstream.clone(),
        ))
    }
}

#[async_trait]
impl EscaperInternal for StackSocks5sEscaper {
    fn _resolver(&self) -> &NodeName {
        self.config.resolver()
    }

    fn _depend_on_escaper(&self, name: &NodeName) -> bool {
        self.config.next.eq(name)
    }

    fn _clone_config(&self) -> AnyEscaperConfig {
        let config = &*self.config;
        AnyEscaperConfig::StackSocks5s(config.clone())
    }

    fn _reload(
        &self,
        config: AnyEscaperConfig,
        registry: &mut EscaperRegistry,
    ) -> anyhow::Result<ArcEscaper> {
        let AnyEscaperConfig::StackSocks5s(config) = config else {
            return Err(anyhow!("invalid escaper config type"));
        };
        let stats = Arc::clone(&self.stats);
        StackSocks5sEscaper::prepare_reload(config, stats, registry)
    }

    fn _local_http_forward_capability(&self) -> HttpForwardCapability {
        let mut capability = HttpForwardCapability::default();
        capability.set_session_auth(true);
        capability
    }

    async fn _nested_tcp_connect(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
    ) -> NestedTcpConnectResult {
        egress_notes.escaper.clone_from(&self.config.name);
        self.socks5_nested_tcp_connect(task_conf, egress_notes, task_notes)
            .await
    }

    async fn _nested_udp_connect(
        &self,
        _task_conf: &UdpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        _task_notes: &ServerTaskNotes,
    ) -> UdpConnectResult {
        egress_notes.escaper.clone_from(&self.config.name);
        Err(UdpConnectError::MethodUnavailable)
    }

    async fn _new_http_forward_connection(
        &self,
        task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> Result<BoxHttpForwardConnection, TcpConnectError> {
        egress_notes.escaper.clone_from(&self.config.name);
        self.http_forward_new_connection(task_conf, egress_notes, task_notes, task_stats)
            .await
    }

    async fn _new_https_forward_connection(
        &self,
        task_conf: &TlsConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        task_notes: &ServerTaskNotes,
        task_stats: ArcHttpForwardTaskRemoteStats,
    ) -> Result<BoxHttpForwardConnection, TcpConnectError> {
        egress_notes.escaper.clone_from(&self.config.name);
        self.https_forward_new_connection(task_conf, egress_notes, task_notes, task_stats)
            .await
    }

    async fn _new_ftp_control_connection(
        &self,
        _task_conf: &TcpConnectTaskConf<'_>,
        egress_notes: &mut EgressNotes,
        _task_notes: &ServerTaskNotes,
        _task_stats: ArcFtpTaskRemoteControlStats,
    ) -> Result<BoxFtpRemoteConnection, TcpConnectError> {
        egress_notes.escaper.clone_from(&self.config.name);
        Err(TcpConnectError::MethodUnavailable)
    }

    async fn _new_ftp_transfer_connection(
        &self,
        _task_conf: &TcpConnectTaskConf<'_>,
        transfer_egress_notes: &mut EgressNotes,
        _control_egress_notes: &EgressNotes,
        _task_notes: &ServerTaskNotes,
        _task_stats: ArcFtpTaskRemoteTransferStats,
        _ftp_server: &UpstreamAddr,
    ) -> Result<BoxFtpRemoteConnection, TcpConnectError> {
        transfer_egress_notes.escaper.clone_from(&self.config.name);
        Err(TcpConnectError::MethodUnavailable)
    }
}
