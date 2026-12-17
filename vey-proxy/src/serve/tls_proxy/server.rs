/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use arc_swap::{ArcSwap, ArcSwapOption};
use async_trait::async_trait;
use openssl::ssl::NameType;
#[cfg(feature = "quic")]
use quinn::Connection;
use slog::Logger;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio_rustls::server::TlsStream;

use vey_daemon::listen::{
    AcceptQuicServer, AcceptTcpServer, AcceptUdpServer, AcceptedUdpPacketReceiver,
    AcceptedUdpPacketSender, ListenStats, ListenTcpRuntime,
};
use vey_daemon::server::{BaseServer, ClientConnectionInfo, ServerReloadCommand};
use vey_io_ext::{AsyncStream, IdleWheel};
use vey_openssl::SslStream;
use vey_types::acl::{AclAction, AclNetworkRule};
use vey_types::metrics::NodeName;
use vey_types::net::{Host, OpensslTicketKey, RollingTicketer};
use vey_types::route::HostMatch;

use super::host::TlsProxyHost;
use super::task::{CommonTaskContext, TlsAcceptTask, TlsRelayTask};
use crate::audit::{AuditContext, AuditHandle};
use crate::config::server::tls_proxy::TlsProxyServerConfig;
use crate::config::server::{AnyServerConfig, ServerConfig};
use crate::escape::ArcEscaper;
use crate::serve::tcp_stream::TcpStreamServerStats;
use crate::serve::{
    ArcServer, ArcServerInternal, ArcServerStats, Server, ServerInternal, ServerQuitPolicy,
    ServerRegistry, ServerStats, ServerTaskNotes, WrapArcServer,
};
use crate::site::SiteContext;

pub(crate) struct TlsProxyServer {
    config: Arc<TlsProxyServerConfig>,
    server_stats: Arc<TcpStreamServerStats>,
    listen_stats: Arc<ListenStats>,
    tls_rolling_ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
    ingress_net_filter: Option<AclNetworkRule>,
    reload_sender: broadcast::Sender<ServerReloadCommand<()>>,
    task_logger: Option<Logger>,
    hosts: ArcSwap<HostMatch<Arc<TlsProxyHost>>>,

    escaper: ArcSwap<ArcEscaper>,
    audit_handle: ArcSwapOption<AuditHandle>,
    quit_policy: Arc<ServerQuitPolicy>,
    idle_wheel: Arc<IdleWheel>,
    reload_version: usize,
}

impl TlsProxyServer {
    fn new(
        config: Arc<TlsProxyServerConfig>,
        server_stats: Arc<TcpStreamServerStats>,
        listen_stats: Arc<ListenStats>,
        tls_rolling_ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
        version: usize,
    ) -> anyhow::Result<Self> {
        let group = crate::site::get_or_insert_default(&config.site_group);
        let keyless = crate::keyless::keyless_provider(config.use_keyless)?;
        let hosts = group.sites_by_host().try_build_arc_filtered(|site| {
            TlsProxyHost::try_build(
                Arc::clone(site),
                tls_rolling_ticketer.clone(),
                keyless.clone(),
            )
        })?;

        let reload_sender = ServerReloadCommand::new_sender();

        let ingress_net_filter = config
            .ingress_net_filter
            .as_ref()
            .map(|builder| builder.build());

        let task_logger = config.get_task_logger();
        let idle_wheel = IdleWheel::spawn(config.task_idle_check_interval);

        server_stats.set_extra_tags(config.extra_metrics_tags.clone());

        let escaper = Arc::new(crate::escape::get_or_insert_default(config.escaper()));
        let audit_handle = config.get_audit_handle()?;

        Ok(TlsProxyServer {
            config,
            server_stats,
            listen_stats,
            tls_rolling_ticketer,
            ingress_net_filter,
            reload_sender,
            task_logger,
            hosts: ArcSwap::from_pointee(hosts),
            escaper: ArcSwap::new(escaper),
            audit_handle: ArcSwapOption::new(audit_handle),
            quit_policy: Arc::new(ServerQuitPolicy::default()),
            idle_wheel,
            reload_version: version,
        })
    }

    pub(crate) fn prepare_initial(
        config: TlsProxyServerConfig,
    ) -> anyhow::Result<ArcServerInternal> {
        let config = Arc::new(config);
        let server_stats = Arc::new(TcpStreamServerStats::new(config.name()));
        let listen_stats = Arc::new(ListenStats::new(config.name()));

        let tls_rolling_ticketer = if let Some(c) = &config.tls_ticketer {
            let ticketer = c
                .build_and_spawn_updater()
                .context("failed to create tls rolling ticketer")?;
            Some(ticketer)
        } else {
            None
        };

        let server =
            TlsProxyServer::new(config, server_stats, listen_stats, tls_rolling_ticketer, 1)?;
        Ok(Arc::new(server))
    }

