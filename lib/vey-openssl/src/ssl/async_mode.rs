/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;
use libc::{c_int, c_void};
use openssl::error::ErrorStack;
use openssl::ex_data::Index;
use openssl::foreign_types::{ForeignType, ForeignTypeRef};
use openssl::ssl::{self, Ssl, SslMode, SslRef};
use openssl_sys::SSL;

use super::SslIoWrapper;
use crate::async_wait::{WaitSet, read_changed_fds};
use crate::ffi::{self, OsslAsyncFd};
use crate::retry::RetryLater;

static ASYNC_WAKER_EX_INDEX: OnceLock<Index<Ssl, Arc<AtomicWaker>>> = OnceLock::new();

fn async_waker_ex_index() -> Result<Index<Ssl, Arc<AtomicWaker>>, ErrorStack> {
    if let Some(&idx) = ASYNC_WAKER_EX_INDEX.get() {
        return Ok(idx);
    }
    let idx = Ssl::new_ex_index()?;
    Ok(*ASYNC_WAKER_EX_INDEX.get_or_init(|| idx))
}

pub(crate) trait SslAsyncModeExt {
    fn is_async(&self) -> bool;
    fn waiting_for_async(&self) -> bool;
    /// Status from `SSL_get_async_status`. The C call returns 1 and writes the
    /// `ASYNC_STATUS_*` value through an out pointer; that return code is not the status.
    fn async_status(&self) -> Result<c_int, ErrorStack>;
    fn set_async_engine_waker(&mut self, waker: &Arc<AtomicWaker>) -> Result<(), ErrorStack>;
    /// Engines that do not implement the async callback report wait descriptors.
    fn get_changed_fds(&self) -> Result<(Vec<OsslAsyncFd>, Vec<OsslAsyncFd>), ErrorStack>;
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

    fn set_async_engine_waker(&mut self, waker: &Arc<AtomicWaker>) -> Result<(), ErrorStack> {
        let ex_index = async_waker_ex_index()?;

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
        if r != 1 {
            return Err(ErrorStack::get());
        }

        // Keep an Arc clone alive inside SSL ex_data so the callback argument
        // remains valid for the entire lifetime of the SSL object even if the
        // poller is dropped or replaced.
        self.set_ex_data(ex_index, Arc::clone(waker));
        Ok(())
    }

    fn get_changed_fds(&self) -> Result<(Vec<OsslAsyncFd>, Vec<OsslAsyncFd>), ErrorStack> {
        let ssl = self.as_ptr();
        read_changed_fds(|add, add_count, del, del_count| unsafe {
            ffi::SSL_get_changed_async_fds(ssl, add, add_count, del, del_count)
        })
    }
}

pub(crate) struct AsyncEnginePoller {
    waits: WaitSet,
    atomic_waker: Arc<AtomicWaker>,
    retry: RetryLater,
}

impl AsyncEnginePoller {
    pub(crate) fn new(ssl: &mut SslRef) -> Result<Option<Self>, ErrorStack> {
        if !ssl.is_async() {
            return Ok(None);
        }

        let atomic_waker = Arc::new(AtomicWaker::new());
        ssl.set_async_engine_waker(&atomic_waker)?;

        Ok(Some(AsyncEnginePoller {
            waits: WaitSet::new(),
            atomic_waker,
            retry: RetryLater::default(),
        }))
    }

    pub(crate) fn set_cx(&self, cx: &mut Context<'_>) {
        self.atomic_waker.register(cx.waker());
    }

    fn poll_ready_by_waits(&mut self, ssl: &SslRef, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let (add, del) = ssl.get_changed_fds().map_err(io::Error::other)?;
        for fd in del {
            self.waits.untrack(fd);
        }
        for fd in add {
            self.waits.track(fd)?;
        }

        self.waits.poll_ready(cx)
    }

    pub(crate) fn poll_retry_later(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.retry.poll(cx)
    }

    pub(crate) fn poll_ready(
        &mut self,
        ssl: &SslRef,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let status = match ssl.async_status() {
            Ok(status) => status,
            Err(e) => return Poll::Ready(Err(io::Error::other(e))),
        };
        match status {
            ffi::ASYNC_STATUS_UNSUPPORTED => self.poll_ready_by_waits(ssl, cx),
            ffi::ASYNC_STATUS_ERR => Poll::Ready(Err(io::Error::other(ErrorStack::get()))),
            ffi::ASYNC_STATUS_OK => {
                // submitted, wait for the callback
                Poll::Pending
            }
            ffi::ASYNC_STATUS_EAGAIN => match self.poll_retry_later(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(()) => Poll::Ready(Ok(())),
            },
            r => Poll::Ready(Err(io::Error::other(format!(
                "SSL_get_async_status returned {r}"
            )))),
        }
    }
}

extern "C" fn async_engine_wake(_ssl: *mut SSL, arg: *mut c_void) -> c_int {
    if let Some(waker) = unsafe { arg.cast::<AtomicWaker>().as_ref() } {
        waker.wake();
    }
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

    #[test]
    fn ssl_ex_data_keeps_async_waker_alive_after_poller_drop() {
        let ctx = SslContext::builder(SslMethod::tls_server())
            .unwrap()
            .build();
        let mut ssl = Ssl::new(&ctx).unwrap();
        ssl.set_mode(SslMode::ASYNC);

        let poller = AsyncEnginePoller::new(&mut ssl).unwrap().unwrap();
        let weak = Arc::downgrade(&poller.atomic_waker);
        drop(poller);

        // The SSL ex_data must still retain an Arc clone until `ssl` is dropped.
        assert!(weak.upgrade().is_some());
        drop(ssl);
        assert!(weak.upgrade().is_none());
    }
}
