/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use ascii::AsciiString;
use saphyr::Yaml;

use vey_macros::DiffAction;
use vey_types::auth::{Password, Username};
use vey_types::collection::SelectivePickPolicy;
use vey_types::metrics::{MetricTagMap, NodeName};
use vey_types::net::{Host, OpensslClientConfigBuilder, SocksAuth, WeightedUpstreamAddr};
use vey_yaml::YamlDocPosition;

use super::{
    AnyEscaperConfig, EscaperConfig, EscaperConfigDiffAction, GeneralEscaperConfig,
    PeerHealthCheckConfig,
};

const ESCAPER_CONFIG_TYPE: &str = "StackSocks5s";

#[derive(Clone, PartialEq, DiffAction)]
#[diff_action(
    new = AnyEscaperConfig,
    variant = StackSocks5s,
    mismatch = EscaperConfigDiffAction::SpawnNew,
    unchanged = EscaperConfigDiffAction::NoAction,
    changed = EscaperConfigDiffAction::Reload,
)]
pub(crate) struct StackSocks5sEscaperConfig {
    pub(crate) name: NodeName,
    position: Option<YamlDocPosition>,
    pub(crate) next: NodeName,
    pub(crate) shared_logger: Option<AsciiString>,
    pub(crate) proxy_nodes: Vec<WeightedUpstreamAddr>,
    pub(crate) proxy_pick_policy: SelectivePickPolicy,
    proxy_username: Username,
    proxy_password: Password,
    pub(crate) tls_config: OpensslClientConfigBuilder,
    pub(crate) tls_name: Option<Host>,
    pub(crate) general: GeneralEscaperConfig,
    pub(crate) peer_negotiation_timeout: Duration,
    pub(crate) peer_health_check: Option<PeerHealthCheckConfig>,
    pub(crate) extra_metrics_tags: Option<Arc<MetricTagMap>>,
}

impl StackSocks5sEscaperConfig {
    fn new(position: Option<YamlDocPosition>) -> Self {
        StackSocks5sEscaperConfig {
            name: NodeName::default(),
            position,
            next: NodeName::default(),
            shared_logger: None,
            proxy_nodes: Vec::with_capacity(1),
            proxy_pick_policy: SelectivePickPolicy::Random,
            proxy_username: Username::empty(),
            proxy_password: Password::empty(),
            tls_config: OpensslClientConfigBuilder::with_cache_for_many_sites(),
            tls_name: None,
            general: Default::default(),
            peer_negotiation_timeout: Duration::from_secs(10),
            peer_health_check: None,
            extra_metrics_tags: None,
        }
    }

    pub(super) fn parse(
        map: &saphyr::Mapping,
        position: Option<YamlDocPosition>,
    ) -> anyhow::Result<Self> {
        let mut config = Self::new(position);

        vey_yaml::foreach_kv(map, |k, v| config.set(k, v))?;

        config.check()?;
        Ok(config)
    }

