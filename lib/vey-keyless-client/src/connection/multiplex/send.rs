/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, oneshot};
use tokio::time::Instant;

use vey_keyless_protocol::KeylessLocalError;

use super::StreamSharedState;
use crate::config::MultiplexedConnectionConfig;
use crate::error::KeylessClientError;
use crate::pool::{
    KeylessPoolRequest, KeylessPoolScaleHandle, KeylessPoolStats, KeylessReadyChannelGuard,
};

const WRITE_BATCH_MAX: usize = 32;
const SATURATED_PRUNE_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct KeylessSendTask {
    config: MultiplexedConnectionConfig,
    stats: Arc<KeylessPoolStats>,
    ready_guard: Option<KeylessReadyChannelGuard>,
    req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
    req_sender: kanal::AsyncSender<KeylessPoolRequest>,
    quit_notifier: broadcast::Receiver<()>,
    shared_state: Arc<StreamSharedState>,
    semaphore: Option<Arc<Semaphore>>,
    message_id: u32,
}

impl KeylessSendTask {
    pub(super) fn new(
        config: MultiplexedConnectionConfig,
        stats: Arc<KeylessPoolStats>,
        ready_guard: KeylessReadyChannelGuard,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        quit_notifier: broadcast::Receiver<()>,
        shared_state: Arc<StreamSharedState>,
    ) -> Self {
        let semaphore = (config.max_concurrent_requests > 0)
            .then(|| Arc::new(Semaphore::new(config.max_concurrent_requests)));
        KeylessSendTask {
            config,
            stats,
            ready_guard: Some(ready_guard),
            req_receiver,
            req_sender,
            quit_notifier,
            shared_state,
            semaphore,
            message_id: 0,
        }
    }

    fn release_ready_channel(&mut self) {
        let _ = self.ready_guard.take();
    }

