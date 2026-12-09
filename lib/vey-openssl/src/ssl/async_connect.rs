/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future;
use std::io;
use std::task::{Context, Poll, ready};

use openssl::error::ErrorStack;
use openssl::ssl::{self, ErrorCode, Ssl};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{AsyncEnginePoller, ConvertSslError, SslErrorAction, SslIoWrapper, SslStream};
#[cfg(ossl300)]
use super::{NullIo, SslAsyncModeExt, detach_ssl_for_drain};
#[cfg(ossl300)]
use crate::async_pool::AsyncWorkerHandle;

pub struct SslConnector<S: AsyncRead + AsyncWrite + Unpin + Send> {
    inner: Option<ssl::SslStream<SslIoWrapper<S>>>,
    async_engine: Option<AsyncEnginePoller>,
    #[cfg(ossl300)]
    async_worker: Option<AsyncWorkerHandle>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Drop for SslConnector<S> {
    fn drop(&mut self) {
        #[cfg(ossl300)]
        self.drain_in_flight_hardware_job();
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> SslConnector<S> {
    pub fn new(ssl: Ssl, stream: S) -> Result<Self, ErrorStack> {
        let wrapper = SslIoWrapper::new(stream);
        let async_engine = AsyncEnginePoller::new(&ssl)?;
        #[cfg(ossl300)]
        let async_worker = AsyncWorkerHandle::for_ssl(&ssl);

        ssl::SslStream::new(ssl, wrapper).map(|inner| SslConnector {
            inner: Some(inner),
            async_engine,
            #[cfg(ossl300)]
            async_worker,
        })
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
            worker.spawn_drain(drain_connect_job(drain_stream, async_engine));
        }
    }

    pub fn poll_connect(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        #[cfg(ossl300)]
        if self.async_worker.is_none()
            && let Some(inner) = self.inner.as_ref()
            && !inner.ssl().waiting_for_async()
        {
            self.async_worker = AsyncWorkerHandle::for_ssl(inner.ssl());
        }

        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(Err(io::Error::other("ssl connector already completed")));
        };
        inner.get_mut().set_cx(cx);
        #[cfg(ossl300)]
        if let Some(async_engine) = &self.async_engine {
            async_engine.set_cx(cx);
        }

        loop {
            let res = {
                #[cfg(ossl300)]
                {
                    if let Some(worker) = &self.async_worker {
                        worker.run(|| inner.connect())
                    } else {
                        inner.connect()
                    }
                }
                #[cfg(not(ossl300))]
                {
                    inner.connect()
                }
            };

            match res {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => return Poll::Pending,
                    ErrorCode::WANT_ASYNC => {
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
                            .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Connect))));
                    }
                },
            }
        }
    }

    pub async fn connect(mut self) -> io::Result<SslStream<S>> {
        future::poll_fn(|cx| self.poll_connect(cx)).await?;
        Ok(SslStream::new(
            self.inner.take().unwrap(),
            self.async_engine.take(),
        ))
    }
}

#[cfg(ossl300)]
async fn drain_connect_job(
    mut stream: ssl::SslStream<NullIo>,
    mut async_engine: AsyncEnginePoller,
) {
    let _ = future::poll_fn(|cx| -> Poll<io::Result<()>> {
        async_engine.set_cx(cx);
        loop {
            if !stream.ssl().waiting_for_async() {
                return Poll::Ready(Ok(()));
            }
            match stream.connect() {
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