    fn set(&mut self, k: &str, v: &Yaml) -> anyhow::Result<()> {
        match vey_yaml::key::normalize(k).as_str() {
            super::CONFIG_KEY_ESCAPER_TYPE => Ok(()),
            super::CONFIG_KEY_ESCAPER_NAME => {
                self.name = vey_yaml::value::as_metric_node_name(v)?;
                Ok(())
            }
            "next" => {
                self.next = vey_yaml::value::as_metric_node_name(v)?;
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
            "proxy_addr" => {
                self.proxy_nodes = vey_yaml::value::as_list(v, |v| {
                    vey_yaml::value::as_weighted_upstream_addr(v, 1080)
                })
                .context(format!(
                    "invalid weighted upstream address list value for key {k}"
                ))?;
                Ok(())
            }
            "proxy_addr_pick_policy" => {
                self.proxy_pick_policy = vey_yaml::value::as_selective_pick_policy(v)?;
                Ok(())
            }
            "proxy_username" | "proxy_user" => {
                self.proxy_username = vey_yaml::value::as_username(v)
                    .context(format!("invalid username value for key {k}"))?;
                Ok(())
            }
            "proxy_password" | "proxy_passwd" => {
                self.proxy_password = vey_yaml::value::as_password(v)
                    .context(format!("invalid password value for key {k}"))?;
                Ok(())
            }
            "tcp_sock_speed_limit" => {
                self.general.tcp_sock_speed_limit = vey_yaml::value::as_tcp_sock_speed_limit(v)
                    .context(format!("invalid tcp socket speed limit value for key {k}"))?;
                Ok(())
            }
            "tls" | "tls_client" => {
                let lookup_dir = vey_daemon::config::get_lookup_dir(self.position.as_ref())?;
                self.tls_config = vey_yaml::value::as_to_many_openssl_tls_client_config_builder(
                    v,
                    Some(lookup_dir),
                )
                .context(format!(
                    "invalid openssl tls client config value for key {k}"
                ))?;
                Ok(())
            }
            "tls_name" => {
                let name = vey_yaml::value::as_host(v)
                    .context(format!("invalid tls server name value for key {k}"))?;
                self.tls_name = Some(name);
                Ok(())
            }
            "peer_negotiation_timeout" => {
                self.peer_negotiation_timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "peer_health_check" => {
                let health_check = PeerHealthCheckConfig::parse(v).context(format!(
                    "invalid peer health check config value for key {k}"
                ))?;
                self.peer_health_check = Some(health_check);
                Ok(())
            }
            _ => Err(anyhow!("invalid key {k}")),
        }
    }

    fn check(&mut self) -> anyhow::Result<()> {
        if self.name.is_empty() {
            return Err(anyhow!("name is not set"));
        }
        if self.next.is_empty() {
            return Err(anyhow!("next escaper is not set"));
        }
        if self.proxy_nodes.is_empty() {
            return Err(anyhow!("proxy addr is not set"));
        }
        self.proxy_nodes.reverse(); // reverse as we push to the back

        Ok(())
    }

    pub(crate) fn auth_info(&self) -> SocksAuth {
        if self.proxy_username.is_empty() || self.proxy_password.is_empty() {
            SocksAuth::None
        } else {
            SocksAuth::User(self.proxy_username.clone(), self.proxy_password.clone())
        }
    }
}

impl EscaperConfig for StackSocks5sEscaperConfig {
    fn name(&self) -> &NodeName {
        &self.name
    }

    fn position(&self) -> Option<YamlDocPosition> {
        self.position.clone()
    }

    fn r#type(&self) -> &str {
        ESCAPER_CONFIG_TYPE
    }

    fn resolver(&self) -> &NodeName {
        Default::default()
    }

    fn dependent_escaper(&self) -> Option<BTreeSet<NodeName>> {
        let mut set = BTreeSet::new();
        set.insert(self.next.clone());
        Some(set)
    }

    fn shared_logger(&self) -> Option<&str> {
        self.shared_logger.as_ref().map(|s| s.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use saphyr::Yaml;

    use vey_types::collection::SelectivePickPolicy;
    use vey_types::net::{OpensslClientConfigBuilder, SocksAuth};
    use vey_yaml::{YamlDocPosition, yaml_doc};

    use super::StackSocks5sEscaperConfig;
    use crate::config::escaper::{AnyEscaperConfig, EscaperConfig, EscaperConfigDiffAction};

    fn parse(yaml: &str) -> anyhow::Result<StackSocks5sEscaperConfig> {
        let doc = yaml_doc!(yaml);
        let Yaml::Mapping(map) = doc else {
            panic!("yaml root should be a map");
        };
        StackSocks5sEscaperConfig::parse(&map, None)
    }

    fn parse_ok(yaml: &str) -> StackSocks5sEscaperConfig {
        parse(yaml).unwrap()
    }

    #[test]
    fn minimal_yaml() {
        let config = parse_ok(
            r#"
            name: stack-a
            next: direct
            proxy_addr: 127.0.0.1
            "#,
        );
        assert_eq!(config.name().as_str(), "stack-a");
        assert_eq!(config.r#type(), "StackSocks5s");
        assert!(config.resolver().is_empty());
        assert!(config.shared_logger().is_none());
        let next = config.dependent_escaper().unwrap();
        assert_eq!(next.iter().next().unwrap().as_str(), "direct");
        assert_eq!(config.proxy_nodes[0].inner().port(), 1080);
        assert_eq!(config.proxy_pick_policy, SelectivePickPolicy::Random);
        assert!(matches!(config.auth_info(), SocksAuth::None));
        assert!(config.tls_name.is_none());
        assert_eq!(config.peer_negotiation_timeout, Duration::from_secs(10));
        assert!(config.peer_health_check.is_none());
    }

    #[test]
    fn auth_and_tls_name() {
        let config = parse_ok(
            r#"
            name: stack-a
            next: direct
            proxy_addr: 127.0.0.1:1080
            proxy_user: user
            proxy_passwd: secret
            tls_name: socks.example.net
            "#,
        );
        assert!(matches!(config.auth_info(), SocksAuth::User(_, _)));
        assert_eq!(
            config.tls_name.as_ref().unwrap().to_string(),
            "socks.example.net"
        );
    }

    #[test]
    fn tls_client_uses_config_lookup_dir() {
        let position = YamlDocPosition {
            path: std::env::temp_dir().join("stack-socks5s-escaper.yaml"),
            index: 0,
        };
        let doc = yaml_doc!(
            r#"
            name: stack-a
            next: direct
            proxy_addr: 127.0.0.1:1080
            tls:
              insecure: true
              handshake_timeout: 10s
            "#
        );
        let Yaml::Mapping(map) = doc else {
            panic!("yaml root should be a map");
        };
        let config = StackSocks5sEscaperConfig::parse(&map, Some(position.clone())).unwrap();
        let mut expected = OpensslClientConfigBuilder::with_cache_for_many_sites();
        expected.set_insecure(true);
        expected.set_handshake_timeout(Duration::from_secs(10));
        assert_eq!(config.tls_config, expected);
    }

    #[test]
    fn socket_options_belong_to_next() {
        for key in [
            "tcp_connect",
            "udp_sock_speed_limit",
            "tcp_keepalive",
            "resolver",
        ] {
            let err = match parse(&format!(
                r#"
                name: stack-a
                next: direct
                proxy_addr: 127.0.0.1:1080
                {key}: true
                "#
            )) {
                Ok(_) => panic!("expected parse error for {key}"),
                Err(err) => err,
            };
            assert!(err.to_string().contains(key), "error for {key} was {err}");
        }
    }

    #[test]
    fn same_config_reloads_only_when_changed() {
        let yaml = r#"
            name: diff-a
            next: direct
            proxy_addr: 127.0.0.1:1080
        "#;
        let old = parse_ok(yaml);
        let same = parse_ok(yaml);
        assert!(matches!(
            old.diff_action(&AnyEscaperConfig::StackSocks5s(same)),
            EscaperConfigDiffAction::NoAction
        ));

        let changed = parse_ok(
            r#"
            name: diff-a
            next: other
            proxy_addr: 127.0.0.1:1080
            "#,
        );
        assert!(matches!(
            old.diff_action(&AnyEscaperConfig::StackSocks5s(changed)),
            EscaperConfigDiffAction::Reload
        ));
    }
}
