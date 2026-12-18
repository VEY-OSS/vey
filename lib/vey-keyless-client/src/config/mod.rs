/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::{IpAddr, Ipv4Addr};
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, anyhow};

use vey_keyless_protocol::CLOUDFLARE_KEYLESS_DEFAULT_PORT;
use vey_types::net::{
    ConnectionPoolConfig, Host, OpensslClientConfigBuilder, TcpKeepAliveConfig, UpstreamAddr,
};

use crate::client::KeylessClient;

#[cfg(feature = "json")]
mod json;

#[cfg(feature = "yaml")]
mod yaml;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MultiplexedConnectionConfig {
    /// Maximum number of requests to send over a single connection before rotating it.
    /// Zero means unlimited.
    pub max_request_count: usize,
    /// Maximum lifetime of a single connection before rotating it.
    /// Zero means unlimited.
    pub max_alive_time: Duration,
    /// Timeout for receiving a response to an in-flight request on a connection.
    pub response_timeout: Duration,
    /// Maximum number of concurrent in-flight requests per connection.
    /// Zero means unlimited; set to 1 for simplex servers.
    pub max_concurrent_requests: usize,
}

impl Default for MultiplexedConnectionConfig {
    fn default() -> Self {
        MultiplexedConnectionConfig {
            max_request_count: 4000,
            max_alive_time: Duration::from_secs(3600),
            response_timeout: Duration::from_secs(4),
            max_concurrent_requests: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeylessPoolConfig {
    pub connection_pool: ConnectionPoolConfig,
    pub request_buffer_size: usize,
    pub request_timeout: Duration,
    pub graceful_close_wait: Duration,
    pub wait_new_channel: bool,
}

impl Default for KeylessPoolConfig {
    fn default() -> Self {
        KeylessPoolConfig {
            connection_pool: ConnectionPoolConfig::new(128, 0),
            request_buffer_size: 128,
            request_timeout: Duration::from_secs(4),
            graceful_close_wait: Duration::from_secs(10),
            wait_new_channel: true,
        }
    }
}

impl KeylessPoolConfig {
    pub fn check(&self) -> anyhow::Result<()> {
        if self.request_buffer_size == 0 {
            return Err(anyhow!("request_buffer_size must be greater than 0"));
        }
        if self.connection_pool.max_idle_count() == 0 {
            return Err(anyhow!(
                "connection_pool.max_idle_count must be greater than 0"
            ));
        }
        if self.connection_pool.min_idle_count() > self.connection_pool.max_idle_count() {
            return Err(anyhow!(
                "connection_pool.min_idle_count ({}) exceeds max_idle_count ({})",
                self.connection_pool.min_idle_count(),
                self.connection_pool.max_idle_count()
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(anyhow!("request_timeout must be greater than 0"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeylessClientConfig {
    pub(crate) addrs: Vec<UpstreamAddr>,
    #[cfg(unix)]
    pub(crate) use_unix_socket: Option<PathBuf>,
    pub(crate) tls_client: Option<OpensslClientConfigBuilder>,
    pub(crate) tls_name: Option<Host>,
    pub(crate) tcp_keepalive: TcpKeepAliveConfig,
    pub(crate) connect_timeout: Duration,
    pub(crate) pool: KeylessPoolConfig,
    pub(crate) connection: MultiplexedConnectionConfig,
}

impl Default for KeylessClientConfig {
    fn default() -> Self {
        KeylessClientConfig::new(UpstreamAddr::new(
            Host::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            CLOUDFLARE_KEYLESS_DEFAULT_PORT,
        ))
    }
}

impl KeylessClientConfig {
    pub fn new(addr: UpstreamAddr) -> Self {
        KeylessClientConfig {
            addrs: vec![addr],
            #[cfg(unix)]
            use_unix_socket: None,
            tls_client: None,
            tls_name: None,
            tcp_keepalive: TcpKeepAliveConfig::default_enabled(),
            connect_timeout: Duration::from_secs(5),
            pool: KeylessPoolConfig::default(),
            connection: MultiplexedConnectionConfig::default(),
        }
    }

    pub fn with_addrs(addrs: Vec<UpstreamAddr>) -> Self {
        KeylessClientConfig {
            addrs,
            #[cfg(unix)]
            use_unix_socket: None,
            tls_client: None,
            tls_name: None,
            tcp_keepalive: TcpKeepAliveConfig::default_enabled(),
            connect_timeout: Duration::from_secs(5),
            pool: KeylessPoolConfig::default(),
            connection: MultiplexedConnectionConfig::default(),
        }
    }

    #[cfg(unix)]
    pub fn with_unix_socket(path: PathBuf) -> Self {
        KeylessClientConfig {
            addrs: Vec::new(),
            use_unix_socket: Some(path),
            tls_client: None,
            tls_name: None,
            tcp_keepalive: TcpKeepAliveConfig::default_enabled(),
            connect_timeout: Duration::from_secs(5),
            pool: KeylessPoolConfig::default(),
            connection: MultiplexedConnectionConfig::default(),
        }
    }

    pub fn addrs(&self) -> &[UpstreamAddr] {
        &self.addrs
    }

    pub fn set_addr(&mut self, addr: UpstreamAddr) {
        self.addrs.clear();
        self.addrs.push(addr);
    }

    pub fn set_addrs(&mut self, addrs: Vec<UpstreamAddr>) {
        self.addrs = addrs;
    }

    pub fn push_addr(&mut self, addr: UpstreamAddr) {
        self.addrs.push(addr);
    }

    #[cfg(unix)]
    pub fn use_unix_socket(&self) -> Option<&PathBuf> {
        self.use_unix_socket.as_ref()
    }

    #[cfg(unix)]
    pub fn set_use_unix_socket(&mut self, path: PathBuf) {
        self.use_unix_socket = Some(path);
    }

    pub fn set_tls_client(&mut self, tls: OpensslClientConfigBuilder) {
        self.tls_client = Some(tls);
    }

    pub fn set_tls_name(&mut self, name: Host) {
        self.tls_name = Some(name);
    }

    pub fn set_tcp_keepalive(&mut self, config: TcpKeepAliveConfig) {
        self.tcp_keepalive = config;
    }

    pub fn set_connect_timeout(&mut self, timeout: Duration) {
        self.connect_timeout = timeout;
    }

    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.pool.request_timeout = timeout;
    }

    pub fn set_response_timeout(&mut self, timeout: Duration) {
        self.connection.response_timeout = timeout;
    }

    pub fn set_request_buffer_size(&mut self, size: usize) {
        self.pool.request_buffer_size = size;
    }

    pub fn connection_pool(&self) -> &ConnectionPoolConfig {
        &self.pool.connection_pool
    }

    pub fn connection_pool_mut(&mut self) -> &mut ConnectionPoolConfig {
        &mut self.pool.connection_pool
    }

    pub fn set_connection_pool(&mut self, config: ConnectionPoolConfig) {
        self.pool.connection_pool = config;
    }

    pub fn set_connection_max_request_count(&mut self, count: usize) {
        self.connection.max_request_count = count;
    }

    pub fn set_connection_max_alive_time(&mut self, time: Duration) {
        self.connection.max_alive_time = time;
    }

    pub fn set_max_concurrent_requests(&mut self, count: usize) {
        self.connection.max_concurrent_requests = count;
    }

    pub fn set_graceful_close_wait(&mut self, wait: Duration) {
        self.pool.graceful_close_wait = wait;
    }

    pub fn set_wait_new_channel(&mut self, wait: bool) {
        self.pool.wait_new_channel = wait;
    }

    pub fn pool_config(&self) -> KeylessPoolConfig {
        self.pool
    }

    pub fn connection_config(&self) -> MultiplexedConnectionConfig {
        self.connection
    }

    pub fn check(&self) -> anyhow::Result<()> {
        #[cfg(unix)]
        let has_unix = self.use_unix_socket.is_some();
        #[cfg(not(unix))]
        let has_unix = false;

        if self.addrs.is_empty() && !has_unix {
            return Err(anyhow!("no keyless server address configured"));
        }
        #[cfg(unix)]
        if has_unix && self.addrs.is_empty() && self.tls_client.is_some() && self.tls_name.is_none()
        {
            return Err(anyhow!(
                "tls_name must be set when using TLS over unix socket without peer addresses"
            ));
        }
        if let Some(tls) = &self.tls_client {
            let mut tls_check = tls.clone();
            tls_check
                .check()
                .context("invalid keyless openssl tls client config")?;
        }
        if self.connect_timeout.is_zero() {
            return Err(anyhow!("connect_timeout must be greater than 0"));
        }
        if self.connection.response_timeout.is_zero() {
            return Err(anyhow!("response_timeout must be greater than 0"));
        }
        self.pool.check()?;
        Ok(())
    }

    pub fn build_client(&self) -> anyhow::Result<KeylessClient> {
        KeylessClient::new(self.clone())
    }

    pub fn build_client_on(&self, rt: &tokio::runtime::Handle) -> anyhow::Result<KeylessClient> {
        KeylessClient::new_on(self.clone(), rt)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::str::FromStr;

    use super::*;

    #[test]
    fn default_config_is_valid() {
        let config = KeylessClientConfig::default();
        assert!(config.check().is_ok());
        assert_eq!(config.addrs().len(), 1);
        assert_eq!(config.addrs()[0].port(), CLOUDFLARE_KEYLESS_DEFAULT_PORT);
        assert_eq!(config.connection_pool().min_idle_count(), 0);
        assert_eq!(config.connection_pool().max_idle_count(), 128);
    }

    #[test]
    fn check_rejects_invalid_values() {
        let config = KeylessClientConfig::with_addrs(Vec::new());
        assert!(config.check().is_err());

        let mut config = KeylessClientConfig::default();
        config.set_request_buffer_size(0);
        assert!(config.check().is_err());

        let mut config = KeylessClientConfig::default();
        config.set_connection_pool(ConnectionPoolConfig::new(0, 0));
        assert!(config.check().is_err());

        let mut config = KeylessClientConfig::default();
        config.set_connection_pool(ConnectionPoolConfig::new(2, 5));
        assert!(config.check().is_err());

        let mut config = KeylessClientConfig::default();
        config.set_connect_timeout(Duration::ZERO);
        assert!(config.check().is_err());

        let mut config = KeylessClientConfig::default();
        config.set_request_timeout(Duration::ZERO);
        assert!(config.check().is_err());

        let mut config = KeylessClientConfig::default();
        config.set_response_timeout(Duration::ZERO);
        assert!(config.check().is_err());

        #[cfg(unix)]
        {
            let mut config = KeylessClientConfig::with_unix_socket(PathBuf::from("/tmp/k.sock"));
            assert!(config.check().is_ok());
            config.set_tls_client(OpensslClientConfigBuilder::with_cache_for_one_site());
            assert!(config.check().is_err());
            config.set_tls_name(Host::from_str("keyless.internal").unwrap());
            assert!(config.check().is_ok());
        }
    }
}