    fn prepare_reload(&self, config: TlsProxyServerConfig) -> anyhow::Result<TlsProxyServer> {
        let config = Arc::new(config);
        let server_stats = Arc::clone(&self.server_stats);
        let listen_stats = Arc::clone(&self.listen_stats);

        let tls_rolling_ticketer = if self.config.tls_ticketer.eq(&config.tls_ticketer) {
            self.tls_rolling_ticketer.clone()
        } else if let Some(c) = &config.tls_ticketer {
            let ticketer = c
                .build_and_spawn_updater()
                .context("failed to create tls rolling ticketer")?;
            Some(ticketer)
        } else {
            None
        };

        let server = TlsProxyServer::new(
            config,
            server_stats,
            listen_stats,
            tls_rolling_ticketer,
            self.reload_version + 1,
        )?;
        Ok(server)
    }

    fn drop_early(&self, client_addr: SocketAddr) -> bool {
        if let Some(ingress_net_filter) = &self.ingress_net_filter {
            let (_, action) = ingress_net_filter.check(client_addr.ip());
            match action {
                AclAction::Permit | AclAction::PermitAndLog => {}
                AclAction::Forbid | AclAction::ForbidAndLog => {
                    self.listen_stats.add_dropped();
                    return true;
                }
            }
        }

        false
    }

    fn audit_context(&self) -> AuditContext {
        AuditContext::new(self.audit_handle.load_full())
    }

    fn get_common_task_context(&self, cc_info: ClientConnectionInfo) -> CommonTaskContext {
        CommonTaskContext {
            server_config: self.config.clone(),
            server_stats: self.server_stats.clone(),
            server_quit_policy: self.quit_policy.clone(),
            idle_wheel: self.idle_wheel.clone(),
            escaper: self.escaper.load().as_ref().clone(),
            cc_info,
            task_logger: self.task_logger.clone(),
        }
    }

    async fn run_relay_task<S>(&self, stream: S, cc_info: ClientConnectionInfo, sni_host: Host)
    where
        S: AsyncStream + 'static,
        S::R: AsyncRead + Send + Sync + Unpin + 'static,
        S::W: AsyncWrite + Send + Sync + Unpin + 'static,
    {
        let Some(host) = self.get_proxy_host(&sni_host) else {
            self.server_stats.forbidden.add_dest_denied();
            return;
        };
        let site_ctx = SiteContext::new(
            Arc::clone(host.site()),
            Arc::clone(host.egress()),
            self.config.name(),
            self.server_stats.share_extra_tags(),
        );
        let task_notes = ServerTaskNotes::new(cc_info.clone(), None, Duration::ZERO);
        let ctx = self.get_common_task_context(cc_info);
        TlsRelayTask::new(
            ctx,
            host,
            sni_host,
            self.audit_context(),
            task_notes,
            site_ctx,
        )
        .into_running_from_tls(stream)
        .await;
    }

    fn get_proxy_host(&self, sni_host: &Host) -> Option<Arc<TlsProxyHost>> {
        let hosts = self.hosts.load();
        hosts.get(sni_host).cloned()
    }
}

impl ServerInternal for TlsProxyServer {
    fn _clone_config(&self) -> AnyServerConfig {
        AnyServerConfig::TlsProxy(self.config.as_ref().clone())
    }

    fn _depend_on_server(&self, _name: &NodeName) -> bool {
        false
    }

    fn _reload_config_notify_runtime(&self) {
        let cmd = ServerReloadCommand::ReloadVersion(self.reload_version);
        let _ = self.reload_sender.send(cmd);
    }

    fn _update_next_servers_in_place(&self) {}

    fn _update_escaper_in_place(&self) {
        let escaper = crate::escape::get_or_insert_default(self.config.escaper());
        self.escaper.store(Arc::new(escaper));
    }

    fn _update_user_group_in_place(&self) {}

    fn _site_group(&self) -> &NodeName {
        &self.config.site_group
    }

    fn _update_site_group_in_place(&self) -> anyhow::Result<()> {
        let group = crate::site::get_or_insert_default(&self.config.site_group);
        let keyless = crate::keyless::keyless_provider(self.config.use_keyless)?;
        let hosts = group.sites_by_host().try_build_arc_filtered(|site| {
            TlsProxyHost::try_build(
                Arc::clone(site),
                self.tls_rolling_ticketer.clone(),
                keyless.clone(),
            )
        })?;
        self.hosts.store(Arc::new(hosts));
        Ok(())
    }

    fn _update_audit_handle_in_place(&self) -> anyhow::Result<()> {
        let audit_handle = self.config.get_audit_handle()?;
        self.audit_handle.store(audit_handle);
        Ok(())
    }

