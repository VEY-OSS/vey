/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use ascii::AsciiString;
use saphyr::Yaml;

use vey_io_ext::StreamCopyConfig;
use vey_macros::DiffAction;
use vey_tls_ticket::TlsTicketConfig;
use vey_types::acl::AclNetworkRuleBuilder;
use vey_types::metrics::{MetricTagMap, NodeName};
use vey_types::net::{
    HttpServerId, OpensslServerConfigBuilder, TcpListenConfig, TcpMiscSockOpts,
    TcpSockSpeedLimitConfig,
};
use vey_yaml::YamlDocPosition;

mod h1;
pub(crate) use h1::HttpGuardH1Config;

mod h2;
pub(crate) use h2::HttpGuardH2Config;

use super::{
    AnyServerConfig, IDLE_CHECK_DEFAULT_DURATION, IDLE_CHECK_DEFAULT_MAX_COUNT,
    IDLE_CHECK_MAXIMUM_DURATION, ServerConfig, ServerConfigDiffAction,
};

const SERVER_CONFIG_TYPE: &str = "HttpGuard";

/// collection of timeout config
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HttpGuardServerTimeoutConfig {
    /// for all protocols: set the idle time to wait before recv of valid request header after all tasks done
    pub(crate) recv_req_header: Duration,
    /// for http forward only: the max time to wait after request sent before recv response header
    pub(crate) recv_rsp_header: Duration,
}

impl Default for HttpGuardServerTimeoutConfig {
    fn default() -> Self {
        HttpGuardServerTimeoutConfig {
            recv_req_header: Duration::from_secs(30),
            recv_rsp_header: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Debug, PartialEq, DiffAction)]
#[diff_action(
    new = AnyServerConfig,
    variant = HttpGuard,
    mismatch = ServerConfigDiffAction::SpawnNew,
    unchanged = ServerConfigDiffAction::NoAction,
    changed = ServerConfigDiffAction::ReloadNoRespawn,
)]
pub(crate) struct HttpGuardServerConfig {
    name: NodeName,
    position: Option<YamlDocPosition>,
    pub(crate) escaper: NodeName,
    pub(crate) auditor: NodeName,
    pub(crate) site_group: NodeName,
    pub(crate) shared_logger: Option<AsciiString>,
    #[diff(changed = ServerConfigDiffAction::ReloadAndRespawn)]
    pub(crate) listen: Option<TcpListenConfig>,
    pub(crate) listen_in_worker: bool,
    pub(crate) ingress_net_filter: Option<AclNetworkRuleBuilder>,
    pub(crate) tcp_sock_speed_limit: TcpSockSpeedLimitConfig,
    pub(crate) task_idle_check_interval: Duration,
    pub(crate) task_idle_max_count: usize,
    pub(crate) flush_task_log_on_created: bool,
    pub(crate) flush_task_log_on_connected: bool,
    pub(crate) task_log_flush_interval: Option<Duration>,
    pub(crate) tcp_copy: StreamCopyConfig,
    pub(crate) tcp_misc_opts: TcpMiscSockOpts,
    pub(crate) server_id: Option<HttpServerId>,
    pub(crate) no_proxy_status: bool,
    pub(crate) timeout: HttpGuardServerTimeoutConfig,
    pub(crate) req_hdr_max_size: usize,
    pub(crate) rsp_hdr_max_size: usize,
    pub(crate) log_uri_max_chars: usize,
    pub(crate) no_early_error_reply: bool,
    pub(crate) h1: HttpGuardH1Config,
    pub(crate) h2: HttpGuardH2Config,
    pub(crate) extra_metrics_tags: Option<Arc<MetricTagMap>>,
    pub(crate) global_tls_server: Option<OpensslServerConfigBuilder>,
    pub(crate) tls_ticketer: Option<TlsTicketConfig>,
    pub(crate) tls_use_async_job: bool,
    pub(crate) use_keyless: bool,
    pub(crate) client_hello_recv_timeout: Duration,
}

