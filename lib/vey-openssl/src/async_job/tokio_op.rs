/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::time::Duration;

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::task::{Context, Poll};

use openssl::error::ErrorStack;
#[cfg(unix)]
use tokio::io::Interest;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;

use super::{AsyncOperation, OpensslAsyncTask, SyncOperation};
use crate::async_pool::AsyncWorkerHandle;
#[cfg(unix)]
use crate::poll_fd::poll_readable;

/// Tokio-backed OpenSSL async operation.
///
/// Completion uses the async callback on every platform. Unix engines that
/// leave `ASYNC_STATUS_UNSUPPORTED` are waited on with [`AsyncFd`].
///
/// On a `current_thread` runtime this runs inline with zero thread dispatch
/// overhead. Under a multi-threaded runtime it automatically pins the
/// `ASYNC_JOB` to a worker thread from the internal async-job pool.
pub struct TokioAsyncOperation<T> {
    sync_op: T,
    #[cfg(unix)]
    tracked_fds: Vec<AsyncFd<RawFd>>,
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
        let async_op = TokioAsyncOperation {
            sync_op,
            #[cfg(unix)]
            tracked_fds: Vec::with_capacity(1),
        };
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

impl<T: SyncOperation> AsyncOperation for TokioAsyncOperation<T> {
    #[cfg(unix)]
    fn track_raw_fd(&mut self, fd: RawFd) -> io::Result<()> {
        // SAFETY: OpenSSL just reported `fd` as an added async wait descriptor.
        // It stays open until `untrack_raw_fd` drops this `AsyncFd`, and
        // `RawFd::as_raw_fd` returns that same value.
        let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        self.tracked_fds.push(async_fd);
        Ok(())
    }

    #[cfg(unix)]
    fn untrack_raw_fd(&mut self, fd: RawFd) {
        self.tracked_fds.retain(|v| fd.ne(v.get_ref()));
    }

    #[cfg(unix)]
    fn poll_ready_fds(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        poll_readable(&mut self.tracked_fds, cx)
    }
}