    fn requeue_request(&self, req: KeylessPoolRequest, permit: Option<OwnedSemaphorePermit>) {
        drop(permit);
        if self.req_sender.is_full() {
            if !req.rsp_sender.is_closed() {
                self.stats.add_request_dropped();
            }
            req.fail_closed();
            return;
        }
        match self.req_sender.try_send(req) {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                self.stats.add_request_dropped();
            }
        }
    }

    fn fail_batch_pending(&self, ids: &[u32], err: &io::Error) {
        for &id in ids {
            if let Some(pending) = self.shared_state.fetch_request(id) {
                if !pending.is_closed() {
                    self.stats.add_request_dropped();
                }
                pending.send_error(KeylessClientError::ProtocolError(
                    KeylessLocalError::WriteFailed(io::Error::new(err.kind(), err.to_string())),
                ));
            }
        }
    }

    fn try_recv_with_permit(&self) -> Option<(KeylessPoolRequest, Option<OwnedSemaphorePermit>)> {
        let permit = if let Some(sem) = &self.semaphore {
            match sem.clone().try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => return None,
            }
        } else {
            None
        };
        match self.req_receiver.try_recv() {
            Ok(Some(req)) => Some((req, permit)),
            Ok(None) | Err(_) => None,
        }
    }

    pub(super) async fn run<W>(
        mut self,
        mut writer: W,
        mut reader_close_receiver: oneshot::Receiver<KeylessLocalError>,
        idle_timeout: Duration,
        min_idle_count: usize,
        scale_handle: Option<KeylessPoolScaleHandle>,
    ) -> anyhow::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        let mut request_count: usize = 0;
        let max_request_count = self.config.max_request_count;
        let has_alive_limit = !self.config.max_alive_time.is_zero();
        let has_idle_limit = !idle_timeout.is_zero();

        let mut alive_sleep = Box::pin(tokio::time::sleep(self.config.max_alive_time));
        let mut idle_sleep = Box::pin(tokio::time::sleep(idle_timeout));

        loop {
            tokio::select! {
                biased;

                r = &mut reader_close_receiver => {
                    self.release_ready_channel();
                    let _ = writer.shutdown().await;
                    return match r {
                        Ok(e) => Err(anyhow!("reader side closed with error: {e}")),
                        Err(_) => Ok(()),
                    };
                }
                _ = self.quit_notifier.recv() => {
                    self.release_ready_channel();
                    let _ = writer.shutdown().await;
                    return Ok(());
                }
                r = recv_with_permit(
                    &self.semaphore,
                    &self.req_receiver,
                    &self.stats,
                    &self.shared_state,
                    scale_handle.as_ref(),
                ) => {
                    match r {
                        Ok((first_req, first_permit)) => {
                            if self.shared_state.is_shutting_down() {
                                self.release_ready_channel();
                                self.requeue_request(first_req, first_permit);
                                let _ = writer.shutdown().await;
                                return match reader_close_receiver.try_recv() {
                                    Ok(e) => Err(anyhow!("reader side closed with error: {e}")),
                                    Err(_) => Ok(()),
                                };
                            }
                            if first_req.is_expired() {
                                if !first_req.rsp_sender.is_closed() {
                                    self.stats.add_request_timeout();
                                }
                                first_req.fail_timeout();
                                continue;
                            }
                            if has_idle_limit {
                                idle_sleep.as_mut().reset(Instant::now() + idle_timeout);
                            }

                            let mut batch_ids = [0u32; WRITE_BATCH_MAX];
                            let first_id = match self
                                .write_request(&mut writer, first_req, first_permit)
                                .await
                            {
                                Ok(id) => id,
                                Err(e) => {
                                    self.shared_state.begin_shutdown();
                                    self.release_ready_channel();
                                    return Err(anyhow!("send keyless request failed: {e}"));
                                }
                            };
                            batch_ids[0] = first_id;
                            request_count += 1;

                            let mut batch = 1usize;
                            while batch < WRITE_BATCH_MAX
                                && (max_request_count == 0 || request_count < max_request_count)
                            {
                                let Some((req, permit)) = self.try_recv_with_permit() else {
                                    break;
                                };
                                if self.shared_state.is_shutting_down() {
                                    self.release_ready_channel();
                                    self.requeue_request(req, permit);
                                    let _ = writer.shutdown().await;
                                    return match reader_close_receiver.try_recv() {
                                        Ok(e) => Err(anyhow!("reader side closed with error: {e}")),
                                        Err(_) => Ok(()),
                                    };
                                }
                                if req.is_expired() {
                                    if !req.rsp_sender.is_closed() {
                                        self.stats.add_request_timeout();
                                    }
                                    req.fail_timeout();
                                    continue;
                                }
                                let id = match self.write_request(&mut writer, req, permit).await {
                                    Ok(id) => id,
                                    Err(e) => {
                                        self.shared_state.begin_shutdown();
                                        self.release_ready_channel();
                                        self.fail_batch_pending(&batch_ids[..batch], &e);
                                        return Err(anyhow!("send keyless request failed: {e}"));
                                    }
                                };
                                batch_ids[batch] = id;
                                request_count += 1;
                                batch += 1;
                            }

                            if let Err(e) = writer.flush().await {
                                self.shared_state.begin_shutdown();
                                self.release_ready_channel();
                                self.fail_batch_pending(&batch_ids[..batch], &e);
                                let _ = writer.shutdown().await;
                                return Err(anyhow!("flush keyless request failed: {e}"));
                            }

                            if max_request_count > 0 && request_count >= max_request_count {
                                self.release_ready_channel();
                                let _ = writer.shutdown().await;
                                return Ok(());
                            }

                            if let Some(sem) = &self.semaphore
                                && sem.available_permits() == 0
                                && !self.req_receiver.is_empty()
                                && let Some(handle) = &scale_handle
                            {
                                handle.request_new_connection();
                            }
                        }
                        Err(_) => {
                            self.release_ready_channel();
                            let _ = writer.shutdown().await;
                            return Ok(());
                        }
                    }
                }
                _ = async {
                    if has_alive_limit {
                        alive_sleep.as_mut().await;
                    } else {
                        future::pending::<()>().await;
                    }
                } => {
                    self.release_ready_channel();
                    let _ = writer.shutdown().await;
                    return Ok(());
                }
                _ = async {
                    if has_idle_limit {
                        idle_sleep.as_mut().await;
                    } else {
                        future::pending::<()>().await;
                    }
                } => {
                    if self.stats.alive_connections() > min_idle_count {
                        self.release_ready_channel();
                        let _ = writer.shutdown().await;
                        return Ok(());
                    }
                    idle_sleep.as_mut().reset(Instant::now() + idle_timeout);
                }
            }
        }
    }

    async fn write_request<W>(
        &mut self,
        writer: &mut W,
        mut data: KeylessPoolRequest,
        permit: Option<OwnedSemaphorePermit>,
    ) -> io::Result<u32>
    where
        W: AsyncWrite + Unpin,
    {
        let id = self.message_id;
        self.message_id = self.message_id.wrapping_add(1);
        data.req.set_id(id);

        self.shared_state.add_request(id, data.rsp_sender, permit);

        match writer.write_all(data.req.as_bytes()).await {
            Ok(_) => {
                self.stats.add_request_sent();
                Ok(id)
            }
            Err(e) => {
                if let Some(pending) = self.shared_state.fetch_request(id) {
                    if !pending.is_closed() {
                        self.stats.add_request_dropped();
                    }
                    let kind = e.kind();
                    pending.send_error(KeylessClientError::ProtocolError(
                        KeylessLocalError::WriteFailed(io::Error::new(kind, e.to_string())),
                    ));
                }
                let _ = writer.shutdown().await;
                Err(e)
            }
        }
    }
}

async fn recv_with_permit(
    semaphore: &Option<Arc<Semaphore>>,
    req_receiver: &kanal::AsyncReceiver<KeylessPoolRequest>,
    stats: &Arc<KeylessPoolStats>,
    shared_state: &StreamSharedState,
    scale_handle: Option<&KeylessPoolScaleHandle>,
) -> Result<(KeylessPoolRequest, Option<OwnedSemaphorePermit>), kanal::ReceiveError> {
    let permit = if let Some(sem) = semaphore {
        if let Ok(p) = sem.clone().try_acquire_owned() {
            Some(p)
        } else {
            shared_state.prune_closed();
            if let Ok(p) = sem.clone().try_acquire_owned() {
                Some(p)
            } else {
                let _saturated_guard = stats.inc_saturated_channel();
                if !req_receiver.is_empty()
                    && let Some(handle) = scale_handle
                {
                    handle.request_new_connection();
                }
                loop {
                    match tokio::time::timeout(
                        SATURATED_PRUNE_INTERVAL,
                        sem.clone().acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(p)) => break Some(p),
                        Ok(Err(_)) => break None,
                        Err(_) => {
                            shared_state.prune_closed();
                        }
                    }
                }
            }
        }
    } else {
        None
    };
    let req = req_receiver.recv().await?;
    Ok((req, permit))
}
