/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::ptr;

use atomic_waker::AtomicWaker;
use libc::{c_int, c_void};
use openssl::error::ErrorStack;
use openssl::foreign_types::{ForeignType, ForeignTypeRef};
use openssl::ssl::{self, Ssl, SslMode, SslRef};
use openssl_sys::SSL;
#[cfg(unix)]
use tokio::io::Interest;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;

use super::SslIoWrapper;
use crate::ffi;
#[cfg(unix)]
use crate::poll_fd::poll_readable;
use crate::retry::RetryLater;

pub trait SslAsyncModeExt {
    fn is_async(&self) -> bool;
    fn waiting_for_async(&self) -> bool;
    /// Status from `SSL_get_async_status`. The C call returns 1 and writes the
    /// `ASYNC_STATUS_*` value through an out pointer; that return code is not the status.
    fn async_status(&self) -> Result<c_int, ErrorStack>;
    fn set_async_engine_waker(&self, waker: &Arc<AtomicWaker>) -> Result<(), ErrorStack>;
    /// Unix engines that do not implement the async callback report wait fds.
    #[cfg(unix)]
    fn get_changed_fds(&self) -> Result<(Vec<RawFd>, Vec<RawFd>), ErrorStack>;
}

impl SslAsyncModeExt for SslRef {
    fn is_async(&self) -> bool {
        (self.mode() & SslMode::ASYNC) == SslMode::ASYNC
    }

    fn waiting_for_async(&self) -> bool {
        unsafe { ffi::SSL_waiting_for_async(self.as_ptr()) == 1 }
    }

    fn async_status(&self) -> Result<c_int, ErrorStack> {
        let mut status = 0;
        let rc = unsafe { ffi::SSL_get_async_status(self.as_ptr(), &mut status) };
        if rc == 1 {
            Ok(status)
        } else {
            Err(ErrorStack::get())
        }
    }

    fn set_async_engine_waker(&self, waker: &Arc<AtomicWaker>) -> Result<(), ErrorStack> {
        let r = unsafe { ffi::SSL_set_async_callback(self.as_ptr(), Some(async_engine_wake)) };
        if r != 1 {
            return Err(ErrorStack::get());
        }

        let r = unsafe {
            ffi::SSL_set_async_callback_arg(
                self.as_ptr(),
                Arc::as_ptr(waker).cast::<c_void>().cast_mut(),
            )
        };
        (r == 1).ok_or_else(ErrorStack::get)
    }

    #[cfg(unix)]
    fn get_changed_fds(&self) -> Result<(Vec<RawFd>, Vec<RawFd>), ErrorStack> {
        let mut add_fd_count = 0usize;
        let mut del_fd_count = 0usize;
        let r = unsafe {
            ffi::SSL_get_changed_async_fds(
                self.as_ptr(),
                ptr::null_mut(),
                &mut add_fd_count,
                ptr::null_mut(),
                &mut del_fd_count,
            )
        };
        if r != 1 {
            return Err(ErrorStack::get());
        }

        let mut add_fds: Vec<c_int> = vec![0; add_fd_count];
        let mut del_fds: Vec<c_int> = vec![0; del_fd_count];
        let r = unsafe {
            ffi::SSL_get_changed_async_fds(
                self.as_ptr(),
                add_fds.as_mut_ptr(),
                &mut add_fd_count,
                del_fds.as_mut_ptr(),
                &mut del_fd_count,
            )
        };
        if r != 1 {
            return Err(ErrorStack::get());
        }

        Ok((add_fds.into_iter().collect(), del_fds.into_iter().collect()))
    }
}

pub(crate) struct AsyncEnginePoller {
    #[cfg(unix)]
    tracked_fds: Vec<AsyncFd<RawFd>>,
    atomic_waker: Arc<AtomicWaker>,
    poll_pending: bool,
    retry: RetryLater,
}

impl AsyncEnginePoller {
    pub(crate) fn new(ssl: &SslRef) -> Result<Option<Self>, ErrorStack> {
        if !ssl.is_async() {
            return Ok(None);
        }

        let atomic_waker = Arc::new(AtomicWaker::new());
        ssl.set_async_engine_waker(&atomic_waker)?;

        Ok(Some(AsyncEnginePoller {
            #[cfg(unix)]
            tracked_fds: Vec::with_capacity(1),
            atomic_waker,
            poll_pending: false,
            retry: RetryLater::default(),
        }))
    }

    pub(crate) fn is_poll_pending(&self) -> bool {
        self.poll_pending
    }

