/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use arc_swap::ArcSwapOption;
use arcstr::ArcStr;
use foldhash::HashMap;
use jiff::Timestamp;
use log::warn;
use once_cell::sync::OnceCell;
use tokio::time::Instant;

use vey_io_ext::{GlobalDatagramLimiter, GlobalLimitGroup, GlobalStreamLimiter};
use vey_keyless_client::KeylessExternalKeyProvider;
use vey_types::acl::{AclAction, AclNetworkRule};
use vey_types::acl_set::AclDstHostRuleSet;
use vey_types::auth::{FactsMatchValue, UserAuthError};
use vey_types::limit::{GaugeSemaphore, GaugeSemaphorePermit, GlobalRateLimitState, RateLimiter};
use vey_types::metrics::{MetricTagMap, NodeName};
use vey_types::net::{ProxyRequestType, UpstreamAddr};
use vey_types::resolve::{ResolveRedirection, ResolveStrategy};

use super::{
    UserForbiddenStats, UserRequestStats, UserSite, UserSiteDurationRecorder, UserSiteStats,
    UserSites, UserTrafficStats, UserTrafficStatsList, UserType, UserUpstreamTrafficStats,
    UserUpstreamTrafficStatsList,
};
use crate::config::auth::{UserAuditConfig, UserConfig};

pub(crate) struct User {
    config: Arc<UserConfig>,
    name: ArcStr,
    group: NodeName,
    started: Instant,
    is_expired: AtomicBool,
    is_blocked: Arc<AtomicBool>,
    request_rate_limit: Option<Arc<RateLimiter<GlobalRateLimitState>>>,
    connection_rate_limit: Option<Arc<RateLimiter<GlobalRateLimitState>>>,
    tcp_all_upload_speed_limit: Option<Arc<GlobalStreamLimiter>>,
    tcp_all_download_speed_limit: Option<Arc<GlobalStreamLimiter>>,
    udp_all_upload_speed_limit: Option<Arc<GlobalDatagramLimiter>>,
    udp_all_download_speed_limit: Option<Arc<GlobalDatagramLimiter>>,
    ingress_net_filter: Option<Arc<AclNetworkRule>>,
    dst_host_filter: Option<Arc<AclDstHostRuleSet>>,
    resolve_redirection: Option<ResolveRedirection>,
    log_rate_limit: Option<Arc<RateLimiter<GlobalRateLimitState>>>,
    forbid_stats: Arc<Mutex<HashMap<NodeName, Arc<UserForbiddenStats>>>>,
    req_stats: Arc<Mutex<HashMap<NodeName, Arc<UserRequestStats>>>>,
    io_stats: Arc<Mutex<HashMap<NodeName, Arc<UserTrafficStats>>>>,
    upstream_io_stats: Arc<Mutex<HashMap<NodeName, Arc<UserUpstreamTrafficStats>>>>,
    req_alive_sem: GaugeSemaphore,
    explicit_sites: UserSites,
    keyless_provider: OnceCell<Arc<KeylessExternalKeyProvider>>,
}

impl User {
    #[inline]
    pub(crate) fn name(&self) -> &ArcStr {
        &self.name
    }

    #[inline]
    pub(crate) fn config(&self) -> &UserConfig {
        &self.config
    }

    pub(crate) fn keyless_provider(
        &self,
    ) -> anyhow::Result<Option<Arc<KeylessExternalKeyProvider>>> {
        let Some(config) = &self.config.keyless else {
            return Ok(None);
        };
        let provider = self
            .keyless_provider
            .get_or_try_init(|| -> anyhow::Result<_> {
                let rt =
                    vey_daemon::runtime::main_handle().context("main runtime handle is not set")?;
                let client = config.build_client_on(rt)?;
                Ok(Arc::new(KeylessExternalKeyProvider::new(client)))
            })?;
        Ok(Some(Arc::clone(provider)))
    }

    #[inline]
    pub(crate) fn task_max_idle_count(&self) -> Option<usize> {
        self.config.task_idle_max_count
    }

    fn update_ingress_net_filter(&mut self) {
        self.ingress_net_filter = self
            .config
            .ingress_net_filter
            .as_ref()
            .map(|builder| Arc::new(builder.build()));
    }

    fn update_dst_host_filter(&mut self) {
        self.dst_host_filter = self
            .config
            .dst_host_filter
            .as_ref()
            .map(|builder| Arc::new(builder.build()));
    }

    fn update_resolve_redirection(&mut self) {
        self.resolve_redirection = self
            .config
            .resolve_redirection
            .as_ref()
            .map(|builder| builder.build());
    }

    pub(super) fn new(
        group: &NodeName,
        config: &Arc<UserConfig>,
        datetime_now: &Timestamp,
    ) -> anyhow::Result<Self> {
        Self::new_with_name(config.name().clone(), group, config, datetime_now)
    }

    pub(super) fn new_unmanaged(
        name: &ArcStr,
        group: &NodeName,
        config: &Arc<UserConfig>,
    ) -> anyhow::Result<Self> {
        let now = Timestamp::now();
        Self::new_with_name(name.clone(), group, config, &now)
    }

