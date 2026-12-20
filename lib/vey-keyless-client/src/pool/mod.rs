/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use log::debug;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};

use vey_keyless_protocol::{KeylessRequest, KeylessResponse};
use vey_types::net::ConnectionPoolConfig;

use crate::connection::{KeylessConnector, KeylessUpstreamConnection};
use crate::error::KeylessClientError;

mod stats;
pub use stats::{KeylessAliveConnectionGuard, KeylessPoolStats, KeylessReadyChannelGuard};

const CMD_CHANNEL_SIZE: usize = 32;
const DIAL_RETRY_BACKOFF: Duration = Duration::from_millis(100);

pub struct KeylessPoolRequest {
    pub(crate) req: KeylessRequest,
    pub(crate) deadline: Instant,
    pub(crate) rsp_sender: oneshot::Sender<Result<KeylessResponse, KeylessClientError>>,
}

impl KeylessPoolRequest {
    pub fn new(
        req: KeylessRequest,
        deadline: Instant,
        rsp_sender: oneshot::Sender<Result<KeylessResponse, KeylessClientError>>,
    ) -> Self {
        KeylessPoolRequest {
            req,
            deadline,
            rsp_sender,
        }
    }

    #[inline]
    pub(crate) fn is_expired(&self) -> bool {
        self.rsp_sender.is_closed() || Instant::now() >= self.deadline
    }

    pub(crate) fn fail_timeout(self) {
        let _ = self
            .rsp_sender
            .send(Err(KeylessClientError::RequestTimeout));
    }

    pub(crate) fn fail_closed(self) {
        let _ = self
            .rsp_sender
            .send(Err(KeylessClientError::ConnectionClosed));
    }
}

enum KeylessPoolCmd {
    UpdatePeers,
    CloseGraceful(Option<oneshot::Sender<()>>),
    NewConnection,
}

#[derive(Clone)]
pub struct KeylessPoolScaleHandle {
    cmd_sender: mpsc::WeakSender<KeylessPoolCmd>,
}

impl KeylessPoolScaleHandle {
    pub fn request_new_connection(&self) {
        if let Some(sender) = self.cmd_sender.upgrade() {
            let _ = sender.try_send(KeylessPoolCmd::NewConnection);
        }
    }
}

#[derive(Clone)]
pub struct KeylessConnectionPoolHandle {
    cmd_sender: mpsc::Sender<KeylessPoolCmd>,
    stats: Arc<KeylessPoolStats>,
}

impl KeylessConnectionPoolHandle {
    pub async fn update_peers(&self) {
        let _ = self.cmd_sender.send(KeylessPoolCmd::UpdatePeers).await;
    }

    pub async fn close_graceful(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_sender
            .send(KeylessPoolCmd::CloseGraceful(Some(tx)))
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    pub fn try_close_graceful(&self) {
        let _ = self
            .cmd_sender
            .try_send(KeylessPoolCmd::CloseGraceful(None));
    }

    pub fn request_new_connection(&self) {
        let _ = self.cmd_sender.try_send(KeylessPoolCmd::NewConnection);
    }

    #[inline]
    pub fn stats(&self) -> &Arc<KeylessPoolStats> {
        &self.stats
    }

    #[inline]
    pub fn alive_connections(&self) -> usize {
        self.stats.alive_connections()
    }

    #[inline]
    pub fn ready_channels(&self) -> usize {
        self.stats.ready_channels()
    }
}

pub struct KeylessConnectionPool<C: KeylessConnector> {
    config: ConnectionPoolConfig,
    connector: Arc<C>,
    stats: Arc<KeylessPoolStats>,

    req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
    req_sender: kanal::AsyncSender<KeylessPoolRequest>,
    scale_handle: KeylessPoolScaleHandle,

    connection_id: u64,
    connection_close_receiver: mpsc::Receiver<u64>,
    connection_close_sender: mpsc::Sender<u64>,

