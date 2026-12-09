/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use openssl::error::ErrorStack;
use openssl::ssl::{self, ErrorCode, Ssl};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Sleep;

use super::{
    AsyncEnginePoller, ConvertSslError, SslAsyncModeExt, SslErrorAction, SslIoWrapper, SslStream,
};
#[cfg(ossl300)]
use super::{NullIo, detach_ssl_for_drain};
#[cfg(ossl300)]
use crate::async_pool::AsyncWorkerHandle;
use crate::private_key::ExternalKeySlot;

pub struct SslAcceptor<S: AsyncRead + AsyncWrite + Unpin + Send> {
    inner: Option<ssl::SslStream<SslIoWrapper<S>>>,
    async_engine: Option<AsyncEnginePoller>,
    external_key: ExternalKeySlot,
    #[cfg(ossl300)]
    async_worker: Option<AsyncWorkerHandle>,
    sleep_future: Pin<Box<Sleep>>,
    wait_async_job: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Drop for SslAcceptor<S> {
    fn drop(&mut self) {
        #[cfg(ossl300)]
        {
            self.abort_paused_external_key(io::Error::new(
                io::ErrorKind::Interrupted,
                "ssl acceptor dropped",
            ));
            self.drain_in_flight_hardware_job();
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> SslAcceptor<S> {
    pub fn new(ssl: Ssl, stream: S, timeout: Duration) -> Result<Self, ErrorStack> {
        let wrapper = SslIoWrapper::new(stream);
        let async_engine = AsyncEnginePoller::new(&ssl)?;
        #[cfg(ossl300)]
        let async_worker = AsyncWorkerHandle::for_ssl(&ssl);
        let sleep_future = tokio::time::sleep(timeout);

        ssl::SslStream::new(ssl, wrapper).map(|inner| SslAcceptor {
            inner: Some(inner),
            async_engine,
            external_key: ExternalKeySlot::default(),
            #[cfg(ossl300)]
            async_worker,
            sleep_future: Box::pin(sleep_future),
            wait_async_job: false,
        })
    }

    pub(crate) fn with_inner(
        inner: ssl::SslStream<SslIoWrapper<S>>,
        timeout: Duration,
    ) -> Result<Self, ErrorStack> {
        let async_engine = AsyncEnginePoller::new(inner.ssl())?;
        #[cfg(ossl300)]
        let async_worker = AsyncWorkerHandle::for_ssl(inner.ssl());
        let sleep_future = tokio::time::sleep(timeout);
        Ok(SslAcceptor {
            inner: Some(inner),
            async_engine,
            external_key: ExternalKeySlot::default(),
            #[cfg(ossl300)]
            async_worker,
            sleep_future: Box::pin(sleep_future),
            wait_async_job: false,
        })
    }

    #[cfg(ossl300)]
    fn abort_paused_external_key(&mut self, err: io::Error) {
        if !self.external_key.has_paused_job() {
            return;
        }
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        let external_key = &mut self.external_key;
        if let Some(worker) = &self.async_worker {
            worker.run(|| {
                if external_key.is_on_paused_thread() {
                    external_key.abort_paused(err);
                    inner.get_mut().set_noop_waker();
                    let _ = external_key.enter_scope(|| inner.accept());
                }
            });
        } else if external_key.is_on_paused_thread() {
            external_key.abort_paused(err);
            inner.get_mut().set_noop_waker();
            let _ = external_key.enter_scope(|| inner.accept());
        }
    }

    #[cfg(ossl300)]
    fn drain_in_flight_hardware_job(&mut self) {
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
        let inner = &mut self.inner;
        let Some(drain_stream) = worker.run(|| detach_ssl_for_drain(inner)) else {
            return;
        };
        if let Some(async_engine) = self.async_engine.take() {
            worker.spawn_drain(drain_accept_job(drain_stream, async_engine));
        }
    }

    fn poll_wait_async_job(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(async_engine) = &mut self.async_engine else {
            return Poll::Ready(Ok(()));
        };
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(Ok(()));
        };

        if !inner.ssl().waiting_for_async() {
            return Poll::Ready(Ok(()));
        }

        if !async_engine.is_poll_pending() {
            return Poll::Ready(Ok(()));
        }

        let res = {
            let external_key = &mut self.external_key;
            #[cfg(ossl300)]
            {
                if let Some(worker) = &self.async_worker {
                    worker.run(|| external_key.enter_scope(|| inner.accept()))
                } else {
                    external_key.enter_scope(|| inner.accept())
                }
            }
            #[cfg(not(ossl300))]
            {
                external_key.enter_scope(|| inner.accept())
            }
        };

        match res {
            Ok(_) => Poll::Ready(Ok(())),
            Err(e) => match e.code() {
                ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => Poll::Pending,
                ErrorCode::WANT_ASYNC => async_engine.poll_ready(inner.ssl(), cx),
                ErrorCode::WANT_ASYNC_JOB => Poll::Ready(Ok(())),
                _ => Poll::Ready(Err(e
                    .into_io_error()
                    .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Accept)))),
            },
        }
    }

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        #[cfg(ossl300)]
        if self.async_worker.is_none() {
            if let Err(e) = self.external_key.check_same_thread() {
                return Poll::Ready(Err(e));
            }
            if let Some(inner) = self.inner.as_ref()
                && !self.external_key.has_paused_job()
                && !inner.ssl().waiting_for_async()
            {
                self.async_worker = AsyncWorkerHandle::for_ssl(inner.ssl());
            }
        }

        {
            let Some(inner) = self.inner.as_mut() else {
                return Poll::Ready(Err(io::Error::other("ssl acceptor already completed")));
            };
            inner.get_mut().set_cx(cx);
        }
        #[cfg(ossl300)]
        if let Some(async_engine) = &self.async_engine {
            async_engine.set_cx(cx);
        }

        loop {
            if self.wait_async_job {
                ready!(self.poll_wait_async_job(cx))?;
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ssl accept timed out",
                )));
            }

            match Pin::new(&mut self.sleep_future).poll(cx) {
                Poll::Pending => break,
                Poll::Ready(_) => {
                    #[cfg(ossl300)]
                    if self.external_key.has_paused_job() {
                        self.abort_paused_external_key(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "ssl accept timed out",
                        ));
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "ssl accept timed out",
                        )));
                    }
                    self.wait_async_job = true;
                }
            }
        }

        loop {
            if self.external_key.is_running() {
                ready!(self.external_key.poll_complete(cx));
            }

            let Some(inner) = self.inner.as_mut() else {
                return Poll::Ready(Err(io::Error::other("ssl acceptor already completed")));
            };
            inner.get_mut().set_cx(cx);

            let res = {
                let external_key = &mut self.external_key;
                #[cfg(ossl300)]
                {
                    if let Some(worker) = &self.async_worker {
                        worker.run(|| external_key.enter_scope(|| inner.accept()))
                    } else {
                        external_key.enter_scope(|| inner.accept())
                    }
                }
                #[cfg(not(ossl300))]
                {
                    external_key.enter_scope(|| inner.accept())
                }
            };

            match res {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => return Poll::Pending,
                    ErrorCode::WANT_ASYNC => {
                        if self.external_key.is_running() {
                            continue;
                        }
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_ready(inner.ssl(), cx))?
                        } else {
                            return Poll::Ready(Err(io::Error::other(
                                "async engine poller is not set",
                            )));
                        }
                    }
                    ErrorCode::WANT_ASYNC_JOB => {
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_retry_later(cx));
                            continue;
                        }
                        return Poll::Pending;
                    }
                    _ => {
                        return Poll::Ready(Err(e
                            .into_io_error()
                            .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Accept))));
                    }
                },
            }
        }
    }

    /// Accept ssl handshake and get a connected SSL Stream
    ///
    /// # Cancellation
    ///
    /// Not supported for external hardware async engines. Users have to wait
    /// for the future to run to the end, or you may encounter crashes in
    /// OpenSSL. See:
    ///   - https://github.com/intel/QAT_Engine/issues/292
    ///   - https://github.com/openssl/openssl/discussions/23158
    pub async fn accept(mut self) -> io::Result<SslStream<S>> {
        poll_fn(|cx| self.poll_accept(cx)).await?;
        Ok(SslStream::new(
            self.inner.take().unwrap(),
            self.async_engine.take(),
        ))
    }
}

#[cfg(ossl300)]
async fn drain_accept_job(mut stream: ssl::SslStream<NullIo>, mut async_engine: AsyncEnginePoller) {
    let _ = poll_fn(|cx| -> Poll<io::Result<()>> {
        async_engine.set_cx(cx);
        loop {
            if !stream.ssl().waiting_for_async() {
                return Poll::Ready(Ok(()));
            }
            match stream.accept() {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) => match e.code() {
                    ErrorCode::WANT_ASYNC => ready!(async_engine.poll_ready(stream.ssl(), cx))?,
                    ErrorCode::WANT_ASYNC_JOB => {
                        ready!(async_engine.poll_retry_later(cx));
                    }
                    _ => return Poll::Ready(Ok(())),
                },
            }
        }
    })
    .await;
}
