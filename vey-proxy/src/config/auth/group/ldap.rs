/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use arcstr::ArcStr;
use saphyr::Yaml;

use vey_codec::ldap::DnValue;
use vey_types::net::{ConnectionPoolConfig, Host, OpensslClientConfigBuilder, UpstreamAddr};
use vey_yaml::YamlDocPosition;

use super::{BasicUserGroupConfig, UserGroupConfig};
use crate::config::auth::UserConfig;

const USER_GROUP_TYPE: &str = "ldap";

#[derive(Clone)]
pub(crate) struct LdapUserGroupConfig {
    basic: BasicUserGroupConfig,
    pub(crate) server: UpstreamAddr,
    pub(crate) tls_client: Option<OpensslClientConfigBuilder>,
    pub(crate) tls_name: Option<Host>,
    pub(crate) direct_tls: bool,
    pub(crate) base_dn: ArcStr,
    username_attribute: String,
    upn_suffix: String,
    pub(crate) unmanaged_user: Option<Arc<UserConfig>>,
    pub(crate) max_message_size: usize,
    pub(crate) connect_timeout: Duration,
    pub(crate) response_timeout: Duration,
    pub(crate) connection_pool: ConnectionPoolConfig,
    pub(crate) queue_channel_size: usize,
    pub(crate) queue_wait_timeout: Duration,
    pub(crate) cache_user_count: NonZeroUsize,
    pub(crate) cache_expire_time: Duration,
}

impl LdapUserGroupConfig {
    fn new(position: Option<YamlDocPosition>) -> Self {
        LdapUserGroupConfig {
            basic: BasicUserGroupConfig::new(position),
            server: UpstreamAddr::empty(),
            tls_client: None,
            tls_name: None,
            direct_tls: false,
            base_dn: ArcStr::new(),
            username_attribute: "uid".into(),
            upn_suffix: String::new(),
            unmanaged_user: None,
            max_message_size: 256,
            connect_timeout: Duration::from_secs(4),
            response_timeout: Duration::from_secs(2),
            connection_pool: ConnectionPoolConfig::new(1024, 8),
            queue_channel_size: 64,
            queue_wait_timeout: Duration::from_secs(4),
            cache_user_count: super::DEFAULT_CACHE_USER_COUNT,
            cache_expire_time: super::DEFAULT_CACHE_EXPIRE_TIME,
        }
    }

    pub(crate) fn parse(
        map: &saphyr::Mapping,
        position: Option<YamlDocPosition>,
    ) -> anyhow::Result<Self> {
        let mut config = Self::new(position);
        vey_yaml::foreach_kv(map, |k, v| config.set(k, v))?;
        config.check()?;
        Ok(config)
    }

    pub(crate) fn bind_name(&self, username: &str) -> String {
        if self.upn_suffix.is_empty() {
            format!(
                "{}={},{}",
                self.username_attribute,
                DnValue::new(username),
                self.base_dn
            )
        } else if username.contains('@') {
            username.to_owned()
        } else {
            format!("{username}@{}", self.upn_suffix)
        }
    }

    fn check(&mut self) -> anyhow::Result<()> {
        if self.server.is_empty() {
            return Err(anyhow!("no ldap url set"));
        }
        if self.username_attribute.is_empty() {
            return Err(anyhow!("no username attribute set"));
        }

        if self.direct_tls && self.tls_client.is_none() {
            self.tls_client = Some(OpensslClientConfigBuilder::with_cache_for_one_site());
        }

        self.basic.check()
    }

