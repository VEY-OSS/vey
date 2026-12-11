/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::path::Path;

use anyhow::{Context, anyhow};
use saphyr::{Scalar, Yaml};

use vey_keyless_protocol::CLOUDFLARE_KEYLESS_DEFAULT_PORT;

use super::KeylessClientConfig;

impl KeylessClientConfig {
    pub fn parse_yaml(value: &Yaml, lookup_dir: Option<&Path>) -> anyhow::Result<Self> {
        match value {
            Yaml::Mapping(map) => {
                let mut config = KeylessClientConfig::with_addrs(Vec::new());
                vey_yaml::foreach_kv(map, |k, v| config.set_by_yaml_kv(k, v, lookup_dir))?;
                config.check()?;
                Ok(config)
            }
            Yaml::Value(Scalar::String(_)) => {
                let addr =
                    vey_yaml::value::as_upstream_addr(value, CLOUDFLARE_KEYLESS_DEFAULT_PORT)
                        .context("invalid keyless server address")?;
                let config = KeylessClientConfig::new(addr);
                config.check()?;
                Ok(config)
            }
            _ => Err(anyhow!(
                "yaml value type for 'keyless client config' should be 'map' or 'addr str'"
            )),
        }
    }

    pub fn set_by_yaml_kv(
        &mut self,
        k: &str,
        v: &Yaml,
        lookup_dir: Option<&Path>,
    ) -> anyhow::Result<()> {
        match vey_yaml::key::normalize(k).as_str() {
            "addr" | "address" | "peer" | "addrs" | "addresses" | "peers" => {
                if let Yaml::Sequence(seq) = v {
                    let mut addrs = Vec::with_capacity(seq.len());
                    for (i, item) in seq.iter().enumerate() {
                        let addr = vey_yaml::value::as_upstream_addr(
                            item,
                            CLOUDFLARE_KEYLESS_DEFAULT_PORT,
                        )
                        .context(format!("invalid upstream address value for key {k}#{i}"))?;
                        addrs.push(addr);
                    }
                    self.set_addrs(addrs);
                } else {
                    let addr =
                        vey_yaml::value::as_upstream_addr(v, CLOUDFLARE_KEYLESS_DEFAULT_PORT)
                            .context(format!("invalid upstream address value for key {k}"))?;
                    self.set_addr(addr);
                }
                Ok(())
            }
            #[cfg(unix)]
            "use_unix_socket" | "unix_socket" => {
                let path = vey_yaml::value::as_absolute_path(v)
                    .context(format!("invalid absolute path value for key {k}"))?;
                self.set_use_unix_socket(path);
                Ok(())
            }
            "tls" | "tls_client" => {
                let tls =
                    vey_yaml::value::as_to_one_openssl_tls_client_config_builder(v, lookup_dir)
                        .context(format!(
                            "invalid openssl tls client config value for key {k}"
                        ))?;
                self.set_tls_client(tls);
                Ok(())
            }
            "tls_name" => {
                let name = vey_yaml::value::as_host(v)
                    .context(format!("invalid tls name host value for key {k}"))?;
                self.set_tls_name(name);
                Ok(())
            }
            "tcp_keepalive" => {
                let keepalive = vey_yaml::value::as_tcp_keepalive_config(v)
                    .context(format!("invalid tcp keepalive config value for key {k}"))?;
                self.set_tcp_keepalive(keepalive);
                Ok(())
            }
            "connect_timeout" | "tcp_connect_timeout" => {
                let timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                self.set_connect_timeout(timeout);
                Ok(())
            }
            "request_timeout" => {
                let timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                self.set_request_timeout(timeout);
                Ok(())
            }
            "response_timeout" | "response_recv_timeout" => {
                let timeout = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                self.set_response_timeout(timeout);
                Ok(())
            }
            "request_buffer_size" => {
                let size = vey_yaml::value::as_usize(v)
                    .context(format!("invalid usize value for key {k}"))?;
                self.set_request_buffer_size(size);
                Ok(())
            }
            "connection_pool" | "pool" => {
                vey_yaml::value::update_connection_pool_config(self.connection_pool_mut(), v)
                    .context(format!("invalid connection pool config value for key {k}"))?;
                Ok(())
            }
            "connection_max_request_count" | "max_request_count" => {
                let count = vey_yaml::value::as_usize(v)
                    .context(format!("invalid usize value for key {k}"))?;
                self.set_connection_max_request_count(count);
                Ok(())
            }
            "connection_alive_time" | "connection_max_alive_time" | "max_alive_time" => {
                let time = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                self.set_connection_max_alive_time(time);
                Ok(())
            }
            "max_concurrent_requests" => {
                let count = vey_yaml::value::as_usize(v)
                    .context(format!("invalid usize value for key {k}"))?;
                self.set_max_concurrent_requests(count);
                Ok(())
            }
            "graceful_close_wait" => {
                let wait = vey_yaml::humanize::as_duration(v)
                    .context(format!("invalid humanize duration value for key {k}"))?;
                self.set_graceful_close_wait(wait);
                Ok(())
            }
            "wait_new_channel" => {
                let wait = vey_yaml::value::as_bool(v)?;
                self.set_wait_new_channel(wait);
                Ok(())
            }
            _ => Err(anyhow!("invalid key {k}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::time::Duration;

    use vey_types::net::Host;
    use vey_yaml::{yaml_doc, yaml_str};

    use super::*;

    #[test]
    fn parse_from_string() {
        let yaml = yaml_str!("127.0.0.1:2408");
        let config = KeylessClientConfig::parse_yaml(&yaml, None).unwrap();
        assert_eq!(config.addrs().len(), 1);
        assert_eq!(config.addrs()[0].port(), 2408);

        let yaml = yaml_str!("keyless.example.com");
        let config = KeylessClientConfig::parse_yaml(&yaml, None).unwrap();
        assert_eq!(config.addrs()[0].port(), CLOUDFLARE_KEYLESS_DEFAULT_PORT);
    }

    #[test]
    fn parse_from_map() {
        let yaml = yaml_doc!(
            r#"
            peers:
              - "10.0.0.1:2407"
              - "10.0.0.2"
            tls_client:
              no_session_cache: true
            tls_name: "keyless.internal"
            tcp_keepalive:
              idle_time: 60s
              probe_interval: 10s
              probe_count: 3
            connect_timeout: 3s
            request_timeout: 5s
            response_timeout: 4s
            request_buffer_size: 256
            connection_pool:
              min_idle_count: 2
              max_idle_count: 16
              idle_timeout: 120s
              check_interval: 15s
            connection_max_request_count: 1000
            connection_alive_time: 30m
            max_concurrent_requests: 64
            graceful_close_wait: 5s
            wait_new_channel: false
            "#
        );
        let config = KeylessClientConfig::parse_yaml(&yaml, None).unwrap();
        assert_eq!(config.addrs().len(), 2);
        assert_eq!(config.addrs()[0].port(), 2407);
        assert_eq!(config.addrs()[1].port(), CLOUDFLARE_KEYLESS_DEFAULT_PORT);
        assert!(config.tls_client.is_some());
        assert_eq!(
            config.tls_name,
            Some(Host::from_str("keyless.internal").unwrap())
        );
        assert_eq!(config.connect_timeout, Duration::from_secs(3));
        assert_eq!(config.pool.request_timeout, Duration::from_secs(5));
        assert_eq!(config.connection.response_timeout, Duration::from_secs(4));
        assert_eq!(config.pool.request_buffer_size, 256);
        assert_eq!(config.connection_pool().min_idle_count(), 2);
        assert_eq!(config.connection_pool().max_idle_count(), 16);
        assert_eq!(
            config.connection_pool().idle_timeout(),
            Duration::from_secs(120)
        );
        assert_eq!(
            config.connection_pool().check_interval(),
            Duration::from_secs(15)
        );
        assert_eq!(config.connection.max_request_count, 1000);
        assert_eq!(config.connection.max_alive_time, Duration::from_secs(1800));
        assert_eq!(config.connection.max_concurrent_requests, 64);
        assert_eq!(config.pool.graceful_close_wait, Duration::from_secs(5));
        assert!(!config.pool.wait_new_channel);
    }

    #[test]
    fn parse_yaml_errors() {
        assert!(KeylessClientConfig::parse_yaml(&Yaml::Sequence(vec![]), None).is_err());

        let yaml = yaml_doc!(r#"request_timeout: 2s"#);
        assert!(KeylessClientConfig::parse_yaml(&yaml, None).is_err());

        let yaml = yaml_doc!(
            r#"
            addr: "127.0.0.1:2407"
            unknown_key: true
            "#
        );
        assert!(KeylessClientConfig::parse_yaml(&yaml, None).is_err());

        let yaml = yaml_doc!(
            r#"
            addr: "127.0.0.1:2407"
            connection_pool:
              min_idle_count: 10
              max_idle_count: 4
            "#
        );
        assert!(KeylessClientConfig::parse_yaml(&yaml, None).is_err());
    }
}