    pub(crate) fn set_cx(&self, cx: &mut Context<'_>) {
        self.atomic_waker.register(cx.waker());
    }

    #[cfg(unix)]
    fn poll_ready_by_fds(&mut self, ssl: &SslRef, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let (add, del) = ssl.get_changed_fds().map_err(io::Error::other)?;
        for fd in add {
            // SAFETY: OpenSSL just reported `fd` via SSL_get_changed_async_fds.
            // It stays open until the matching delete drops this `AsyncFd`, and
            // `RawFd::as_raw_fd` returns that same value.
            let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
            self.tracked_fds.push(async_fd);
        }
        for fd in del {
            self.tracked_fds.retain(|v| fd.ne(v.get_ref()));
        }

        match poll_readable(&mut self.tracked_fds, cx) {
            Poll::Ready(result) => return Poll::Ready(result),
            Poll::Pending => {}
        }

        self.poll_pending = true;
        Poll::Pending
    }

    pub(crate) fn poll_retry_later(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.retry.poll(cx)
    }

    pub(crate) fn poll_ready(
        &mut self,
        ssl: &SslRef,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_pending = false;

        let status = match ssl.async_status() {
            Ok(status) => status,
            Err(e) => return Poll::Ready(Err(io::Error::other(e))),
        };
        match status {
            #[cfg(unix)]
            ffi::ASYNC_STATUS_UNSUPPORTED => self.poll_ready_by_fds(ssl, cx),
            #[cfg(not(unix))]
            ffi::ASYNC_STATUS_UNSUPPORTED => Poll::Ready(Err(io::Error::other(
                "OpenSSL async fd wait is only supported on unix",
            ))),
            ffi::ASYNC_STATUS_ERR => Poll::Ready(Err(io::Error::other(ErrorStack::get()))),
            ffi::ASYNC_STATUS_OK => {
                // submitted, wait for the callback
                self.poll_pending = true;
                Poll::Pending
            }
            ffi::ASYNC_STATUS_EAGAIN => match self.poll_retry_later(cx) {
                Poll::Pending => {
                    self.poll_pending = true;
                    Poll::Pending
                }
                Poll::Ready(()) => Poll::Ready(Ok(())),
            },
            r => Poll::Ready(Err(io::Error::other(format!(
                "SSL_get_async_status returned {r}"
            )))),
        }
    }
}

extern "C" fn async_engine_wake(_ssl: *mut SSL, arg: *mut c_void) -> c_int {
    let waker = unsafe { arg.cast::<AtomicWaker>().as_ref().unwrap() };
    waker.wake();
    0
}

pub(crate) struct NullIo;

impl io::Read for NullIo {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

impl io::Write for NullIo {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Detach an `Ssl` with an in-flight hardware `ASYNC_JOB` from `inner` by
/// swapping its BIO to `NullIo` so the underlying stream `S` can be dropped
/// immediately without requiring `S: 'static`, while the `SSL` object stays alive
/// on its pinned worker thread until the hardware job finishes.
pub(crate) fn detach_ssl_for_drain<S>(
    inner: &mut Option<ssl::SslStream<SslIoWrapper<S>>>,
) -> Option<ssl::SslStream<NullIo>> {
    let stream = inner.take()?;
    let ssl_ptr = stream.ssl().as_ptr();
    if unsafe { ffi::SSL_up_ref(ssl_ptr) } != 1 {
        return None;
    }
    let owned_ssl = unsafe { Ssl::from_ptr(ssl_ptr) };
    let drain_stream = ssl::SslStream::new(owned_ssl, NullIo).ok()?;
    // `SslStream::new` called `SSL_set_bio`, freeing the old BIO holding
    // `SslIoWrapper<S>`. Dropping `stream` now decrements the SSL refcount
    // back to 1 and frees the old `BioMethod`.
    drop(stream);
    Some(drain_stream)
}

#[cfg(test)]
mod tests {
    use openssl::ssl::{Ssl, SslContext, SslMethod};

    use super::*;

    #[test]
    fn async_status_without_a_job_is_an_error() {
        let ctx = SslContext::builder(SslMethod::tls_server())
            .unwrap()
            .build();
        let ssl = Ssl::new(&ctx).unwrap();
        // No ASYNC_WAIT_CTX yet, so the C function returns 0. That code is not
        // ASYNC_STATUS_UNSUPPORTED.
        assert!(ssl.async_status().is_err());
    }
}
