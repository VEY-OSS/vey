/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::os::fd::RawFd;
use std::task::{Context, Poll};
use std::time::Duration;

use openssl::error::ErrorStack;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
#[cfg(not(ossl300))]
use tokio::runtime::{Handle, RuntimeFlavor};

use super::{AsyncOperation, OpensslAsyncTask, SyncOperation};
#[cfg(ossl300)]
use crate::async_pool::AsyncWorkerHandle;
use crate::poll_fd::poll_readable;

/// Tokio-backed OpenSSL async operation (FD wait via [`AsyncFd`]).
///
/// On a `current_thread` runtime this runs inline with zero thread dispatch
/// overhead. On OpenSSL 3+ under a multi-threaded runtime it automatically pins
/// the `ASYNC_JOB` to a worker thread from the internal async-job pool.
pub struct TokioAsyncOperation<T> {
    sync_op: T,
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
        #[cfg(not(ossl300))]
        assert_eq!(
            Handle::current().runtime_flavor(),
            RuntimeFlavor::CurrentThread,
            "OpensslAsyncTask requires a current_thread Tokio runtime on OpenSSL < 3.0"
        );

        let async_op = TokioAsyncOperation {
            sync_op,
            tracked_fds: Vec::with_capacity(1),
        };
        #[cfg(ossl300)]
        {
            let async_worker = AsyncWorkerHandle::for_current_runtime();
            OpensslAsyncTask::new(async_op, timeout, async_worker)
        }
        #[cfg(not(ossl300))]
        {
            OpensslAsyncTask::new(async_op, timeout)
        }
    }
}

impl<T: SyncOperation> SyncOperation for TokioAsyncOperation<T> {
    type Output = T::Output;

    fn run(&mut self) -> anyhow::Result<T::Output> {
        self.sync_op.run()
    }
}

impl<T: SyncOperation> AsyncOperation for TokioAsyncOperation<T> {
    fn track_raw_fd(&mut self, fd: RawFd) -> io::Result<()> {
        // SAFETY: OpenSSL just reported `fd` as an added async wait descriptor.
        // It stays open until `untrack_raw_fd` drops this `AsyncFd`, and
        // `RawFd::as_raw_fd` returns that same value.
        let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        self.tracked_fds.push(async_fd);
        Ok(())
    }

    fn untrack_raw_fd(&mut self, fd: RawFd) {
        self.tracked_fds.retain(|v| fd.ne(v.get_ref()));
    }

    fn poll_ready_fds(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        poll_readable(&mut self.tracked_fds, cx)
    }
}
