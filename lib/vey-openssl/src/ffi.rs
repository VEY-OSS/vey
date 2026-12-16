/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

#![allow(unused)]

use libc::{c_int, c_void};
use openssl_sys::{SSL, SSL_CTX};

pub const ASYNC_ERR: c_int = 0;
pub const ASYNC_NO_JOBS: c_int = 1;
pub const ASYNC_PAUSE: c_int = 2;
pub const ASYNC_FINISH: c_int = 3;

pub const ASYNC_STATUS_UNSUPPORTED: c_int = 0;
pub const ASYNC_STATUS_ERR: c_int = 1;
pub const ASYNC_STATUS_OK: c_int = 2;
pub const ASYNC_STATUS_EAGAIN: c_int = 3;

#[allow(non_camel_case_types)]
pub enum ASYNC_JOB {}

#[allow(non_camel_case_types)]
pub enum ASYNC_WAIT_CTX {}

#[allow(non_camel_case_types)]
pub type ASYNC_callback_fn = Option<unsafe extern "C" fn(arg: *mut c_void) -> c_int>;

#[allow(non_camel_case_types)]
pub type SSL_async_callback_fn =
    Option<unsafe extern "C" fn(s: *mut SSL, arg: *mut c_void) -> c_int>;

/// `OSSL_ASYNC_FD`. Unix is a file descriptor. Windows is a Win32 `HANDLE`.
#[cfg(unix)]
pub type OsslAsyncFd = c_int;
#[cfg(windows)]
pub type OsslAsyncFd = windows_sys::Win32::Foundation::HANDLE;

unsafe extern "C" {
    pub fn ASYNC_is_capable() -> c_int;
    pub fn ASYNC_init_thread(max_size: usize, init_size: usize) -> c_int;
    pub fn ASYNC_cleanup_thread();

    pub fn ASYNC_start_job(
        job: *mut *mut ASYNC_JOB,
        ctx: *mut ASYNC_WAIT_CTX,
        ret: *mut c_int,
        func: Option<unsafe extern "C" fn(arg1: *mut c_void) -> c_int>,
        args: *mut c_void,
        size: usize,
    ) -> c_int;
    pub fn ASYNC_pause_job() -> c_int;
    pub fn ASYNC_get_current_job() -> *mut ASYNC_JOB;
    pub fn ASYNC_get_wait_ctx(job: *mut ASYNC_JOB) -> *mut ASYNC_WAIT_CTX;
    pub fn ASYNC_block_pause();
    pub fn ASYNC_unblock_pause();

    pub fn ASYNC_WAIT_CTX_new() -> *mut ASYNC_WAIT_CTX;
    pub fn ASYNC_WAIT_CTX_free(ctx: *mut ASYNC_WAIT_CTX);
    pub fn ASYNC_WAIT_CTX_set_wait_fd(
        ctx: *mut ASYNC_WAIT_CTX,
        key: *const c_void,
        fd: OsslAsyncFd,
        custom_data: *mut c_void,
        cleanup: Option<
            unsafe extern "C" fn(
                arg1: *mut ASYNC_WAIT_CTX,
                arg2: *const c_void,
                arg3: OsslAsyncFd,
                arg4: *mut c_void,
            ),
        >,
    ) -> c_int;
    pub fn ASYNC_WAIT_CTX_get_fd(
        ctx: *mut ASYNC_WAIT_CTX,
        key: *const c_void,
        fd: *mut OsslAsyncFd,
        custom_data: *mut *mut c_void,
    ) -> c_int;
    pub fn ASYNC_WAIT_CTX_get_all_fds(
        ctx: *mut ASYNC_WAIT_CTX,
        fd: *mut OsslAsyncFd,
        numfds: *mut usize,
    ) -> c_int;
    pub fn ASYNC_WAIT_CTX_get_changed_fds(
        ctx: *mut ASYNC_WAIT_CTX,
        addfd: *mut OsslAsyncFd,
        numaddfds: *mut usize,
        delfd: *mut OsslAsyncFd,
        numdelfds: *mut usize,
    ) -> c_int;
    pub fn ASYNC_WAIT_CTX_clear_fd(ctx: *mut ASYNC_WAIT_CTX, key: *const c_void) -> c_int;
    pub fn ASYNC_WAIT_CTX_get_callback(
        ctx: *mut ASYNC_WAIT_CTX,
        callback: *mut ASYNC_callback_fn,
        callback_arg: *mut *mut c_void,
    ) -> c_int;
    pub fn ASYNC_WAIT_CTX_set_callback(
        ctx: *mut ASYNC_WAIT_CTX,
        callback: ASYNC_callback_fn,
        callback_arg: *mut c_void,
    ) -> c_int;
    pub fn ASYNC_WAIT_CTX_set_status(ctx: *mut ASYNC_WAIT_CTX, status: c_int) -> c_int;
    pub fn ASYNC_WAIT_CTX_get_status(ctx: *mut ASYNC_WAIT_CTX) -> c_int;

    pub fn SSL_waiting_for_async(s: *mut SSL) -> c_int;
    pub fn SSL_up_ref(s: *mut SSL) -> c_int;
    pub fn SSL_get_all_async_fds(s: *mut SSL, fd: *mut OsslAsyncFd, numfds: *mut usize) -> c_int;
    pub fn SSL_get_changed_async_fds(
        s: *mut SSL,
        addfd: *mut OsslAsyncFd,
        numaddfds: *mut usize,
        delfd: *mut OsslAsyncFd,
        numdelfds: *mut usize,
    ) -> c_int;
    pub fn SSL_CTX_set_async_callback(ctx: *mut SSL_CTX, callback: SSL_async_callback_fn) -> c_int;
    pub fn SSL_CTX_set_async_callback_arg(ctx: *mut SSL_CTX, arg: *mut c_void) -> c_int;
    pub fn SSL_set_async_callback(s: *mut SSL, callback: SSL_async_callback_fn) -> c_int;
    pub fn SSL_set_async_callback_arg(s: *mut SSL, arg: *mut c_void) -> c_int;
    // Writes an ASYNC_STATUS_* value to `status` and returns 1.
    // The return value itself is not the status.
    pub fn SSL_get_async_status(s: *mut SSL, status: *mut c_int) -> c_int;
}