    fn _reload_with_old_notifier(
        &self,
        config: AnyServerConfig,
        _registry: &mut ServerRegistry,
    ) -> anyhow::Result<ArcServerInternal> {
        if let AnyServerConfig::TlsProxy(config) = config {
            let mut server = self.prepare_reload(config)?;
            server.reload_sender = self.reload_sender.clone();
            Ok(Arc::new(server))
        } else {
            Err(anyhow!(
                "config type mismatch: expect {}, actual {}",
                self.config.r#type(),
                config.r#type()
            ))
        }
    }

    fn _reload_with_new_notifier(
        &self,
        config: AnyServerConfig,
        _registry: &mut ServerRegistry,
    ) -> anyhow::Result<ArcServerInternal> {
        if let AnyServerConfig::TlsProxy(config) = config {
            let server = self.prepare_reload(config)?;
            Ok(Arc::new(server))
        } else {
            Err(anyhow!(
                "config type mismatch: expect {}, actual {}",
                self.config.r#type(),
                config.r#type()
            ))
        }
    }

    fn _start_runtime(&self, server: ArcServer) -> anyhow::Result<()> {
        let Some(listen_config) = &self.config.listen else {
            return Ok(());
        };
        let listen_stats = server.get_listen_stats();
        let mut runtime = ListenTcpRuntime::new(WrapArcServer(server), listen_stats);
        runtime
            .run_all_instances(
                listen_config,
                self.config.listen_in_worker,
                &self.reload_sender,
            )
            .map(|_| self.server_stats.set_online())
    }

    fn _abort_runtime(&self) {
        let _ = self.reload_sender.send(ServerReloadCommand::QuitRuntime);
        self.server_stats.set_offline();
    }
}

impl BaseServer for TlsProxyServer {
    #[inline]
    fn name(&self) -> &NodeName {
        self.config.name()
    }

    #[inline]
    fn r#type(&self) -> &'static str {
        self.config.r#type()
    }

    #[inline]
    fn version(&self) -> usize {
        self.reload_version
    }
}

#[async_trait]
impl AcceptTcpServer for TlsProxyServer {
    async fn run_tcp_task(&self, stream: TcpStream, cc_info: ClientConnectionInfo) {
        let client_addr = cc_info.client_addr();
        self.server_stats.add_conn(client_addr);
        if self.drop_early(client_addr) {
            return;
        }

        let ctx = self.get_common_task_context(cc_info);
        TlsAcceptTask::new(ctx, self.hosts.load_full(), self.audit_context())
            .into_running(stream)
            .await;
    }
}

#[async_trait]
impl AcceptQuicServer for TlsProxyServer {
    #[cfg(feature = "quic")]
    async fn run_quic_task(&self, _connection: Connection, _cc_info: ClientConnectionInfo) {}
}

#[async_trait]
impl AcceptUdpServer for TlsProxyServer {
    async fn run_udp_task(
        &self,
        _cc_info: ClientConnectionInfo,
        _packet_receiver: AcceptedUdpPacketReceiver,
        _packet_sender: AcceptedUdpPacketSender,
    ) {
    }
}

#[async_trait]
impl Server for TlsProxyServer {
    fn escaper(&self) -> &NodeName {
        self.config.escaper()
    }

    fn user_group(&self) -> &NodeName {
        self.config.user_group()
    }

    fn auditor(&self) -> &NodeName {
        self.config.auditor()
    }

    fn get_server_stats(&self) -> Option<ArcServerStats> {
        Some(self.server_stats.clone())
    }

    fn get_listen_stats(&self) -> Arc<ListenStats> {
        Arc::clone(&self.listen_stats)
    }

    fn alive_count(&self) -> i32 {
        self.server_stats.get_alive_count()
    }

    #[inline]
    fn quit_policy(&self) -> &Arc<ServerQuitPolicy> {
        &self.quit_policy
    }

    async fn run_rustls_task(&self, stream: TlsStream<TcpStream>, cc_info: ClientConnectionInfo) {
        let client_addr = cc_info.client_addr();
        self.server_stats.add_conn(client_addr);
        if self.drop_early(client_addr) {
            return;
        }

        let Some(sni_raw) = stream.get_ref().1.server_name() else {
            self.server_stats.forbidden.add_dest_denied();
            return;
        };
        let Ok(sni_host) = Host::from_str(sni_raw) else {
            self.server_stats.forbidden.add_dest_denied();
            return;
        };
        self.run_relay_task(stream, cc_info, sni_host).await;
    }

    async fn run_openssl_task(&self, stream: SslStream<TcpStream>, cc_info: ClientConnectionInfo) {
        let client_addr = cc_info.client_addr();
        self.server_stats.add_conn(client_addr);
        if self.drop_early(client_addr) {
            return;
        }

        let Some(sni_raw) = stream.ssl().servername(NameType::HOST_NAME) else {
            self.server_stats.forbidden.add_dest_denied();
            return;
        };
        let Ok(sni_host) = Host::from_str(sni_raw) else {
            self.server_stats.forbidden.add_dest_denied();
            return;
        };
        self.run_relay_task(stream, cc_info, sni_host).await;
    }
}
