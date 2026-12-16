/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use atomic_waker::AtomicWaker;
use libc::{c_int, c_void};
use openssl::error::ErrorStack;
use openssl::foreign_types::foreign_type;

use crate::async_wait::read_changed_fds;
use crate::ffi;
use crate::ffi::OsslAsyncFd;

foreign_type! {
    type CType = ffi::ASYNC_WAIT_CTX;
    fn drop = ffi::ASYNC_WAIT_CTX_free;

    pub struct AsyncWaitCtx;
    pub struct AsyncWaitCtxRef;
}

impl AsyncWaitCtx {
    pub(super) fn new() -> Result<Self, ErrorStack> {
        let wait_ctx = unsafe { ffi::ASYNC_WAIT_CTX_new() };
        if wait_ctx.is_null() {
            Err(ErrorStack::get())
        } else {
            Ok(AsyncWaitCtx(wait_ctx))
        }
    }

    pub(crate) fn get_changed_fds(
        &self,
    ) -> Result<(Vec<OsslAsyncFd>, Vec<OsslAsyncFd>), ErrorStack> {
        let ctx = self.0;
        read_changed_fds(|add, add_count, del, del_count| unsafe {
            ffi::ASYNC_WAIT_CTX_get_changed_fds(ctx, add, add_count, del, del_count)
        })
    }

    pub(crate) fn set_callback(&self, waker: &Arc<AtomicWaker>) -> Result<(), ErrorStack> {
        let r = unsafe {
            ffi::ASYNC_WAIT_CTX_set_callback(
                self.0,
                Some(wake),
                Arc::as_ptr(waker).cast::<c_void>().cast_mut(),
            )
        };
        (r == 1).ok_or_else(ErrorStack::get)
    }

    pub(crate) fn get_callback_status(&self) -> c_int {
        unsafe { ffi::ASYNC_WAIT_CTX_get_status(self.0) }
    }
}

extern "C" fn wake(arg: *mut c_void) -> c_int {
    let waker = unsafe { arg.cast::<AtomicWaker>().as_ref().unwrap() };
    waker.wake();
    0
}
