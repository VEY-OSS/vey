/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
#[cfg(async_engine)]
use std::task::ready;
use std::task::{Context, Poll};

use openssl::ssl::{self, ErrorCode, SslRef};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(async_engine)]
use super::{AsyncEnginePoller, NullIo, SslAsyncModeExt};
use super::{ConvertSslError, SslErrorAction, SslIoWrapper};
#[cfg(async_engine)]
use crate::async_pool::AsyncWorkerHandle;

#[cfg(async_engine)]
#[derive(Clone, Copy)]
enum PendingOp {
    Read,
    Peek,
    Write,
    Shutdown,
}

#[cfg(async_engine)]
struct AssertSend<T>(T);

// SAFETY: `AssertSend` is only created when `SslStream::async_worker` is `Some(_)`,
// which can only be constructed via `SslStream::with_async_engine` where `S: Send`
// is statically enforced. `AsyncWorkerHandle::run` blocks the calling thread until
// the closure returns, so any borrowed references remain valid for the whole call.
#[cfg(async_engine)]
unsafe impl<T> Send for AssertSend<T> {}

pub struct SslStream<S> {
    inner: Option<ssl::SslStream<SslIoWrapper<S>>>,
    #[cfg(async_engine)]
    async_engine: Option<AsyncEnginePoller>,
    #[cfg(async_engine)]
    async_worker: Option<AsyncWorkerHandle>,
    #[cfg(async_engine)]
    pending_op: Option<PendingOp>,
}

#[cfg(async_engine)]
impl<S> Drop for SslStream<S> {
    fn drop(&mut self) {
        let Some(worker) = self.async_worker.clone() else {
            return;
        };
        let waiting = self
            .inner
            .as_ref()
            .is_some_and(|inner| inner.ssl().waiting_for_async());
        if !waiting {
            return;
        }
        let inner = AssertSend(&mut self.inner);
        let Some(drain_stream) = worker.run(move || {
            let inner = inner;
            super::async_mode::detach_ssl_for_drain(inner.0)
        }) else {
            return;
        };
        if let Some(async_engine) = self.async_engine.take() {
            let op = self.pending_op.unwrap_or(PendingOp::Read);
            worker.spawn_drain(drain_stream_job(drain_stream, async_engine, op));
        }
    }
}

impl<S> SslStream<S> {
    #[cfg_attr(async_engine, allow(dead_code))]
    pub(crate) fn new(inner: ssl::SslStream<SslIoWrapper<S>>) -> Self {
        SslStream {
            inner: Some(inner),
            #[cfg(async_engine)]
            async_engine: None,
            #[cfg(async_engine)]
            async_worker: None,
            #[cfg(async_engine)]
            pending_op: None,
        }
    }

    #[cfg(async_engine)]
    pub(crate) fn with_async_engine(
        inner: ssl::SslStream<SslIoWrapper<S>>,
        async_engine: Option<AsyncEnginePoller>,
        async_worker: Option<AsyncWorkerHandle>,
    ) -> Self
    where
        S: Send,
    {
        SslStream {
            inner: Some(inner),
            async_engine,
            async_worker,
            pending_op: None,
        }
    }

    #[inline]
    pub fn ssl(&self) -> &SslRef {
        self.inner.as_ref().unwrap().ssl()
    }