impl HttpGuardServerConfig {
    fn new(position: Option<YamlDocPosition>) -> Self {
        HttpGuardServerConfig {
            name: NodeName::default(),
            position,
            escaper: NodeName::default(),
            auditor: NodeName::default(),
            site_group: NodeName::default(),
            shared_logger: None,
            listen: None,
            listen_in_worker: false,
            ingress_net_filter: None,
            tcp_sock_speed_limit: TcpSockSpeedLimitConfig::default(),
            task_idle_check_interval: IDLE_CHECK_DEFAULT_DURATION,
            task_idle_max_count: IDLE_CHECK_DEFAULT_MAX_COUNT,
            flush_task_log_on_created: false,
            flush_task_log_on_connected: false,
            task_log_flush_interval: None,
            tcp_copy: Default::default(),
            tcp_misc_opts: Default::default(),
            server_id: None,
            no_proxy_status: false,
            timeout: HttpGuardServerTimeoutConfig::default(),
            req_hdr_max_size: 65536, // 64KiB
            rsp_hdr_max_size: 65536, // 64KiB
            log_uri_max_chars: 1024,
            no_early_error_reply: false,
            h1: HttpGuardH1Config::default(),
            h2: HttpGuardH2Config::default(),
            extra_metrics_tags: None,
            global_tls_server: None,
            tls_ticketer: None,
            tls_use_async_job: false,
            use_keyless: false,
            client_hello_recv_timeout: Duration::from_secs(1),
        }
    }

    pub(crate) fn parse(
        map: &saphyr::Mapping,
        position: Option<YamlDocPosition>,
    ) -> anyhow::Result<Self> {
        let mut server = HttpGuardServerConfig::new(position);

        vey_yaml::foreach_kv(map, |k, v| server.set(k, v))?;

        server.check()?;
        Ok(server)
    }

