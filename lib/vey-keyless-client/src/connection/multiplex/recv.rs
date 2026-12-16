/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, BufReader};
use tokio::sync::{broadcast, oneshot};
use tokio::time::{Instant, Interval, MissedTickBehavior};

use vey_io_ext::LimitedBufReadExt;
use vey_keyless_protocol::{
    KeylessLocalError, KeylessResponse, KeylessResponseBody, READ_BUF_CAPACITY,
};

use super::StreamSharedState;
use crate::error::KeylessClientError;
use crate::pool::KeylessPoolStats;

pub(super) struct KeylessRecvTask {
    rsp_recv_timeout: Duration,
    stats: Arc<KeylessPoolStats>,
    quit_notifier: broadcast::Receiver<()>,
    reader_close_sender: oneshot::Sender<KeylessLocalError>,
    shared_state: Arc<StreamSharedState>,
}

impl KeylessRecvTask {
    pub(super) fn new(
        rsp_recv_timeout: Duration,
        stats: Arc<KeylessPoolStats>,
        quit_notifier: broadcast::Receiver<()>,
        reader_close_sender: oneshot::Sender<KeylessLocalError>,
        shared_state: Arc<StreamSharedState>,
    ) -> Self {
        KeylessRecvTask {
            rsp_recv_timeout,
            stats,
            quit_notifier,
            reader_close_sender,
            shared_state,
        }
    }

    pub(super) async fn into_running<R>(mut self, reader: R)
    where
        R: AsyncRead + Unpin,
    {
        let err = match self.run_online(reader).await {
            Ok(()) => None,
            Err(e) => {
                self.shared_state.begin_shutdown();
                let err_for_pending = map_local_error_for_pending(&e);
                let _ = self.reader_close_sender.send(e);
                Some(err_for_pending)
            }
        };

        self.shared_state.drain(|_id, pending| {
            if !pending.is_closed() {
                self.stats.add_request_dropped();
            }
            let err = err
                .as_ref()
                .map(clone_pending_error)
                .unwrap_or(KeylessClientError::ConnectionClosed);
            pending.send_error(err);
        });
    }

    async fn run_online<R>(&mut self, reader: R) -> Result<(), KeylessLocalError>
    where
        R: AsyncRead + Unpin,
    {
        let timeout_period = self.rsp_recv_timeout.max(Duration::from_millis(10));
        let mut timeout_interval =
            tokio::time::interval_at(Instant::now() + timeout_period, timeout_period);
        timeout_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut buf_reader = BufReader::new(reader);
        let mut buf = Vec::with_capacity(READ_BUF_CAPACITY);

        loop {
            tokio::select! {
                biased;

                r = buf_reader.fill_wait_data() => {
                    match r {
                        Ok(true) => {
                            let rsp = KeylessResponse::read(&mut buf_reader, &mut buf).await?;
                            self.handle_rsp(rsp);
                        }
                        Ok(false) => {
                            self.shared_state.begin_shutdown();
                            return Err(KeylessLocalError::Closed);
                        }
                        Err(e) => return Err(KeylessLocalError::ReadFailed(e)),
                    }
                }
                _ = self.quit_notifier.recv() => {
                    return tokio::time::timeout(
                        self.rsp_recv_timeout,
                        self.recv_all_pending(&mut buf_reader, &mut buf),
                    )
                    .await
                    .unwrap_or(Ok(()));
                }
                _ = self.reader_close_sender.closed() => {
                    return self.run_offline(buf_reader, buf, timeout_interval).await;
                }
                _ = timeout_interval.tick() => {
                    self.shared_state.rotate_timeout(|_id, pending| {
                        if !pending.is_closed() {
                            self.stats.add_request_timeout();
                        }
                        pending.send_error(KeylessClientError::RequestTimeout);
                    });
                }
            }
        }
    }

    async fn run_offline<R>(
        &mut self,
        mut buf_reader: BufReader<R>,
        mut buf: Vec<u8>,
        mut timeout_interval: Interval,
    ) -> Result<(), KeylessLocalError>
    where
        R: AsyncRead + Unpin,
    {
        loop {
            if !self.shared_state.has_pending() {
                return Ok(());
            }

            tokio::select! {
                biased;

                r = buf_reader.fill_wait_data() => {
                    match r {
                        Ok(true) => {
                            let rsp = KeylessResponse::read(&mut buf_reader, &mut buf).await?;
                            self.handle_rsp(rsp);
                        }
                        Ok(false) => {
                            self.shared_state.begin_shutdown();
                            return Err(KeylessLocalError::Closed);
                        }
                        Err(e) => return Err(KeylessLocalError::ReadFailed(e)),
                    }
                }
                _ = self.quit_notifier.recv() => {
                    return tokio::time::timeout(
                        self.rsp_recv_timeout,
                        self.recv_all_pending(&mut buf_reader, &mut buf),
                    )
                    .await
                    .unwrap_or(Ok(()));
                }
                _ = timeout_interval.tick() => {
                    self.shared_state.rotate_timeout(|_id, pending| {
                        if !pending.is_closed() {
                            self.stats.add_request_timeout();
                        }
                        pending.send_error(KeylessClientError::RequestTimeout);
                    });
                }
            }
        }
    }

