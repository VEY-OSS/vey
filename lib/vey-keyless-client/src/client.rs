/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time::Instant;

use vey_keyless_protocol::{KeylessRequest, KeylessResponse};

use crate::config::{KeylessClientConfig, KeylessPoolConfig};
use crate::connection::{KeylessConnector, KeylessStreamConnector};
use crate::error::KeylessClientError;
use crate::pool::{
    KeylessConnectionPool, KeylessConnectionPoolHandle, KeylessPoolRequest, KeylessPoolStats,
};

struct KeylessClientInner {
    req_sender: kanal::AsyncSender<KeylessPoolRequest>,
    pool_handle: KeylessConnectionPoolHandle,
    request_timeout: Duration,
    wait_new_channel: bool,
}

/// Request-response Cloudflare Keyless client backed by a multiplexed connection pool.
#[derive(Clone)]
pub struct KeylessClient {
    inner: Arc<KeylessClientInner>,
}

impl Drop for KeylessClientInner {
    fn drop(&mut self) {
        self.pool_handle.try_close_graceful();
    }
}

impl KeylessClient {
    pub fn new(config: KeylessClientConfig) -> anyhow::Result<Self> {
        Self::new_on(config, &Handle::current())
    }

    pub fn new_on(config: KeylessClientConfig, rt: &Handle) -> anyhow::Result<Self> {
        let pool_config = config.pool_config();
        let connector = Arc::new(KeylessStreamConnector::new(config)?);
        Self::with_connector_on(pool_config, connector, rt)
    }

    pub fn with_connector<C>(config: KeylessPoolConfig, connector: Arc<C>) -> anyhow::Result<Self>
    where
        C: KeylessConnector + 'static,
    {
        Self::with_connector_on(config, connector, &Handle::current())
    }

    pub fn with_connector_on<C>(
        config: KeylessPoolConfig,
        connector: Arc<C>,
        rt: &Handle,
    ) -> anyhow::Result<Self>
    where
        C: KeylessConnector + 'static,
    {
        config.check()?;
        let (req_sender, req_receiver) = kanal::bounded_async(config.request_buffer_size);
        let pool_handle = KeylessConnectionPool::spawn_on(
            config.connection_pool,
            connector,
            req_receiver,
            req_sender.clone(),
            config.graceful_close_wait,
            rt,
        );
        Ok(KeylessClient {
            inner: Arc::new(KeylessClientInner {
                req_sender,
                pool_handle,
                request_timeout: config.request_timeout,
                wait_new_channel: config.wait_new_channel,
            }),
        })
    }

    /// Send a keyless request using the configured default request timeout.
    pub async fn send(&self, req: KeylessRequest) -> Result<KeylessResponse, KeylessClientError> {
        self.send_with_timeout(req, self.inner.request_timeout)
            .await
    }

    /// Send a keyless request with an explicit timeout covering queueing and server response.
    pub async fn send_with_timeout(
        &self,
        req: KeylessRequest,
        timeout: Duration,
    ) -> Result<KeylessResponse, KeylessClientError> {
        let stats = self.inner.pool_handle.stats();
        stats.add_request_total();

        if !self.inner.wait_new_channel && self.inner.pool_handle.ready_channels() == 0 {
            self.inner.pool_handle.request_new_connection();
            stats.add_request_dropped();
            return Err(KeylessClientError::NoAvailableConnection);
        }

        if self.inner.pool_handle.alive_connections() == 0 || self.inner.req_sender.is_full() {
            self.inner.pool_handle.request_new_connection();
        }

        let deadline = Instant::now() + timeout;
        let (rsp_sender, rsp_receiver) = oneshot::channel();
        let pool_req = KeylessPoolRequest::new(req, deadline, rsp_sender);

        match tokio::time::timeout_at(deadline, self.inner.req_sender.send(pool_req)).await {
            Ok(Ok(())) => {
                let saturated = stats.saturated_channels();
                if saturated > 0 && saturated >= self.inner.pool_handle.alive_connections() {
                    self.inner.pool_handle.request_new_connection();
                }
            }
            Ok(Err(_)) => {
                stats.add_request_dropped();
                return Err(KeylessClientError::PoolClosed);
            }
            Err(_) => {
                stats.add_request_timeout();
                return Err(KeylessClientError::RequestTimeout);
            }
        }

        match tokio::time::timeout_at(deadline, rsp_receiver).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(KeylessClientError::ConnectionClosed),
            Err(_) => {
                stats.add_request_timeout();
                Err(KeylessClientError::RequestTimeout)
            }
        }
    }

    /// Send a cryptographic request and return its response payload bytes (`OpCode 0xF0`).
    pub async fn request(&self, req: KeylessRequest) -> Result<Vec<u8>, KeylessClientError> {
        let rsp = self.send(req).await?;
        Ok(rsp.into_data()?)
    }

    /// Send a cryptographic request with an explicit timeout and return its response payload bytes.
    pub async fn request_with_timeout(
        &self,
        req: KeylessRequest,
        timeout: Duration,
    ) -> Result<Vec<u8>, KeylessClientError> {
        let rsp = self.send_with_timeout(req, timeout).await?;
        Ok(rsp.into_data()?)
    }

    /// Send a Cloudflare Keyless `Ping` (`0xF1`) and return the echoed `Pong` (`0xF2`) payload.
    pub async fn ping(&self, payload: &[u8]) -> Result<Vec<u8>, KeylessClientError> {
        let req = KeylessRequest::ping(payload)?;
        let rsp = self.send(req).await?;
        Ok(rsp.into_pong()?)
    }

    /// Rotate connections gracefully (for example after peer addresses update).
    pub async fn update_peers(&self) {
        self.inner.pool_handle.update_peers().await;
    }

    /// Gracefully drain and close all pooled connections.
    pub async fn close_graceful(&self) {
        self.inner.pool_handle.close_graceful().await;
    }

    #[inline]
    pub fn stats(&self) -> &Arc<KeylessPoolStats> {
        self.inner.pool_handle.stats()
    }

    #[inline]
    pub fn alive_connections(&self) -> usize {
        self.inner.pool_handle.alive_connections()
    }

    #[inline]
    pub fn ready_channels(&self) -> usize {
        self.inner.pool_handle.ready_channels()
    }
}
