/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};

#[derive(Default)]
pub struct KeylessPoolStats {
    conn_attempt: AtomicU64,
    conn_established: AtomicU64,
    alive_connection: AtomicIsize,
    ready_channel: AtomicIsize,
    saturated_channel: AtomicIsize,

    request_total: AtomicU64,
    request_sent: AtomicU64,
    request_dropped: AtomicU64,
    request_timeout: AtomicU64,

    response_ok: AtomicU64,
    response_server_error: AtomicU64,
    response_dropped: AtomicU64,
}

impl KeylessPoolStats {
    pub fn add_conn_attempt(&self) {
        self.conn_attempt.fetch_add(1, Ordering::Relaxed);
    }

    pub fn conn_attempt(&self) -> u64 {
        self.conn_attempt.load(Ordering::Relaxed)
    }

    pub fn add_conn_established(&self) {
        self.conn_established.fetch_add(1, Ordering::Relaxed);
    }

    pub fn conn_established(&self) -> u64 {
        self.conn_established.load(Ordering::Relaxed)
    }

    pub fn inc_alive_connection(self: &Arc<Self>) -> KeylessAliveConnectionGuard {
        self.alive_connection.fetch_add(1, Ordering::AcqRel);
        KeylessAliveConnectionGuard(self.clone())
    }

    pub fn alive_connections(&self) -> usize {
        self.alive_connection
            .load(Ordering::Acquire)
            .try_into()
            .unwrap_or_default()
    }

    pub fn inc_ready_channel(self: &Arc<Self>) -> KeylessReadyChannelGuard {
        self.ready_channel.fetch_add(1, Ordering::AcqRel);
        KeylessReadyChannelGuard(self.clone())
    }

    pub fn ready_channels(&self) -> usize {
        self.ready_channel
            .load(Ordering::Acquire)
            .try_into()
            .unwrap_or_default()
    }

    pub(crate) fn inc_saturated_channel(self: &Arc<Self>) -> KeylessSaturatedChannelGuard {
        self.saturated_channel.fetch_add(1, Ordering::AcqRel);
        KeylessSaturatedChannelGuard(self.clone())
    }

    pub(crate) fn saturated_channels(&self) -> usize {
        self.saturated_channel
            .load(Ordering::Acquire)
            .try_into()
            .unwrap_or_default()
    }

    pub fn add_request_total(&self) {
        self.request_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_total(&self) -> u64 {
        self.request_total.load(Ordering::Relaxed)
    }

    pub fn add_request_sent(&self) {
        self.request_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_sent(&self) -> u64 {
        self.request_sent.load(Ordering::Relaxed)
    }

    pub fn add_request_dropped(&self) {
        self.request_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_dropped(&self) -> u64 {
        self.request_dropped.load(Ordering::Relaxed)
    }

    pub fn add_request_timeout(&self) {
        self.request_timeout.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_timeout(&self) -> u64 {
        self.request_timeout.load(Ordering::Relaxed)
    }

    pub fn add_response_ok(&self) {
        self.response_ok.fetch_add(1, Ordering::Relaxed);
    }

    pub fn response_ok(&self) -> u64 {
        self.response_ok.load(Ordering::Relaxed)
    }

    pub fn add_response_server_error(&self) {
        self.response_server_error.fetch_add(1, Ordering::Relaxed);
    }

    pub fn response_server_error(&self) -> u64 {
        self.response_server_error.load(Ordering::Relaxed)
    }

    pub fn add_response_dropped(&self) {
        self.response_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn response_dropped(&self) -> u64 {
        self.response_dropped.load(Ordering::Relaxed)
    }
}

pub struct KeylessAliveConnectionGuard(Arc<KeylessPoolStats>);

impl Drop for KeylessAliveConnectionGuard {
    fn drop(&mut self) {
        self.0.alive_connection.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct KeylessReadyChannelGuard(Arc<KeylessPoolStats>);

impl Drop for KeylessReadyChannelGuard {
    fn drop(&mut self) {
        self.0.ready_channel.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct KeylessSaturatedChannelGuard(Arc<KeylessPoolStats>);

impl Drop for KeylessSaturatedChannelGuard {
    fn drop(&mut self) {
        self.0.saturated_channel.fetch_sub(1, Ordering::AcqRel);
    }
}
