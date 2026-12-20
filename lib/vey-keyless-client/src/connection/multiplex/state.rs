/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::mem;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rustc_hash::FxHashMap;
use tokio::sync::{OwnedSemaphorePermit, oneshot};

use vey_keyless_protocol::KeylessResponse;

use crate::error::KeylessClientError;

pub(super) struct PendingRequest {
    rsp_sender: oneshot::Sender<Result<KeylessResponse, KeylessClientError>>,
    _permit: Option<OwnedSemaphorePermit>,
}

impl PendingRequest {
    fn new(
        rsp_sender: oneshot::Sender<Result<KeylessResponse, KeylessClientError>>,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Self {
        PendingRequest {
            rsp_sender,
            _permit: permit,
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.rsp_sender.is_closed()
    }

    pub(super) fn send_response(self, rsp: KeylessResponse) -> bool {
        self.rsp_sender.send(Ok(rsp)).is_ok()
    }

    pub(super) fn send_error(self, err: KeylessClientError) {
        let _ = self.rsp_sender.send(Err(err));
    }
}

#[derive(Default)]
struct StreamState {
    cur_cache: FxHashMap<u32, PendingRequest>,
    old_cache: FxHashMap<u32, PendingRequest>,
}

#[derive(Default)]
pub(super) struct StreamSharedState {
    inner: Mutex<StreamState>,
    shutting_down: AtomicBool,
}

impl StreamSharedState {
    pub(super) fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }
    pub(super) fn add_request(
        &self,
        id: u32,
        rsp_sender: oneshot::Sender<Result<KeylessResponse, KeylessClientError>>,
        permit: Option<OwnedSemaphorePermit>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .cur_cache
            .insert(id, PendingRequest::new(rsp_sender, permit));
    }

    pub(super) fn fetch_request(&self, id: u32) -> Option<PendingRequest> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .cur_cache
            .remove(&id)
            .or_else(|| inner.old_cache.remove(&id))
    }

    pub(super) fn has_pending(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        !(inner.cur_cache.is_empty() && inner.old_cache.is_empty())
    }

    pub(super) fn drain<F>(&self, mut handle: F)
    where
        F: FnMut(u32, PendingRequest),
    {
        let (cur, old) = {
            let mut inner = self.inner.lock().unwrap();
            (
                mem::take(&mut inner.cur_cache),
                mem::take(&mut inner.old_cache),
            )
        };
        cur.into_iter().for_each(|(id, v)| handle(id, v));
        old.into_iter().for_each(|(id, v)| handle(id, v));
    }

    pub(super) fn rotate_timeout<F>(&self, mut handle: F)
    where
        F: FnMut(u32, PendingRequest),
    {
        let old = {
            let mut inner = self.inner.lock().unwrap();
            let cur = mem::take(&mut inner.cur_cache);
            mem::replace(&mut inner.old_cache, cur)
        };
        old.into_iter().for_each(|(id, v)| handle(id, v));
    }

    pub(super) fn prune_closed(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.cur_cache.retain(|_, pending| !pending.is_closed());
        inner.old_cache.retain(|_, pending| !pending.is_closed());
    }
}