    fn new_with_name(
        name: ArcStr,
        group: &NodeName,
        config: &Arc<UserConfig>,
        datetime_now: &Timestamp,
    ) -> anyhow::Result<Self> {
        let request_rate_limit = config
            .request_rate_limit
            .map(|quota| Arc::new(RateLimiter::new_global(quota)));
        let connection_rate_limit = config
            .connection_rate_limit
            .map(|quota| Arc::new(RateLimiter::new_global(quota)));
        let log_rate_limit = config
            .log_rate_limit
            .map(|quota| Arc::new(RateLimiter::new_global(quota)));

        let tcp_all_upload_speed_limit = if let Some(config) = config.tcp_all_upload_speed_limit {
            let limiter = Arc::new(GlobalStreamLimiter::new(GlobalLimitGroup::User, config));
            limiter.clone().tokio_spawn_replenish();
            Some(limiter)
        } else {
            None
        };
        let tcp_all_download_speed_limit = if let Some(config) = config.tcp_all_download_speed_limit
        {
            let limiter = Arc::new(GlobalStreamLimiter::new(GlobalLimitGroup::User, config));
            limiter.clone().tokio_spawn_replenish();
            Some(limiter)
        } else {
            None
        };
        let udp_all_upload_speed_limit = if let Some(config) = config.udp_all_upload_speed_limit {
            let limiter = Arc::new(GlobalDatagramLimiter::new(config));
            limiter.clone().tokio_spawn_replenish();
            Some(limiter)
        } else {
            None
        };
        let udp_all_download_speed_limit = if let Some(config) = config.udp_all_download_speed_limit
        {
            let limiter = Arc::new(GlobalDatagramLimiter::new(config));
            limiter.clone().tokio_spawn_replenish();
            Some(limiter)
        } else {
            None
        };

        let is_expired = AtomicBool::new(config.is_expired(datetime_now));
        let is_blocked = Arc::new(AtomicBool::new(config.block_and_delay.is_some()));

        let explicit_sites = UserSites::new(config.explicit_sites.values(), &name, group)
            .context("failed to build sites config")?;

        let mut user = User {
            name,
            config: Arc::clone(config),
            group: group.clone(),
            started: Instant::now(),
            is_expired,
            is_blocked,
            request_rate_limit,
            connection_rate_limit,
            tcp_all_upload_speed_limit,
            tcp_all_download_speed_limit,
            udp_all_upload_speed_limit,
            udp_all_download_speed_limit,
            ingress_net_filter: None,
            dst_host_filter: None,
            resolve_redirection: None,
            log_rate_limit,
            forbid_stats: Arc::new(Mutex::new(HashMap::default())),
            req_stats: Arc::new(Mutex::new(HashMap::default())),
            io_stats: Arc::new(Mutex::new(HashMap::default())),
            upstream_io_stats: Arc::new(Mutex::new(HashMap::default())),
            req_alive_sem: GaugeSemaphore::new(config.request_alive_max),
            explicit_sites,
            keyless_provider: OnceCell::new(),
        };
        user.update_ingress_net_filter();
        user.update_dst_host_filter();
        user.update_resolve_redirection();
        Ok(user)
    }