    fn set(&mut self, k: &str, v: &Yaml) -> anyhow::Result<()> {
        match vey_yaml::key::normalize(k).as_str() {
            "ldap_url" => {
                let url = vey_yaml::value::as_url(v)
                    .context(format!("invalid ldap url value for key {k}"))?;
                let default_port = match url.scheme() {
                    "ldap" => 389,
                    "ldaps" => {
                        self.direct_tls = true;
                        636
                    }
                    scheme => return Err(anyhow!("unsupported ldap url scheme {scheme}")),
                };
                let Some(host) = url.host() else {
                    return Err(anyhow!("no host found in ldap url {url}"));
                };
                let host = Host::try_from(host).context("invalid ldap url host")?;
                let port = url.port().unwrap_or(default_port);
                self.server = UpstreamAddr::new(host, port);
                let encoded_dn = url.path().trim_prefix('/');
                let base_dn = percent_encoding::percent_decode_str(encoded_dn)
                    .decode_utf8()
                    .map_err(|e| anyhow!("the base dn is not valid utf-8 string: {e}"))?;
                self.base_dn = ArcStr::from(base_dn.as_ref());
                Ok(())
            }
            "username_attribute" => {
                self.username_attribute = vey_yaml::value::as_string(v)?;
                Ok(())
            }
            "upn_suffix" => {
                self.upn_suffix = vey_yaml::value::as_string(v)?;
                Ok(())
            }
            "tls_client" => {
                let lookup_dir = vey_daemon::config::get_lookup_dir(self.basic.position.as_ref())?;
                let config = vey_yaml::value::as_to_one_openssl_tls_client_config_builder(
                    v,
                    Some(lookup_dir),
                )
                .context(format!(
                    "invalid openssl tls client config value for key {k}"
                ))?;
                self.tls_client = Some(config);
                Ok(())
            }
            "tls_name" => {
                let name = vey_yaml::value::as_host(v)
                    .context(format!("invalid tls server name value for key {k}"))?;
                self.tls_name = Some(name);
                Ok(())
            }
            "unmanaged_user" => {
                if let Yaml::Mapping(map) = v {
                    let mut user = UserConfig::parse_yaml(map, self.basic.position.as_ref())?;
                    user.set_no_password();
                    self.unmanaged_user = Some(Arc::new(user));
                    Ok(())
                } else {
                    Err(anyhow!("invalid hash value for key {k}"))
                }
            }
            "max_message_size" => {
                self.max_message_size = vey_yaml::value::as_usize(v)?;
                Ok(())
            }
            "connect_timeout" => {
                self.connect_timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "response_timeout" => {
                self.response_timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "connection_pool" | "pool" => {
                self.connection_pool = vey_yaml::value::as_connection_pool_config(v)
                    .context(format!("invalid connection pool config for key {k}"))?;
                Ok(())
            }
            "queue_channel_size" => {
                let channel_size = vey_yaml::value::as_nonzero_usize(v)?;
                self.queue_channel_size = channel_size.get();
                Ok(())
            }
            "queue_wait_timeout" => {
                self.queue_wait_timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            "cache_user_count" => {
                self.cache_user_count = vey_yaml::value::as_nonzero_usize(v)?;
                Ok(())
            }
            "cache_expire_time" => {
                self.cache_expire_time = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                Ok(())
            }
            _ => self.basic.set(k, v),
        }
    }
}

impl UserGroupConfig for LdapUserGroupConfig {
    fn basic_config(&self) -> &BasicUserGroupConfig {
        &self.basic
    }

    fn r#type(&self) -> &'static str {
        USER_GROUP_TYPE
    }
}

#[cfg(test)]
mod tests {
    use saphyr::{LoadableYamlNode, Yaml};

    use super::*;

    fn parse_config(yaml: &str) -> LdapUserGroupConfig {
        let docs = Yaml::load_from_str(yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        LdapUserGroupConfig::parse(map, None).unwrap()
    }

    #[test]
    fn bind_name_uses_dn_without_suffix() {
        let config =
            parse_config("name: corp-ldap\nldap_url: ldap://ldap.example.net/dc=example,dc=net\n");
        assert_eq!(
            config.bind_name("admin,ou=Other"),
            "uid=admin\\,ou=Other,dc=example,dc=net"
        );
    }

    #[test]
    fn bind_name_appends_upn_suffix() {
        let config = parse_config(
            "name: corp-ldap\nldap_url: ldap://ldap.example.net/dc=example,dc=net\nupn_suffix: example.net\n",
        );
        assert_eq!(config.bind_name("alice"), "alice@example.net");
        assert_eq!(config.bind_name("alice@example.net"), "alice@example.net");
        assert_eq!(config.bind_name("alice@other.net"), "alice@other.net");
    }
}