    fn set(&mut self, k: &str, v: &Yaml) -> anyhow::Result<()> {
        match vey_yaml::key::normalize(k).as_str() {
            super::CONFIG_KEY_SERVER_TYPE => Ok(()),
            super::CONFIG_KEY_SERVER_NAME => {
                self.name = vey_yaml::value::as_metric_node_name(v)?;
                Ok(())
            }
            "escaper" => {
                self.escaper = vey_yaml::value::as_metric_node_name(v)?;
                Ok(())
            }
            "auditor" => {
                self.auditor = vey_yaml::value::as_metric_node_name(v)?;
                Ok(())
            }
            "site_group" => {
                self.site_group = vey_yaml::value::as_metric_node_name(v)?;
                Ok(())
            }
            "shared_logger" => {
                let name = vey_yaml::value::as_ascii(v)?;
                self.shared_logger = Some(name);
                Ok(())
            }
            "extra_metrics_tags" => {
                let tags = vey_yaml::value::as_static_metrics_tags(v)
                    .context(format!("invalid static metrics tags value for key {k}"))?;
                self.extra_metrics_tags = Some(Arc::new(tags));
                Ok(())
            }
            "listen" => {
                let config = vey_yaml::value::as_tcp_listen_config(v)
                    .context(format!("invalid tcp listen config value for key {k}"))?;
                self.listen = Some(config);
                Ok(())
            }
            "listen_in_worker" => {
                self.listen_in_worker = vey_yaml::value::as_bool(v)?;
                Ok(())
            }
            "ingress_network_filter" | "ingress_net_filter" => {
                let filter = vey_yaml::value::acl::as_ingress_network_rule_builder(v).context(
                    format!("invalid ingress network acl rule value for key {k}"),
                )?;
                self.ingress_net_filter = Some(filter);
                Ok(())
            }
            "server_id" => {
                let id = vey_yaml::value::as_http_server_id(v)
                    .context(format!("invalid http server id value for key {k}"))?;
                self.server_id = Some(id);
                Ok(())
            }
            "no_proxy_status" => {
                self.no_proxy_status = vey_yaml::value::as_bool(v)
                    .context(format!("invalid bool value for key {k}"))?;
                Ok(())
            }
            "req_header_recv_timeout" => {
                self.timeout.recv_req_header = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "rsp_header_recv_timeout" => {
                self.timeout.recv_rsp_header = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "req_header_max_size" => {
                self.req_hdr_max_size = vey_yaml::humanize::as_usize(v)
                    .context(format!("invalid humanize usize value for key {k}"))?;
                Ok(())
            }
            "rsp_header_max_size" => {
                self.rsp_hdr_max_size = vey_yaml::humanize::as_usize(v)
                    .context(format!("invalid humanize usize value for key {k}"))?;
                Ok(())
            }
            "log_uri_max_chars" | "uri_log_max_chars" => {
                self.log_uri_max_chars = vey_yaml::value::as_usize(v)
                    .context(format!("invalid usize value for key {k}"))?;
                Ok(())
            }
            "no_early_error_reply" => {
                self.no_early_error_reply = vey_yaml::value::as_bool(v)
                    .context(format!("invalid bool value for key {k}"))?;
                Ok(())
            }
            "h1" => self.h1.parse_yaml(v),
            "h2" => self.h2.parse_yaml(v),
            "tcp_sock_speed_limit" => {
                self.tcp_sock_speed_limit = vey_yaml::value::as_tcp_sock_speed_limit(v)
                    .context(format!("invalid tcp socket speed limit value for key {k}"))?;
                Ok(())
            }
            "tcp_copy_buffer_size" => {
                let buffer_size = vey_yaml::humanize::as_usize(v)
                    .context(format!("invalid humanize usize value for key {k}"))?;
                self.tcp_copy.set_buffer_size(buffer_size);
                Ok(())
            }
            "tcp_copy_yield_size" => {
                let yield_size = vey_yaml::humanize::as_usize(v)
                    .context(format!("invalid humanize usize value for key {k}"))?;
                self.tcp_copy.set_yield_size(yield_size);
                Ok(())
            }
            "tcp_misc_opts" => {
                self.tcp_misc_opts = vey_yaml::value::as_tcp_misc_sock_opts(v)
                    .context(format!("invalid tcp misc sock opts value for key {k}"))?;
                Ok(())
            }
            "task_idle_check_interval" => {
                self.task_idle_check_interval = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "task_idle_max_count" => {
                self.task_idle_max_count = vey_yaml::value::as_usize(v)
                    .context(format!("invalid usize value for key {k}"))?;
                Ok(())
            }
            "flush_task_log_on_created" => {
                self.flush_task_log_on_created = vey_yaml::value::as_bool(v)?;
                Ok(())
            }
            "flush_task_log_on_connected" => {
                self.flush_task_log_on_connected = vey_yaml::value::as_bool(v)?;
                Ok(())
            }
            "task_log_flush_interval" => {
                let interval = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                self.task_log_flush_interval = Some(interval);
                Ok(())
            }
            "global_tls_server" => {
                let lookup_dir = vey_daemon::config::get_lookup_dir(self.position.as_ref())?;
                let builder =
                    vey_yaml::value::as_openssl_tls_server_config_builder(v, Some(lookup_dir))
                        .context(format!(
                            "invalid openssl tls server config builder value for key {k}"
                        ))?;
                self.global_tls_server = Some(builder);
                Ok(())
            }
            "tls_ticketer" => {
                let lookup_dir = vey_daemon::config::get_lookup_dir(self.position.as_ref())?;
                let ticketer = TlsTicketConfig::parse_yaml(v, Some(lookup_dir))
                    .context(format!("invalid tls ticket config value for key {k}"))?;
                self.tls_ticketer = Some(ticketer);
                Ok(())
            }
            "tls_use_async_job" => {
                self.tls_use_async_job = vey_yaml::value::as_bool(v)?;
                Ok(())
            }
            "use_keyless" => {
                self.use_keyless = vey_yaml::value::as_bool(v)?;
                Ok(())
            }
            "client_hello_recv_timeout" => {
                self.client_hello_recv_timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            _ => Err(anyhow!("invalid key {k}")),
        }
    }

    fn check(&mut self) -> anyhow::Result<()> {
        if self.name.is_empty() {
            return Err(anyhow!("name is not set"));
        }
        if self.escaper.is_empty() {
            return Err(anyhow!("escaper is not set"));
        }
        if self.site_group.is_empty() {
            return Err(anyhow!("site_group is not set"));
        }
        if self.task_idle_check_interval > IDLE_CHECK_MAXIMUM_DURATION {
            self.task_idle_check_interval = IDLE_CHECK_MAXIMUM_DURATION;
        }

        Ok(())
    }
}

impl ServerConfig for HttpGuardServerConfig {
    fn name(&self) -> &NodeName {
        &self.name
    }

    fn position(&self) -> Option<YamlDocPosition> {
        self.position.clone()
    }

    fn r#type(&self) -> &'static str {
        SERVER_CONFIG_TYPE
    }

    fn escaper(&self) -> &NodeName {
        &self.escaper
    }

    fn user_group(&self) -> &NodeName {
        Default::default()
    }

    fn auditor(&self) -> &NodeName {
        &self.auditor
    }

    fn shared_logger(&self) -> Option<&str> {
        self.shared_logger.as_ref().map(|s| s.as_str())
    }

    fn task_log_flush_interval(&self) -> Option<Duration> {
        self.task_log_flush_interval
    }

    #[inline]
    fn limited_copy_config(&self) -> StreamCopyConfig {
        self.tcp_copy
    }

    #[inline]
    fn task_max_idle_count(&self) -> usize {
        self.task_idle_max_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    #[test]
    fn reject_hosts_with_site_group() {
        let yaml = Yaml::load_from_str(
            r#"
name: local_in
type: http_guard
listen: "[::]:8080"
escaper: default
site_group: local
hosts:
  - exact_match: app.internal
    upstream: 127.0.0.1:8080
"#,
        )
        .unwrap();
        let Yaml::Mapping(map) = &yaml[0] else {
            panic!("expected map");
        };
        assert!(HttpGuardServerConfig::parse(map, None).is_err());
    }

    #[test]
    fn parse_site_group_and_auditor() {
        let yaml = Yaml::load_from_str(
            r#"
name: http_in
type: http_guard
listen: "[::]:8080"
escaper: default
site_group: saas
auditor: icap_waf
"#,
        )
        .unwrap();
        let Yaml::Mapping(map) = &yaml[0] else {
            panic!("expected map");
        };
        let server = HttpGuardServerConfig::parse(map, None).unwrap();
        assert_eq!(server.site_group.as_str(), "saas");
        assert_eq!(server.auditor.as_str(), "icap_waf");
        assert!(server.user_group().is_empty());
    }

    #[test]
    fn reject_user_group() {
        let yaml = Yaml::load_from_str(
            r#"
name: http_in
type: http_guard
listen: "[::]:8080"
escaper: default
site_group: saas
user_group: visitors
"#,
        )
        .unwrap();
        let Yaml::Mapping(map) = &yaml[0] else {
            panic!("expected map");
        };
        assert!(HttpGuardServerConfig::parse(map, None).is_err());
    }

    #[test]
    fn parse_http_h1_h2() {
        let yaml = Yaml::load_from_str(
            r#"
name: http_in
type: http_guard
listen: "[::]:8080"
escaper: default
site_group: saas
req_header_max_size: 32Ki
h1:
  pipeline_size: 4
h2:
  max_concurrent_streams: 32
"#,
        )
        .unwrap();
        let Yaml::Mapping(map) = &yaml[0] else {
            panic!("expected map");
        };
        let server = HttpGuardServerConfig::parse(map, None).unwrap();
        assert_eq!(server.req_hdr_max_size, 32 * 1024);
        assert_eq!(server.h1.pipeline_size.get(), 4);
        assert_eq!(server.h2.max_concurrent_streams, 32);
    }

    #[test]
    fn reject_legacy_top_level_http_keys() {
        let yaml = Yaml::load_from_str(
            r#"
name: http_in
type: http_guard
listen: "[::]:8080"
escaper: default
site_group: saas
pipeline_size: 4
"#,
        )
        .unwrap();
        let Yaml::Mapping(map) = &yaml[0] else {
            panic!("expected map");
        };
        assert!(HttpGuardServerConfig::parse(map, None).is_err());
    }

    #[test]
    fn reject_nested_http_map() {
        let yaml = Yaml::load_from_str(
            r#"
name: http_in
type: http_guard
listen: "[::]:8080"
escaper: default
site_group: saas
http:
  req_header_max_size: 32Ki
"#,
        )
        .unwrap();
        let Yaml::Mapping(map) = &yaml[0] else {
            panic!("expected map");
        };
        assert!(HttpGuardServerConfig::parse(map, None).is_err());
    }
}

#[cfg(test)]
mod diff_action_tests {
    use saphyr::Yaml;

    use vey_yaml::yaml_doc;

    use super::HttpGuardServerConfig;
    use crate::config::server::{AnyServerConfig, ServerConfigDiffAction};

    fn parse(doc: &Yaml) -> HttpGuardServerConfig {
        let Yaml::Mapping(map) = doc else {
            panic!("yaml root should be a map");
        };
        HttpGuardServerConfig::parse(map, None).unwrap()
    }

    #[test]
    fn same_yaml() {
        let doc = yaml_doc!(
            r#"
            name: diff-a
            escaper: esc
            site_group: site
            listen: 127.0.0.1:18080
            "#
        );
        let old = parse(&doc);
        let new = parse(&doc);
        assert!(matches!(
            old.diff_action(&AnyServerConfig::HttpGuard(new)),
            ServerConfigDiffAction::NoAction
        ));
    }
    #[test]
    fn changed_listen() {
        let old = parse(&yaml_doc!(
            r#"
            name: diff-a
            escaper: esc
            site_group: site
            listen: 127.0.0.1:18080
            "#
        ));
        let new = parse(&yaml_doc!(
            r#"
            name: diff-a
            escaper: esc
            site_group: site
            listen: 127.0.0.1:18081
            "#
        ));
        assert!(matches!(
            old.diff_action(&AnyServerConfig::HttpGuard(new)),
            ServerConfigDiffAction::ReloadAndRespawn
        ));
    }
}