    pub(super) fn new_for_reload(
        &self,
        config: &Arc<UserConfig>,
        datetime_now: &Timestamp,
    ) -> anyhow::Result<Self> {
        let request_rate_limit = if let Some(quota) = config.request_rate_limit {
            if let Some(old_limiter) = &self.request_rate_limit {
                if let Some(old_quota) = &self.config.request_rate_limit {
                    if quota.eq(old_quota) {
                        // always use the old rate limiter when possible
                        Some(Arc::clone(old_limiter))
                    } else {
                        Some(Arc::new(RateLimiter::new_global(quota)))
                    }
                } else {
                    unreachable!()
                }
            } else {
                Some(Arc::new(RateLimiter::new_global(quota)))
            }
        } else {
            None
        };

        let connection_rate_limit = if let Some(quota) = config.connection_rate_limit {
            if let Some(old_limiter) = &self.connection_rate_limit {
                if let Some(old_quota) = &self.config.connection_rate_limit {
                    if quota.eq(old_quota) {
                        // always use the old rate limiter when possible
                        Some(Arc::clone(old_limiter))
                    } else {
                        Some(Arc::new(RateLimiter::new_global(quota)))
                    }
                } else {
                    unreachable!()
                }
            } else {
                Some(Arc::new(RateLimiter::new_global(quota)))
            }
        } else {
            None
        };

        let log_rate_limit = if let Some(quota) = config.log_rate_limit {
            if let Some(old_limiter) = &self.log_rate_limit {
                if let Some(old_quota) = &self.config.log_rate_limit {
                    if quota.eq(old_quota) {
                        // always use the old rate limiter when possible
                        Some(Arc::clone(old_limiter))
                    } else {
                        Some(Arc::new(RateLimiter::new_global(quota)))
                    }
                } else {
                    unreachable!()
                }
            } else {
                Some(Arc::new(RateLimiter::new_global(quota)))
            }
        } else {
            None
        };

        // Reuse shared limiters without applying the new quota yet. A failed
        // reload must leave the live user's speed limits unchanged.
        let tcp_all_upload_speed_limit =
            if let Some(limit_config) = config.tcp_all_upload_speed_limit {
                if let Some(old) = self.tcp_all_upload_speed_limit.clone() {
                    Some(old)
                } else {
                    let limiter = Arc::new(GlobalStreamLimiter::new(
                        GlobalLimitGroup::User,
                        limit_config,
                    ));
                    limiter.clone().tokio_spawn_replenish();
                    Some(limiter)
                }
            } else {
                None
            };
        let tcp_all_download_speed_limit =
            if let Some(limit_config) = config.tcp_all_download_speed_limit {
                if let Some(old) = self.tcp_all_download_speed_limit.clone() {
                    Some(old)
                } else {
                    let limiter = Arc::new(GlobalStreamLimiter::new(
                        GlobalLimitGroup::User,
                        limit_config,
                    ));
                    limiter.clone().tokio_spawn_replenish();
                    Some(limiter)
                }
            } else {
                None
            };
        let udp_all_upload_speed_limit =
            if let Some(limit_config) = config.udp_all_upload_speed_limit {
                if let Some(old) = self.udp_all_upload_speed_limit.clone() {
                    Some(old)
                } else {
                    let limiter = Arc::new(GlobalDatagramLimiter::new(limit_config));
                    limiter.clone().tokio_spawn_replenish();
                    Some(limiter)
                }
            } else {
                None
            };
        let udp_all_download_speed_limit =
            if let Some(limit_config) = config.udp_all_download_speed_limit {
                if let Some(old) = self.udp_all_download_speed_limit.clone() {
                    Some(old)
                } else {
                    let limiter = Arc::new(GlobalDatagramLimiter::new(limit_config));
                    limiter.clone().tokio_spawn_replenish();
                    Some(limiter)
                }
            } else {
                None
            };

        // use the expired state from new config for new tasks
        let is_expired = AtomicBool::new(config.is_expired(datetime_now));

        // Shared with the live user; the new block state is applied in
        // commit_reload_shared_state after the whole reload succeeds.
        let is_blocked = Arc::clone(&self.is_blocked);

        let explicit_sites = self
            .explicit_sites
            .new_for_reload(config.explicit_sites.values(), &self.name, &self.group)
            .context("failed to build sites config")?;

        let keyless_provider = OnceCell::new();
        if self.config.keyless == config.keyless
            && let Some(provider) = self.keyless_provider.get()
        {
            let _ = keyless_provider.set(Arc::clone(provider));
        }

        let mut user = User {
            name: self.name.clone(),
            config: Arc::clone(config),
            group: self.group.clone(),
            started: self.started,
            is_expired,
            is_blocked,
            request_rate_limit,
            connection_rate_limit,
            tcp_all_upload_speed_limit,
            tcp_all_download_speed_limit,
            udp_all_upload_speed_limit,
            udp_all_download_speed_limit,
            ingress_net_filter: None,
            dst_host_filter: None,
            resolve_redirection: None,
            log_rate_limit,
            forbid_stats: Arc::clone(&self.forbid_stats),
            req_stats: Arc::clone(&self.req_stats),
            io_stats: Arc::clone(&self.io_stats),
            upstream_io_stats: Arc::clone(&self.upstream_io_stats),
            req_alive_sem: self.req_alive_sem.new_updated(config.request_alive_max),
            explicit_sites,
            keyless_provider,
        };
        if self
            .config
            .ingress_net_filter
            .ne(&config.ingress_net_filter)
        {
            user.update_ingress_net_filter();
        } else {
            user.ingress_net_filter.clone_from(&self.ingress_net_filter);
        }
        if self.config.dst_host_filter.ne(&config.dst_host_filter) {
            user.update_dst_host_filter();
        } else {
            user.dst_host_filter.clone_from(&self.dst_host_filter);
        }
        user.update_resolve_redirection();
        Ok(user)
    }

    /// Apply shared block flag and reused global speed limits after reload succeeds.
    ///
    /// In-flight tasks keep the old user object, so these values live on
    /// shared state and must not change until the new group or dynamic table
    /// is ready to replace the old one.
    pub(super) fn commit_reload_shared_state(&self) {
        if let Some(config) = self.config.tcp_all_upload_speed_limit
            && let Some(limiter) = &self.tcp_all_upload_speed_limit
        {
            limiter.update(config);
        }
        if let Some(config) = self.config.tcp_all_download_speed_limit
            && let Some(limiter) = &self.tcp_all_download_speed_limit
        {
            limiter.update(config);
        }
        if let Some(config) = self.config.udp_all_upload_speed_limit
            && let Some(limiter) = &self.udp_all_upload_speed_limit
        {
            limiter.update(config);
        }
        if let Some(config) = self.config.udp_all_download_speed_limit
            && let Some(limiter) = &self.udp_all_download_speed_limit
        {
            limiter.update(config);
        }

        if self.config.block_and_delay.is_some() {
            self.is_blocked.fetch_or(true, Ordering::Relaxed);
        } else {
            self.is_blocked.fetch_and(false, Ordering::Relaxed);
        }
    }