    async fn recv_all_pending<R>(
        &self,
        reader: &mut R,
        buf: &mut Vec<u8>,
    ) -> Result<(), KeylessLocalError>
    where
        R: AsyncRead + Unpin,
    {
        loop {
            if !self.shared_state.has_pending() {
                return Ok(());
            }
            let rsp = KeylessResponse::read(reader, buf).await?;
            self.handle_rsp(rsp);
        }
    }

    fn handle_rsp(&self, rsp: KeylessResponse) {
        let rsp_id = rsp.id();
        match rsp.body() {
            KeylessResponseBody::Data(_) | KeylessResponseBody::Pong(_) => {
                self.stats.add_response_ok();
            }
            KeylessResponseBody::Error(_) => {
                self.stats.add_response_server_error();
            }
        }
        if let Some(pending) = self.shared_state.fetch_request(rsp_id) {
            if !pending.send_response(rsp) {
                self.stats.add_response_dropped();
            }
        } else {
            self.stats.add_response_dropped();
        }
    }
}

#[derive(Clone, Copy)]
enum PendingErrorKind {
    ConnectionClosed,
    InvalidMessageLength,
    UnexpectedVersion(u8, u8),
    NotEnoughData,
    InvalidItemLength(u8),
    InvalidItemTag(u8),
    InvalidOpCode(u8),
    UnexpectedResponseOpCode(u8),
}

fn map_local_error_for_pending(err: &KeylessLocalError) -> PendingErrorKind {
    match err {
        KeylessLocalError::Closed
        | KeylessLocalError::ReadFailed(_)
        | KeylessLocalError::WriteFailed(_) => PendingErrorKind::ConnectionClosed,
        KeylessLocalError::InvalidMessageLength => PendingErrorKind::InvalidMessageLength,
        KeylessLocalError::UnexpectedVersion(maj, min) => {
            PendingErrorKind::UnexpectedVersion(*maj, *min)
        }
        KeylessLocalError::NotEnoughData => PendingErrorKind::NotEnoughData,
        KeylessLocalError::InvalidItemLength(tag) => PendingErrorKind::InvalidItemLength(*tag),
        KeylessLocalError::InvalidItemTag(tag) => PendingErrorKind::InvalidItemTag(*tag),
        KeylessLocalError::InvalidOpCode(op) => PendingErrorKind::InvalidOpCode(*op),
        KeylessLocalError::UnexpectedResponseOpCode(op) => {
            PendingErrorKind::UnexpectedResponseOpCode(*op)
        }
    }
}

fn clone_pending_error(kind: &PendingErrorKind) -> KeylessClientError {
    match *kind {
        PendingErrorKind::ConnectionClosed => KeylessClientError::ConnectionClosed,
        PendingErrorKind::InvalidMessageLength => {
            KeylessClientError::ProtocolError(KeylessLocalError::InvalidMessageLength)
        }
        PendingErrorKind::UnexpectedVersion(maj, min) => {
            KeylessClientError::ProtocolError(KeylessLocalError::UnexpectedVersion(maj, min))
        }
        PendingErrorKind::NotEnoughData => {
            KeylessClientError::ProtocolError(KeylessLocalError::NotEnoughData)
        }
        PendingErrorKind::InvalidItemLength(tag) => {
            KeylessClientError::ProtocolError(KeylessLocalError::InvalidItemLength(tag))
        }
        PendingErrorKind::InvalidItemTag(tag) => {
            KeylessClientError::ProtocolError(KeylessLocalError::InvalidItemTag(tag))
        }
        PendingErrorKind::InvalidOpCode(op) => {
            KeylessClientError::ProtocolError(KeylessLocalError::InvalidOpCode(op))
        }
        PendingErrorKind::UnexpectedResponseOpCode(op) => {
            KeylessClientError::ProtocolError(KeylessLocalError::UnexpectedResponseOpCode(op))
        }
    }
}