    #[inline]
    pub fn ssl_mut(&mut self) -> &mut SslRef {
        self.inner.as_mut().unwrap().ssl_mut()
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut S {
        self.inner.as_mut().unwrap().get_mut().get_mut()
    }

    fn set_cx(&mut self, cx: &mut Context<'_>) {
        self.inner.as_mut().unwrap().get_mut().set_cx(cx);
        #[cfg(async_engine)]
        if let Some(async_engine) = &self.async_engine {
            async_engine.set_cx(cx);
            if self.async_worker.is_none()
                && let Err(e) = crate::async_job::async_thread_init_from_env()
            {
                log::warn!("failed to init openssl async jobs: {e}");
            }
        }
    }

    #[cfg(async_engine)]
    fn poll_async_engine(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(async_engine) = &mut self.async_engine {
            async_engine.poll_ready(self.inner.as_ref().unwrap().ssl(), cx)
        } else {
            Poll::Ready(Err(io::Error::other("async engine poller is not set")))
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> SslStream<S> {
    fn poll_read_unpin(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.set_cx(cx);

        loop {
            let unfilled = unsafe { buf.unfilled_mut() };
            let res = {
                #[cfg(async_engine)]
                if let Some(worker) = &self.async_worker {
                    let inner = AssertSend(self.inner.as_mut().unwrap());
                    let unfilled = AssertSend(unfilled);
                    worker.run(move || {
                        let inner = inner;
                        let unfilled = unfilled;
                        inner.0.ssl_read_uninit(unfilled.0)
                    })
                } else {
                    self.inner.as_mut().unwrap().ssl_read_uninit(unfilled)
                }
                #[cfg(not(async_engine))]
                {
                    self.inner.as_mut().unwrap().ssl_read_uninit(unfilled)
                }
            };
            match res {
                Ok(n) => {
                    #[cfg(async_engine)]
                    {
                        self.pending_op = None;
                    }
                    unsafe { buf.assume_init(n) };
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) => match e.code() {
                    ErrorCode::ZERO_RETURN => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Ready(Ok(()));
                    }
                    ErrorCode::WANT_READ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        if e.io_error().is_none() {
                            continue;
                        } else {
                            return Poll::Pending;
                        }
                    }
                    ErrorCode::WANT_WRITE => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Pending;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC => {
                        self.pending_op = Some(PendingOp::Read);
                        ready!(self.poll_async_engine(cx))?;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC_JOB => {
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_retry_later(cx));
                            continue;
                        }
                        return Poll::Pending;
                    }
                    _ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Ready(Err(e
                            .into_io_error()
                            .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Read))));
                    }
                },
            }
        }
    }

    pub fn poll_peek(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<usize>> {
        self.set_cx(cx);

        loop {
            let unfilled = unsafe { buf.unfilled_mut() };
            let res = {
                #[cfg(async_engine)]
                if let Some(worker) = &self.async_worker {
                    let inner = AssertSend(self.inner.as_mut().unwrap());
                    let unfilled = AssertSend(unfilled);
                    worker.run(move || {
                        let inner = inner;
                        let unfilled = unfilled;
                        inner.0.ssl_peek_uninit(unfilled.0)
                    })
                } else {
                    self.inner.as_mut().unwrap().ssl_peek_uninit(unfilled)
                }
                #[cfg(not(async_engine))]
                {
                    self.inner.as_mut().unwrap().ssl_peek_uninit(unfilled)
                }
            };
            match res {
                Ok(n) => {
                    #[cfg(async_engine)]
                    {
                        self.pending_op = None;
                    }
                    unsafe { buf.assume_init(n) };
                    buf.advance(n);
                    return Poll::Ready(Ok(n));
                }
                Err(e) => match e.code() {
                    ErrorCode::ZERO_RETURN => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Ready(Ok(0));
                    }
                    ErrorCode::WANT_READ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        if e.io_error().is_none() {
                            continue;
                        } else {
                            return Poll::Pending;
                        }
                    }
                    ErrorCode::WANT_WRITE => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Pending;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC => {
                        self.pending_op = Some(PendingOp::Peek);
                        ready!(self.poll_async_engine(cx))?;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC_JOB => {
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_retry_later(cx));
                            continue;
                        }
                        return Poll::Pending;
                    }
                    _ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Ready(Err(e
                            .into_io_error()
                            .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Peek))));
                    }
                },
            }
        }
    }

    pub async fn peek(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read_buf = ReadBuf::new(buf);
        poll_fn(|cx| self.poll_peek(cx, &mut read_buf)).await
    }

    fn poll_write_unpin(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.set_cx(cx);

        loop {
            let res = {
                #[cfg(async_engine)]
                if let Some(worker) = &self.async_worker {
                    let inner = AssertSend(self.inner.as_mut().unwrap());
                    worker.run(move || {
                        let inner = inner;
                        inner.0.ssl_write(buf)
                    })
                } else {
                    self.inner.as_mut().unwrap().ssl_write(buf)
                }
                #[cfg(not(async_engine))]
                {
                    self.inner.as_mut().unwrap().ssl_write(buf)
                }
            };
            match res {
                Ok(n) => {
                    #[cfg(async_engine)]
                    {
                        self.pending_op = None;
                    }
                    return Poll::Ready(Ok(n));
                }
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        if e.io_error().is_none() {
                            continue;
                        } else {
                            return Poll::Pending;
                        }
                    }
                    ErrorCode::WANT_WRITE => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Pending;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC => {
                        self.pending_op = Some(PendingOp::Write);
                        ready!(self.poll_async_engine(cx))?;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC_JOB => {
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_retry_later(cx));
                            continue;
                        }
                        return Poll::Pending;
                    }
                    _ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Ready(Err(e
                            .into_io_error()
                            .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Write))));
                    }
                },
            }
        }
    }

    fn poll_shutdown_unpin(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.set_cx(cx);

        #[allow(clippy::never_loop)]
        loop {
            let res = {
                #[cfg(async_engine)]
                if let Some(worker) = &self.async_worker {
                    let inner = AssertSend(self.inner.as_mut().unwrap());
                    worker.run(move || {
                        let inner = inner;
                        inner.0.shutdown()
                    })
                } else {
                    self.inner.as_mut().unwrap().shutdown()
                }
                #[cfg(not(async_engine))]
                {
                    self.inner.as_mut().unwrap().shutdown()
                }
            };
            match res {
                Ok(_) => {
                    #[cfg(async_engine)]
                    {
                        self.pending_op = None;
                    }
                    break;
                }
                Err(e) => match e.code() {
                    ErrorCode::ZERO_RETURN => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        break;
                    }
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Pending;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC => {
                        self.pending_op = Some(PendingOp::Shutdown);
                        ready!(self.poll_async_engine(cx))?;
                    }
                    #[cfg(async_engine)]
                    ErrorCode::WANT_ASYNC_JOB => {
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_retry_later(cx));
                            continue;
                        }
                        return Poll::Pending;
                    }
                    _ => {
                        #[cfg(async_engine)]
                        {
                            self.pending_op = None;
                        }
                        return Poll::Ready(Err(e
                            .into_io_error()
                            .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Shutdown))));
                    }
                },
            }
        }

        self.inner
            .as_mut()
            .unwrap()
            .get_mut()
            .get_pin_mut()
            .poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for SslStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.as_mut().get_mut().poll_read_unpin(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for SslStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.as_mut().get_mut().poll_write_unpin(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner
            .as_mut()
            .unwrap()
            .get_mut()
            .get_pin_mut()
            .poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.as_mut().get_mut().poll_shutdown_unpin(cx)
    }
}

#[cfg(async_engine)]
async fn drain_stream_job(
    mut stream: ssl::SslStream<NullIo>,
    mut async_engine: AsyncEnginePoller,
    op: PendingOp,
) {
    let mut scratch = [0u8; 1];
    let _ = poll_fn(|cx| -> Poll<io::Result<()>> {
        async_engine.set_cx(cx);
        loop {
            if !stream.ssl().waiting_for_async() {
                return Poll::Ready(Ok(()));
            }
            let err = match op {
                PendingOp::Read => match stream.ssl_read(&mut scratch) {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(e) => e,
                },
                PendingOp::Peek => match stream.ssl_peek(&mut scratch) {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(e) => e,
                },
                PendingOp::Write => match stream.ssl_write(&scratch) {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(e) => e,
                },
                PendingOp::Shutdown => match stream.shutdown() {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(e) => e,
                },
            };
            match err.code() {
                ErrorCode::WANT_ASYNC => ready!(async_engine.poll_ready(stream.ssl(), cx))?,
                ErrorCode::WANT_ASYNC_JOB => {
                    ready!(async_engine.poll_retry_later(cx));
                }
                _ => return Poll::Ready(Ok(())),
            }
        }
    })
    .await;
}