    /// for user blocked check in idle checking
    pub(crate) fn is_blocked(&self) -> bool {
        self.is_blocked.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn block_and_delay(&self) -> Option<Duration> {
        self.config.block_and_delay
    }

    #[inline]
    pub(super) fn is_expired(&self) -> bool {
        self.is_expired.load(Ordering::Relaxed)
    }

    pub(super) fn check_expired(&self, datetime_now: &Timestamp) -> bool {
        if self.config.is_expired(datetime_now) {
            // TODO log user expire ?
            self.is_expired.swap(true, Ordering::Relaxed);
            true
        } else {
            // it's not possible for expired users to be valid without new config reload
            false
        }
    }

    fn check_client_addr(
        &self,
        addr: SocketAddr,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> Result<(), UserAuthError> {
        let Some(filter) = &self.ingress_net_filter else {
            return Ok(());
        };
        let (_, action) = filter.check(addr.ip());
        if action.forbid_early() {
            forbid_stats.add_src_blocked();
            Err(UserAuthError::BlockedSrcIp(addr))
        } else {
            Ok(())
        }
    }

    pub(super) fn check_anonymous_client_addr(
        &self,
        addr: SocketAddr,
    ) -> Result<(), UserAuthError> {
        let Some(filter) = &self.ingress_net_filter else {
            return Ok(());
        };
        let (_, action) = filter.check(addr.ip());
        if action.forbid_early() {
            Err(UserAuthError::BlockedSrcIp(addr))
        } else {
            Ok(())
        }
    }

    pub(super) fn check_password(
        &self,
        password: &str,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> Result<(), UserAuthError> {
        match self.config.check_password(password) {
            Ok(true) => {}
            Ok(false) => {
                forbid_stats.add_auth_failed();
                return Err(UserAuthError::TokenNotMatch);
            }
            Err(e) => {
                forbid_stats.add_crypto_error();
                warn!("user password check failed: {e}");
                return Err(UserAuthError::CryptoError);
            }
        }
        self.check_local_policy(forbid_stats)
    }

    pub(super) fn check_local_policy(
        &self,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> Result<(), UserAuthError> {
        if self.is_expired() {
            forbid_stats.add_user_expired();
            return Err(UserAuthError::ExpiredUser);
        }
        if let Some(duration) = self.block_and_delay() {
            forbid_stats.add_user_blocked();
            return Err(UserAuthError::BlockedUser(duration));
        }
        Ok(())
    }

    #[inline]
    pub(super) fn match_facts(&self) -> &[FactsMatchValue] {
        &self.config.match_by_facts
    }

    fn fetch_forbidden_stats(
        &self,
        user_type: UserType,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Arc<UserForbiddenStats> {
        let mut map = self.forbid_stats.lock().unwrap();
        let stats = map.entry(server.clone()).or_insert_with(|| {
            Arc::new(UserForbiddenStats::new(
                &self.group,
                self.name.clone(),
                user_type,
                server,
                server_extra_tags,
            ))
        });
        Arc::clone(stats)
    }

    pub(crate) fn all_forbidden_stats(&self) -> Vec<Arc<UserForbiddenStats>> {
        let map = self.forbid_stats.lock().unwrap();
        let mut all_stats = Vec::with_capacity(map.len());
        for stats in map.values() {
            all_stats.push(Arc::clone(stats));
        }
        all_stats
    }

    fn fetch_request_stats(
        &self,
        user_type: UserType,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Arc<UserRequestStats> {
        let mut map = self.req_stats.lock().unwrap();
        let stats = map.entry(server.clone()).or_insert_with(|| {
            Arc::new(UserRequestStats::new(
                &self.group,
                self.name.clone(),
                user_type,
                server,
                server_extra_tags,
            ))
        });
        Arc::clone(stats)
    }

    pub(crate) fn all_request_stats(&self) -> Vec<Arc<UserRequestStats>> {
        let map = self.req_stats.lock().unwrap();
        let mut all_stats = Vec::with_capacity(map.len());
        for stats in map.values() {
            all_stats.push(Arc::clone(stats));
        }
        all_stats
    }

    fn fetch_traffic_stats(
        &self,
        user_type: UserType,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Arc<UserTrafficStats> {
        let mut map = self.io_stats.lock().unwrap();
        let stats = map.entry(server.clone()).or_insert_with(|| {
            Arc::new(UserTrafficStats::new(
                &self.group,
                self.name.clone(),
                user_type,
                server,
                server_extra_tags,
            ))
        });
        Arc::clone(stats)
    }

    pub(crate) fn all_traffic_stats(&self) -> Vec<Arc<UserTrafficStats>> {
        let map = self.io_stats.lock().unwrap();
        let mut all_stats = Vec::with_capacity(map.len());
        for stats in map.values() {
            all_stats.push(Arc::clone(stats));
        }
        all_stats
    }

    fn fetch_upstream_traffic_stats(
        &self,
        user_type: UserType,
        escaper: &NodeName,
        escaper_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Arc<UserUpstreamTrafficStats> {
        let mut map = self.upstream_io_stats.lock().unwrap();
        let stats = map.entry(escaper.clone()).or_insert_with(|| {
            Arc::new(UserUpstreamTrafficStats::new(
                &self.group,
                self.name.clone(),
                user_type,
                escaper,
                escaper_extra_tags,
            ))
        });
        Arc::clone(stats)
    }

    pub(crate) fn all_upstream_traffic_stats(&self) -> Vec<Arc<UserUpstreamTrafficStats>> {
        let map = self.upstream_io_stats.lock().unwrap();
        let mut all_stats = Vec::with_capacity(map.len());
        for stats in map.values() {
            all_stats.push(Arc::clone(stats));
        }
        all_stats
    }

    fn skip_log(&self, forbid_stats: &Arc<UserForbiddenStats>) -> bool {
        if let Some(limit) = &self.log_rate_limit
            && limit.check().is_err()
        {
            forbid_stats.add_log_skipped();
            return true;
        }
        false
    }

    fn check_rate_limit(
        &self,
        reused_connection: bool,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> Result<(), ()> {
        if !reused_connection
            && let Some(limit) = &self.connection_rate_limit
            && limit.check().is_err()
        {
            forbid_stats.add_rate_limited();
            return Err(());
        }
        if let Some(limit) = &self.request_rate_limit
            && limit.check().is_err()
        {
            forbid_stats.add_rate_limited();
            return Err(());
        }
        Ok(())
    }

    fn acquire_request_semaphore(
        &self,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> Result<GaugeSemaphorePermit, ()> {
        self.req_alive_sem.try_acquire().map_err(|_| {
            forbid_stats.add_fully_loaded();
        })
    }

    fn check_proxy_request(
        &self,
        request: ProxyRequestType,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> AclAction {
        if let Some(filter) = &self.config.proxy_request_filter {
            let (_, action) = filter.check_request(&request);
            if action.forbid_early() {
                forbid_stats.add_proto_banned();
            }
            action
        } else {
            AclAction::Permit
        }
    }

    fn check_upstream(
        &self,
        upstream: &UpstreamAddr,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> AclAction {
        let mut default_action = AclAction::Permit;

        if let Some(filter) = &self.config.dst_port_filter {
            let port = upstream.port();
            let (found, action) = filter.check_port(&port);
            if found && action.forbid_early() {
                forbid_stats.add_dest_denied();
                return action;
            };
            default_action = default_action.restrict(action);
        }

        if let Some(filter) = &self.dst_host_filter {
            let (found, action) = filter.check(upstream.host());
            if found && action.forbid_early() {
                forbid_stats.add_dest_denied();
                return action;
            }
            default_action = default_action.restrict(action);
        }

        if default_action.forbid_early() {
            forbid_stats.add_dest_denied();
        }
        default_action
    }

    fn check_http_user_agent(
        &self,
        user_agents: impl IntoIterator<Item = impl AsRef<str>>,
        forbid_stats: &Arc<UserForbiddenStats>,
    ) -> Option<AclAction> {
        if let Some(filter) = &self.config.http_user_agent_filter {
            let mut default_action = filter.missed_action();
            for v in user_agents {
                if let (true, action) = filter.check(v.as_ref()) {
                    if action.forbid_early() {
                        forbid_stats.add_ua_blocked();
                        return Some(action);
                    }
                    default_action = default_action.restrict(action);
                }
            }
            Some(default_action)
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn resolve_redirection(&self) -> Option<&ResolveRedirection> {
        self.resolve_redirection.as_ref()
    }

    #[inline]
    pub(crate) fn http_rsp_hdr_recv_timeout(&self) -> Option<Duration> {
        self.config.http_rsp_hdr_recv_timeout
    }

    pub(crate) fn audit(&self) -> &UserAuditConfig {
        &self.config.audit
    }

    pub(crate) fn log_uri_max_chars(&self) -> Option<usize> {
        self.config.log_uri_max_chars
    }

    #[inline]
    pub(crate) fn tcp_all_upload_speed_limit(&self) -> Option<&Arc<GlobalStreamLimiter>> {
        self.tcp_all_upload_speed_limit.as_ref()
    }

    #[inline]
    pub(crate) fn tcp_all_download_speed_limit(&self) -> Option<&Arc<GlobalStreamLimiter>> {
        self.tcp_all_download_speed_limit.as_ref()
    }

    #[inline]
    pub(crate) fn udp_all_upload_speed_limit(&self) -> Option<&Arc<GlobalDatagramLimiter>> {
        self.udp_all_upload_speed_limit.as_ref()
    }

    #[inline]
    pub(crate) fn udp_all_download_speed_limit(&self) -> Option<&Arc<GlobalDatagramLimiter>> {
        self.udp_all_download_speed_limit.as_ref()
    }
}

/// Reverse-proxy site owner: the tenant user and its forbidden stats for the
/// current server. Unlike [`UserContext`], there is no visitor name, UserSite
/// overlay, or request/traffic stats.
#[derive(Clone)]
pub(crate) struct TenantContext {
    user: Arc<User>,
    forbid_stats: Arc<UserForbiddenStats>,
    reused_client_connection: bool,
}

impl TenantContext {
    pub(crate) fn new(
        user: Arc<User>,
        user_type: UserType,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Self {
        let forbid_stats = user.fetch_forbidden_stats(user_type, server, server_extra_tags);
        TenantContext {
            user,
            forbid_stats,
            reused_client_connection: false,
        }
    }

    pub(crate) fn mark_reused_client_connection(&mut self) {
        self.reused_client_connection = true;
    }

    #[inline]
    pub(crate) fn user(&self) -> &Arc<User> {
        &self.user
    }

    #[inline]
    pub(crate) fn user_name(&self) -> &ArcStr {
        self.user.name()
    }

    #[inline]
    pub(crate) fn user_config(&self) -> &UserConfig {
        &self.user.config
    }

    #[inline]
    pub(crate) fn forbidden_stats(&self) -> &Arc<UserForbiddenStats> {
        &self.forbid_stats
    }

    pub(crate) fn is_expired(&self) -> bool {
        if !self.user.is_expired() {
            return false;
        }
        self.forbid_stats.add_user_expired();
        true
    }

    pub(crate) fn blocked_delay(&self) -> Option<Duration> {
        let delay = self.user.block_and_delay()?;
        self.forbid_stats.add_user_blocked();
        Some(delay)
    }

    #[inline]
    pub(crate) fn check_rate_limit(&self) -> Result<(), ()> {
        self.user
            .check_rate_limit(self.reused_client_connection, &self.forbid_stats)
    }

    #[inline]
    pub(crate) fn acquire_request_semaphore(&self) -> Result<GaugeSemaphorePermit, ()> {
        self.user.acquire_request_semaphore(&self.forbid_stats)
    }
}

#[derive(Clone)]
pub(crate) struct UserContext {
    raw_user_name: Option<ArcStr>,
    user: Arc<User>,
    user_type: UserType,
    user_site: Option<Arc<UserSite>>,
    forbid_stats: Arc<UserForbiddenStats>,
    req_stats: Arc<UserRequestStats>,
    site_stats: Option<Arc<UserSiteStats>>,
    site_req_stats: Option<Arc<UserRequestStats>>,
    site_duration_recorder: Option<Arc<UserSiteDurationRecorder>>,
    reused_client_connection: bool,
}

impl UserContext {
    pub(crate) fn new(
        raw_user_name: Option<ArcStr>,
        user: Arc<User>,
        user_type: UserType,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Self {
        let forbid_stats = user.fetch_forbidden_stats(user_type, server, server_extra_tags);
        let req_stats = user.fetch_request_stats(user_type, server, server_extra_tags);
        UserContext {
            raw_user_name,
            user,
            user_type,
            user_site: None,
            forbid_stats,
            req_stats,
            site_stats: None,
            site_req_stats: None,
            site_duration_recorder: None,
            reused_client_connection: false,
        }
    }

    pub(crate) fn new_with_local_policy(
        raw_user_name: Option<ArcStr>,
        user: Arc<User>,
        user_type: UserType,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Result<Self, UserAuthError> {
        let user_ctx = Self::new(raw_user_name, user, user_type, server, server_extra_tags);
        user_ctx.check_local_policy()?;
        Ok(user_ctx)
    }

    pub(crate) fn mark_reused_client_connection(&mut self) {
        self.reused_client_connection = true;
    }

    pub(crate) fn check_in_site(
        &mut self,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
        ups: &UpstreamAddr,
    ) {
        if let Some(user_site) = self.user.explicit_sites.fetch_site(ups) {
            if user_site.emit_stats() {
                let user_site_stats = user_site.stats().clone();
                self.site_req_stats = Some(user_site_stats.fetch_request_stats(
                    self.user_type,
                    server,
                    server_extra_tags,
                ));
                self.site_stats = Some(user_site_stats);
                self.site_duration_recorder = Some(user_site.fetch_duration_recorder(
                    self.user_type,
                    server,
                    server_extra_tags,
                ));
            }

            self.user_site = Some(user_site);
        }
    }

    #[inline]
    pub(crate) fn user(&self) -> &Arc<User> {
        &self.user
    }

    #[inline]
    pub(crate) fn raw_user_name(&self) -> Option<&ArcStr> {
        self.raw_user_name.as_ref()
    }

    #[inline]
    pub(crate) fn user_name(&self) -> &ArcStr {
        &self.user.name
    }

    #[inline]
    pub(crate) fn user_config(&self) -> &UserConfig {
        &self.user.config
    }

    #[inline]
    pub(crate) fn user_site(&self) -> Option<&Arc<UserSite>> {
        self.user_site.as_ref()
    }

    pub(crate) fn resolve_strategy(&self) -> Option<ResolveStrategy> {
        self.user_site
            .as_ref()
            .and_then(|s| s.resolve_strategy())
            .or(self.user.config.resolve_strategy)
    }

    #[inline]
    pub(crate) fn forbidden_stats(&self) -> &Arc<UserForbiddenStats> {
        &self.forbid_stats
    }

    pub(crate) fn foreach_req_stats<F>(&self, mut update: F)
    where
        F: FnMut(&Arc<UserRequestStats>),
    {
        update(&self.req_stats);
        if let Some(s) = &self.site_req_stats {
            update(s);
        }
    }

    #[inline]
    pub(crate) fn req_stats(&self) -> &Arc<UserRequestStats> {
        &self.req_stats
    }

    #[inline]
    pub(crate) fn site_req_stats(&self) -> Option<&Arc<UserRequestStats>> {
        self.site_req_stats.as_ref()
    }

    pub(crate) fn fetch_traffic_stats(
        &self,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> UserTrafficStatsList {
        let mut all_stats = UserTrafficStatsList::new();

        all_stats.push(
            self.user
                .fetch_traffic_stats(self.user_type, server, server_extra_tags),
        );

        if let Some(site) = &self.site_stats {
            all_stats.push(site.fetch_traffic_stats(self.user_type, server, server_extra_tags));
        }

        all_stats
    }

    pub(crate) fn fetch_upstream_traffic_stats(
        &self,
        escaper: &NodeName,
        escaper_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> UserUpstreamTrafficStatsList {
        let mut all_stats = UserUpstreamTrafficStatsList::new();

        all_stats.push(self.user.fetch_upstream_traffic_stats(
            self.user_type,
            escaper,
            escaper_extra_tags,
        ));

        if let Some(site) = &self.site_stats {
            all_stats.push(site.fetch_upstream_traffic_stats(
                self.user_type,
                escaper,
                escaper_extra_tags,
            ));
        }

        all_stats
    }

    pub(crate) fn record_task_ready(&self, dur: Duration) {
        if let Some(r) = &self.site_duration_recorder {
            r.record_task_ready(dur);
        }
    }

    #[inline]
    pub(crate) fn check_client_addr(&self, addr: SocketAddr) -> Result<(), UserAuthError> {
        if self.user_type.is_anonymous() {
            self.user.check_anonymous_client_addr(addr)
        } else {
            // add forbid stats for named user
            self.user.check_client_addr(addr, &self.forbid_stats)
        }
    }

    #[inline]
    pub(crate) fn check_password(&self, password: &str) -> Result<(), UserAuthError> {
        self.user.check_password(password, &self.forbid_stats)
    }

    #[inline]
    pub(crate) fn check_local_policy(&self) -> Result<(), UserAuthError> {
        self.user.check_local_policy(&self.forbid_stats)
    }

    #[inline]
    pub(crate) fn skip_log(&self) -> bool {
        self.user.skip_log(&self.forbid_stats)
    }

    #[inline]
    pub(crate) fn check_rate_limit(&self) -> Result<(), ()> {
        self.user
            .check_rate_limit(self.reused_client_connection, &self.forbid_stats)
    }

    #[inline]
    pub(crate) fn acquire_request_semaphore(&self) -> Result<GaugeSemaphorePermit, ()> {
        self.user.acquire_request_semaphore(&self.forbid_stats)
    }

    #[inline]
    pub(crate) fn check_proxy_request(&self, request: ProxyRequestType) -> AclAction {
        self.user.check_proxy_request(request, &self.forbid_stats)
    }

    #[inline]
    pub(crate) fn check_upstream(&self, upstream: &UpstreamAddr) -> AclAction {
        self.user.check_upstream(upstream, &self.forbid_stats)
    }

    #[inline]
    pub(crate) fn check_http_user_agent(
        &self,
        user_agents: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Option<AclAction> {
        self.user
            .check_http_user_agent(user_agents, &self.forbid_stats)
    }

    #[inline]
    pub(crate) fn add_dest_denied(&self) {
        self.forbid_stats.add_dest_denied();
    }

    #[inline]
    pub(crate) fn add_ip_blocked(&self) {
        self.forbid_stats.add_ip_blocked();
    }

    pub(crate) fn http_rsp_header_recv_timeout(&self) -> Option<Duration> {
        self.user_site
            .as_ref()
            .and_then(|site| site.http_rsp_hdr_recv_timeout())
            .or(self.user.config.http_rsp_hdr_recv_timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::UserType;

    fn user_from_config(config: UserConfig) -> Arc<User> {
        let group = NodeName::new_static("test-group");
        let now = Timestamp::now();
        Arc::new(User::new(&group, &Arc::new(config), &now).unwrap())
    }

    fn failing_tls_site_config() -> UserConfig {
        let mut builder = vey_types::net::OpensslClientConfigBuilder::default();
        builder.set_key_exchange_groups("not-a-real-curve".to_string());
        let site = crate::config::auth::UserSiteConfig {
            id: NodeName::new_static("bad-site"),
            tls_client: Some(builder),
            ..Default::default()
        };

        let mut config = UserConfig::default();
        config
            .explicit_sites
            .insert(site.id.clone(), Arc::new(site));
        config
    }

    fn context_after_external_auth(user: Arc<User>) -> Result<UserContext, UserAuthError> {
        UserContext::new_with_local_policy(
            Some(user.name.clone()),
            user,
            UserType::Static,
            &NodeName::new_static("test-server"),
            &Arc::new(ArcSwapOption::new(None)),
        )
    }

    #[test]
    fn external_auth_rejects_expired_user() {
        let mut config = UserConfig::default();
        config.set_expire_datetime(Timestamp::from_second(1).unwrap());
        let user = user_from_config(config);
        assert!(matches!(
            context_after_external_auth(user),
            Err(UserAuthError::ExpiredUser)
        ));
    }

    #[test]
    fn external_auth_rejects_blocked_user() {
        let mut config = UserConfig::default();
        config.block_and_delay = Some(Duration::from_secs(7));
        let user = user_from_config(config);
        assert!(matches!(
            context_after_external_auth(user),
            Err(UserAuthError::BlockedUser(d)) if d == Duration::from_secs(7)
        ));
    }

    #[test]
    fn external_auth_accepts_active_user() {
        let user = user_from_config(UserConfig::default());
        assert!(context_after_external_auth(user).is_ok());
    }

    #[test]
    fn failed_reload_keeps_live_block_state() {
        let user = user_from_config(UserConfig::default());
        assert!(!user.is_blocked());

        let mut blocked = failing_tls_site_config();
        blocked.block_and_delay = Some(Duration::from_secs(7));
        let now = Timestamp::now();
        assert!(user.new_for_reload(&Arc::new(blocked), &now).is_err());
        assert!(!user.is_blocked());
    }

    #[test]
    fn failed_reload_keeps_live_unblock_state() {
        let mut blocked = UserConfig::default();
        blocked.block_and_delay = Some(Duration::from_secs(7));
        let user = user_from_config(blocked);
        assert!(user.is_blocked());

        let now = Timestamp::now();
        assert!(
            user.new_for_reload(&Arc::new(failing_tls_site_config()), &now)
                .is_err()
        );
        assert!(user.is_blocked());
    }

    #[test]
    fn successful_reload_commits_shared_block_state() {
        let user = user_from_config(UserConfig::default());
        let mut blocked = UserConfig::default();
        blocked.block_and_delay = Some(Duration::from_secs(7));
        let now = Timestamp::now();
        let reloaded = user.new_for_reload(&Arc::new(blocked), &now).unwrap();
        assert!(!user.is_blocked());
        reloaded.commit_reload_shared_state();
        assert!(user.is_blocked());
        assert!(reloaded.is_blocked());
    }

    #[test]
    fn unmanaged_template_expire_and_block_are_enforced() {
        let group = NodeName::new_static("test-group");
        let name = ArcStr::from("ldap-user");

        let mut expired = UserConfig::default();
        expired.set_expire_datetime(Timestamp::from_second(1).unwrap());
        let expired_user =
            Arc::new(User::new_unmanaged(&name, &group, &Arc::new(expired)).unwrap());
        assert!(matches!(
            UserContext::new_with_local_policy(
                Some(name.clone()),
                expired_user,
                UserType::Unmanaged,
                &NodeName::new_static("test-server"),
                &Arc::new(ArcSwapOption::new(None)),
            ),
            Err(UserAuthError::ExpiredUser)
        ));

        let mut blocked = UserConfig::default();
        blocked.block_and_delay = Some(Duration::from_millis(50));
        let blocked_user =
            Arc::new(User::new_unmanaged(&name, &group, &Arc::new(blocked)).unwrap());
        assert!(matches!(
            UserContext::new_with_local_policy(
                Some(name),
                blocked_user,
                UserType::Unmanaged,
                &NodeName::new_static("test-server"),
                &Arc::new(ArcSwapOption::new(None)),
            ),
            Err(UserAuthError::BlockedUser(_))
        ));
    }

    #[test]
    fn check_expired_sets_flag_after_deadline() {
        let mut config = UserConfig::default();
        config.set_expire_datetime(Timestamp::from_second(1).unwrap());
        let group = NodeName::new_static("test-group");
        let constructed_at = Timestamp::from_second(0).unwrap();
        let user = User::new(&group, &Arc::new(config), &constructed_at).unwrap();
        assert!(!user.is_expired());
        assert!(user.check_expired(&Timestamp::now()));
        assert!(user.is_expired());
    }

    #[test]
    fn anonymous_context_rejects_expired_and_blocked_user() {
        let mut expired = UserConfig::default();
        expired.set_expire_datetime(Timestamp::from_second(1).unwrap());
        assert!(matches!(
            UserContext::new_with_local_policy(
                None,
                user_from_config(expired),
                UserType::Anonymous,
                &NodeName::new_static("test-server"),
                &Arc::new(ArcSwapOption::new(None)),
            ),
            Err(UserAuthError::ExpiredUser)
        ));

        let mut blocked = UserConfig::default();
        blocked.block_and_delay = Some(Duration::from_secs(7));
        assert!(matches!(
            UserContext::new_with_local_policy(
                None,
                user_from_config(blocked),
                UserType::Anonymous,
                &NodeName::new_static("test-server"),
                &Arc::new(ArcSwapOption::new(None)),
            ),
            Err(UserAuthError::BlockedUser(d)) if d == Duration::from_secs(7)
        ));
    }
}