    connection_quit_notifier: broadcast::Sender<()>,
    graceful_close_wait: Duration,
}

impl<C> KeylessConnectionPool<C>
where
    C: KeylessConnector + 'static,
{
    fn new(
        config: ConnectionPoolConfig,
        connector: Arc<C>,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        graceful_close_wait: Duration,
        scale_handle: KeylessPoolScaleHandle,
    ) -> Self {
        let (connection_close_sender, connection_close_receiver) = mpsc::channel(16);
        let connection_quit_notifier = broadcast::Sender::new(1);
        KeylessConnectionPool {
            config,
            connector,
            stats: Arc::new(KeylessPoolStats::default()),
            req_receiver,
            req_sender,
            scale_handle,
            connection_id: 0,
            connection_close_receiver,
            connection_close_sender,
            connection_quit_notifier,
            graceful_close_wait,
        }
    }

    pub fn spawn(
        config: ConnectionPoolConfig,
        connector: Arc<C>,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        graceful_close_wait: Duration,
    ) -> KeylessConnectionPoolHandle {
        Self::spawn_on(
            config,
            connector,
            req_receiver,
            req_sender,
            graceful_close_wait,
            &Handle::current(),
        )
    }

    pub fn spawn_on(
        config: ConnectionPoolConfig,
        connector: Arc<C>,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        graceful_close_wait: Duration,
        rt: &Handle,
    ) -> KeylessConnectionPoolHandle {
        let (cmd_sender, cmd_receiver) = mpsc::channel(CMD_CHANNEL_SIZE);
        let scale_handle = KeylessPoolScaleHandle {
            cmd_sender: cmd_sender.downgrade(),
        };
        let pool = KeylessConnectionPool::new(
            config,
            connector,
            req_receiver,
            req_sender,
            graceful_close_wait,
            scale_handle,
        );
        let stats = pool.stats.clone();
        rt.spawn(async move {
            pool.into_running(cmd_receiver).await;
        });
        KeylessConnectionPoolHandle { cmd_sender, stats }
    }

    async fn into_running(mut self, mut cmd_receiver: mpsc::Receiver<KeylessPoolCmd>) {
        let check_interval_duration = self.config.check_interval();
        let mut connection_check_interval = if !check_interval_duration.is_zero() {
            let mut interval = tokio::time::interval(check_interval_duration);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            Some(interval)
        } else {
            self.check_create_connection(0, self.config.min_idle_count());
            None
        };

        loop {
            // `interval` completes its first tick immediately. Prefer an in-flight
            // NewConnection so that tick does not open a second socket for the
            // same queued request.
            tokio::select! {
                biased;

                r = cmd_receiver.recv() => {
                    let Some(cmd) = r else {
                        let _ = self.connection_quit_notifier.send(());
                        break;
                    };

                    match cmd {
                        KeylessPoolCmd::UpdatePeers => {
                            let new_quit_notifier = broadcast::Sender::new(1);
                            let old_quit_notifier =
                                mem::replace(&mut self.connection_quit_notifier, new_quit_notifier);
                            let graceful_close_wait = self.graceful_close_wait;
                            tokio::spawn(async move {
                                if !graceful_close_wait.is_zero() {
                                    tokio::time::sleep(graceful_close_wait).await;
                                }
                                let _ = old_quit_notifier.send(());
                            });
                            let target = self
                                .stats
                                .alive_connections()
                                .max(self.config.min_idle_count());
                            self.check_create_connection(0, target);
                        }
                        KeylessPoolCmd::CloseGraceful(done) => {
                            if !self.graceful_close_wait.is_zero() {
                                tokio::time::sleep(self.graceful_close_wait).await;
                            }
                            let _ = self.connection_quit_notifier.send(());
                            if let Some(tx) = done {
                                let _ = tx.send(());
                            }
                            break;
                        }
                        KeylessPoolCmd::NewConnection => {
                            if self.stats.alive_connections() < self.config.max_idle_count() {
                                self.create_connection();
                            }
                        }
                    }
                }
                _ = self.connection_close_receiver.recv() => {
                    let target = if !self.req_receiver.is_empty() {
                        self.config.min_idle_count().max(1)
                    } else {
                        self.config.min_idle_count()
                    };
                    self.check_create_connection(self.stats.alive_connections(), target);
                }
                _ = async {
                    if let Some(interval) = &mut connection_check_interval {
                        interval.tick().await;
                    } else {
                        future::pending::<()>().await;
                    }
                } => {
                    let target = if !self.req_receiver.is_empty() {
                        self.config.min_idle_count().max(1)
                    } else {
                        self.config.min_idle_count()
                    };
                    self.check_create_connection(self.stats.alive_connections(), target);
                }
            }
        }
    }

    fn check_create_connection(&mut self, alive: usize, target: usize) {
        let target = target.min(self.config.max_idle_count());
        if alive < target {
            for _ in alive..target {
                self.create_connection();
            }
        }
    }

    fn create_connection(&mut self) {
        self.connection_id = self.connection_id.wrapping_add(1);
        let connector = self.connector.clone();
        let connection_id = self.connection_id;
        let req_receiver = self.req_receiver.clone();
        let req_sender = self.req_sender.clone();
        let connection_close_sender = self.connection_close_sender.clone();
        let connection_quit_notifier = self.connection_quit_notifier.subscribe();
        let pool_stats = self.stats.clone();
        let idle_timeout = self.config.idle_timeout();
        let min_idle_count = self.config.min_idle_count();
        let scale_handle = self.scale_handle.clone();
        // Acquire guard synchronously so alive_connections reflects in-progress dials.
        let alive_guard = self.stats.inc_alive_connection();

        tokio::spawn(async move {
            let retry_req_receiver = req_receiver.clone();
            let mut retry_quit_notifier = connection_quit_notifier.resubscribe();
            match connector
                .new_connection(
                    req_receiver,
                    req_sender,
                    connection_quit_notifier,
                    pool_stats,
                )
                .await
            {
                Ok(connection) => {
                    if let Err(e) = connection
                        .run(idle_timeout, min_idle_count, Some(scale_handle))
                        .await
                    {
                        debug!("keyless connection #{connection_id} closed with error: {e}");
                    }
                    drop(alive_guard);
                    let _ = connection_close_sender.try_send(connection_id);
                }
                Err(e) => {
                    debug!("failed to create keyless connection #{connection_id}: {e}");
                    drop(alive_guard);
                    if min_idle_count > 0 || !retry_req_receiver.is_empty() {
                        tokio::select! {
                            _ = tokio::time::sleep(DIAL_RETRY_BACKOFF) => {
                                let _ = connection_close_sender.try_send(connection_id);
                            }
                            _ = retry_quit_notifier.recv() => {}
                        }
                    }
                }
            }
        });
    }
}
