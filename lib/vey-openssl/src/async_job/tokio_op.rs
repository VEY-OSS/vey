/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::time::Duration;

use openssl::error::ErrorStack;

use super::{OpensslAsyncTask, SyncOperation};
use crate::async_pool::AsyncWorkerHandle;

/// Tokio-backed OpenSSL async operation.
///
/// Completion uses the async callback on every platform. Engines that leave
/// `ASYNC_STATUS_UNSUPPORTED` are waited on by the task: a file descriptor on
/// Unix, a `HANDLE` on Windows.
///
/// On a `current_thread` runtime this runs inline with zero thread dispatch
/// overhead. Under a multi-threaded runtime it automatically pins the
/// `ASYNC_JOB` to a worker thread from the internal async-job pool.
pub struct TokioAsyncOperation<T> {
    sync_op: T,
}

impl<T> TokioAsyncOperation<T>
where
    T: SyncOperation + Send,
    T::Output: Send,
{
    /// Build an [`OpensslAsyncTask`] on the current Tokio runtime.
    ///
    /// `timeout` is enforced inside the task: after it elapses the future returns
    /// [`OpensslAsyncOutput::TimedOut`](super::OpensslAsyncOutput::TimedOut) with
    /// an optional cleanup handle to drain any in-flight `ASYNC_JOB`.
    /// Do not wrap the returned future in `tokio::time::timeout`.
    pub fn build_async_task(
        sync_op: T,
        timeout: Duration,
    ) -> Result<OpensslAsyncTask<TokioAsyncOperation<T>>, ErrorStack> {
        let async_op = TokioAsyncOperation { sync_op };
        let async_worker = AsyncWorkerHandle::for_current_runtime();
        OpensslAsyncTask::new(async_op, timeout, async_worker)
    }
}

impl<T: SyncOperation> SyncOperation for TokioAsyncOperation<T> {
    type Output = T::Output;

    fn run(&mut self) -> anyhow::Result<T::Output> {
        self.sync_op.run()
    }
}
