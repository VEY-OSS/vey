/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, oneshot};

use super::KeylessUpstreamConnection;
use crate::config::MultiplexedConnectionConfig;
use crate::pool::{
    KeylessPoolRequest, KeylessPoolScaleHandle, KeylessPoolStats, KeylessReadyChannelGuard,
};

mod state;
use state::StreamSharedState;

mod recv;
use recv::KeylessRecvTask;

mod send;
use send::KeylessSendTask;

pub struct MultiplexedConnection<R, W> {
    config: MultiplexedConnectionConfig,
    stats: Arc<KeylessPoolStats>,
    ready_guard: KeylessReadyChannelGuard,
    reader: R,
    writer: W,
    req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
    req_sender: kanal::AsyncSender<KeylessPoolRequest>,
    quit_notifier: broadcast::Receiver<()>,
}

impl<R, W> MultiplexedConnection<R, W> {
    pub fn new(
        config: MultiplexedConnectionConfig,
        stats: Arc<KeylessPoolStats>,
        reader: R,
        writer: W,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        quit_notifier: broadcast::Receiver<()>,
    ) -> Self {
        let ready_guard = stats.inc_ready_channel();
        MultiplexedConnection {
            config,
            stats,
            ready_guard,
            reader,
            writer,
            req_receiver,
            req_sender,
            quit_notifier,
        }
    }
}

impl<R, W> KeylessUpstreamConnection for MultiplexedConnection<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    async fn run(
        self,
        idle_timeout: Duration,
        min_idle_count: usize,
        scale_handle: Option<KeylessPoolScaleHandle>,
    ) -> anyhow::Result<()> {
        let shared_state = Arc::new(StreamSharedState::default());
        let (reader_close_sender, reader_close_receiver) = oneshot::channel();

        let send_task = KeylessSendTask::new(
            self.config,
            self.stats.clone(),
            self.ready_guard,
            self.req_receiver,
            self.req_sender,
            self.quit_notifier.resubscribe(),
            shared_state.clone(),
        );
        let recv_task = KeylessRecvTask::new(
            self.config.response_timeout,
            self.stats,
            self.quit_notifier,
            reader_close_sender,
            shared_state,
        );

        let reader = self.reader;
        tokio::spawn(async move {
            recv_task.into_running(reader).await;
        });

        // Return as soon as the send side stops accepting requests so the pool
        // can open a replacement connection while in-flight responses finish draining.
        send_task
            .run(
                self.writer,
                reader_close_receiver,
                idle_timeout,
                min_idle_count,
                scale_handle,
            )
            .await
    }
}
