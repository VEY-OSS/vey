/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::Instant;

use vey_io_ext::AsyncStream;
#[cfg(unix)]
use vey_keyless_protocol::CLOUDFLARE_KEYLESS_DEFAULT_PORT;
use vey_openssl::SslConnector;
use vey_types::net::{Host, OpensslClientConfig, UpstreamAddr};

use crate::config::KeylessClientConfig;
use crate::pool::{KeylessPoolRequest, KeylessPoolScaleHandle, KeylessPoolStats};

mod multiplex;
pub use multiplex::MultiplexedConnection;

pub trait KeylessUpstreamConnection: Send + 'static {
    fn run(
        self,
        idle_timeout: Duration,
        min_idle_count: usize,
        scale_handle: Option<KeylessPoolScaleHandle>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

#[async_trait]
pub trait KeylessConnector: Send + Sync {
    type Connection: KeylessUpstreamConnection;

    async fn new_connection(
        &self,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        quit_notifier: broadcast::Receiver<()>,
        stats: Arc<KeylessPoolStats>,
    ) -> anyhow::Result<Self::Connection>;
}

pub type BoxKeylessReader = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxKeylessWriter = Box<dyn AsyncWrite + Send + Unpin>;

pub struct KeylessStreamConnector {
    config: KeylessClientConfig,
    tls_client: Option<OpensslClientConfig>,
    next_addr: AtomicUsize,
}

impl KeylessStreamConnector {
    pub fn new(mut config: KeylessClientConfig) -> anyhow::Result<Self> {
        config.check()?;
        let tls_client = match &mut config.tls_client {
            Some(builder) => {
                builder
                    .check()
                    .context("invalid keyless openssl TLS client config")?;
                Some(
                    builder
                        .build()
                        .context("failed to build keyless openssl TLS client config")?,
                )
            }
            None => None,
        };
        Ok(KeylessStreamConnector {
            config,
            tls_client,
            next_addr: AtomicUsize::new(0),
        })
    }

    fn pick_upstream(&self) -> Option<&UpstreamAddr> {
        let len = self.config.addrs.len();
        match len {
            0 => None,
            1 => Some(&self.config.addrs[0]),
            n => {
                let idx = self.next_addr.fetch_add(1, Ordering::Relaxed) % n;
                Some(&self.config.addrs[idx])
            }
        }
    }

    async fn resolve_upstream(
        &self,
        upstream: &UpstreamAddr,
        deadline: Instant,
    ) -> anyhow::Result<Vec<SocketAddr>> {
        match upstream.host() {
            Host::Ip(ip) => Ok(vec![SocketAddr::new(*ip, upstream.port())]),
            Host::Domain(domain) => {
                let addrs = match tokio::time::timeout_at(
                    deadline,
                    tokio::net::lookup_host((domain.as_str(), upstream.port())),
                )
                .await
                {
                    Ok(Ok(addrs)) => addrs.collect::<Vec<_>>(),
                    Ok(Err(e)) => {
                        return Err(anyhow!("failed to resolve keyless peer {upstream}: {e}"));
                    }
                    Err(_) => {
                        return Err(anyhow!("timeout resolving keyless peer {upstream}"));
                    }
                };
                if addrs.is_empty() {
                    return Err(anyhow!("no address resolved for keyless peer {upstream}"));
                }
                Ok(addrs)
            }
        }
    }

    async fn tcp_connect(&self, upstream: &UpstreamAddr) -> anyhow::Result<TcpStream> {
        let deadline = Instant::now() + self.config.connect_timeout;
        let peers = self.resolve_upstream(upstream, deadline).await?;
        let mut last_err = None;
        for peer in peers {
            if Instant::now() >= deadline {
                return Err(anyhow!("timeout connecting to keyless peer {upstream}"));
            }
            let socket = match vey_socket::tcp::new_socket_to(
                peer.ip(),
                &Default::default(),
                &self.config.tcp_keepalive,
                &Default::default(),
                true,
            ) {
                Ok(s) => s,
                Err(e) => {
                    last_err = Some(anyhow!("failed to create socket for {peer}: {e}"));
                    continue;
                }
            };
            match tokio::time::timeout_at(deadline, socket.connect(peer)).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(e)) => {
                    last_err = Some(anyhow!("failed to connect to keyless peer {peer}: {e}"));
                }
                Err(_) => {
                    return Err(anyhow!("timeout connecting to keyless peer {peer}"));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no address available for keyless peer {upstream}")))
    }

    async fn wrap_tls<S>(
        &self,
        stream: S,
        tls: &OpensslClientConfig,
        tls_name: &Host,
        port: u16,
    ) -> anyhow::Result<(BoxKeylessReader, BoxKeylessWriter)>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let ssl = tls
            .build_ssl(tls_name, port)
            .context("failed to build keyless OpenSSL state")?;
        let connector = SslConnector::new(ssl, stream)
            .map_err(|e| anyhow!("failed to create keyless OpenSSL connector: {e}"))?;
        match tokio::time::timeout(tls.handshake_timeout, connector.connect()).await {
            Ok(Ok(tls_stream)) => {
                let (r, w) = tls_stream.into_split();
                Ok((Box::new(r), Box::new(w)))
            }
            Ok(Err(e)) => Err(anyhow!("keyless TLS handshake failed: {e}")),
            Err(_) => Err(anyhow!("keyless TLS handshake timed out")),
        }
    }

    async fn connect_stream(&self) -> anyhow::Result<(BoxKeylessReader, BoxKeylessWriter)> {
        #[cfg(unix)]
        if let Some(path) = &self.config.use_unix_socket {
            let stream = match tokio::time::timeout(
                self.config.connect_timeout,
                tokio::net::UnixStream::connect(path),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    return Err(anyhow!(
                        "failed to connect to keyless unix socket {}: {e}",
                        path.display()
                    ));
                }
                Err(_) => {
                    return Err(anyhow!(
                        "timeout connecting to keyless unix socket {}",
                        path.display()
                    ));
                }
            };
            if let Some(tls) = &self.tls_client {
                let tls_name = self
                    .config
                    .tls_name
                    .as_ref()
                    .or_else(|| self.config.addrs.first().map(|u| u.host()))
                    .ok_or_else(|| anyhow!("tls_name is required for TLS over unix socket"))?;
                let port = self
                    .config
                    .addrs
                    .first()
                    .map(|u| u.port())
                    .unwrap_or(CLOUDFLARE_KEYLESS_DEFAULT_PORT);
                return self.wrap_tls(stream, tls, tls_name, port).await;
            }
            let (r, w) = stream.into_split();
            return Ok((Box::new(r), Box::new(w)));
        }

        let upstream = self
            .pick_upstream()
            .ok_or_else(|| anyhow!("no keyless peer address configured"))?;
        let tcp_stream = self.tcp_connect(upstream).await?;
        if let Some(tls) = &self.tls_client {
            let tls_name = self
                .config
                .tls_name
                .as_ref()
                .unwrap_or_else(|| upstream.host());
            self.wrap_tls(tcp_stream, tls, tls_name, upstream.port())
                .await
        } else {
            let (r, w) = tcp_stream.into_split();
            Ok((Box::new(r), Box::new(w)))
        }
    }
}

#[async_trait]
impl KeylessConnector for KeylessStreamConnector {
    type Connection = MultiplexedConnection<BoxKeylessReader, BoxKeylessWriter>;

    async fn new_connection(
        &self,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        quit_notifier: broadcast::Receiver<()>,
        stats: Arc<KeylessPoolStats>,
    ) -> anyhow::Result<Self::Connection> {
        stats.add_conn_attempt();
        let (r, w) = self.connect_stream().await?;
        stats.add_conn_established();

        Ok(MultiplexedConnection::new(
            self.config.connection,
            stats,
            r,
            w,
            req_receiver,
            req_sender,
            quit_notifier,
        ))
    }
}
