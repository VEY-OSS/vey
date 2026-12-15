/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::cell::Cell;

use openssl::error::ErrorStack;

use crate::ffi;

const ENV_ASYNC_JOB_INIT_SIZE: &str = "OPENSSL_ASYNC_JOB_INIT_SIZE";
const ENV_ASYNC_JOB_MAX_SIZE: &str = "OPENSSL_ASYNC_JOB_MAX_SIZE";

thread_local! {
    static THREAD_READY: Cell<bool> = const { Cell::new(false) };
}

mod wait_ctx;
pub use wait_ctx::AsyncWaitCtx;

mod task;
pub use task::{
    AsyncOperation, OpensslAsyncCleanup, OpensslAsyncOutput, OpensslAsyncTask,
    OpensslAsyncTaskError, SyncOperation,
};

mod tokio_op;
pub use tokio_op::TokioAsyncOperation;

pub fn async_is_capable() -> bool {
    let capable = unsafe { ffi::ASYNC_is_capable() };
    capable == 1
}

pub fn async_thread_init(max_size: usize, init_size: usize) -> Result<(), ErrorStack> {
    let r = unsafe { ffi::ASYNC_init_thread(max_size, init_size) };
    (r == 1).ok_or_else(ErrorStack::get)
}

/// Initialize this thread's OpenSSL async-job pool from
/// `OPENSSL_ASYNC_JOB_MAX_SIZE` and `OPENSSL_ASYNC_JOB_INIT_SIZE`.
///
/// Missing or invalid values are `0`. A second call on the same thread does nothing.
pub fn async_thread_init_from_env() -> Result<(), ErrorStack> {
    if THREAD_READY.with(Cell::get) {
        return Ok(());
    }
    async_thread_init(
        env_usize(ENV_ASYNC_JOB_MAX_SIZE),
        env_usize(ENV_ASYNC_JOB_INIT_SIZE),
    )?;
    THREAD_READY.with(|ready| ready.set(true));
    Ok(())
}

pub fn async_thread_cleanup() {
    unsafe { ffi::ASYNC_cleanup_thread() }
    THREAD_READY.with(|ready| ready.set(false));
}

fn env_usize(name: &str) -> usize {
    match std::env::var(name) {
        Ok(value) => match value.parse() {
            Ok(size) => size,
            Err(_) => {
                log::warn!("invalid {name} value {value:?}, using 0");
                0
            }
        },
        Err(std::env::VarError::NotUnicode(value)) => {
            log::warn!("invalid {name} value {value:?}, using 0");
            0
        }
        Err(std::env::VarError::NotPresent) => 0,
    }
}
