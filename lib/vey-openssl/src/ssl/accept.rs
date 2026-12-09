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

use super::{ConvertSslError, SslErrorAction, SslIoWrapper, SslStream};
#[cfg(not(any(libressl, boringssl, awslc)))]
use crate::async_pool::AsyncWorkerHandle;
use crate::private_key::ExternalKeySlot;

pub struct SslAcceptor<S: AsyncRead + AsyncWrite + Unpin + Send> {
    inner: Option<ssl::SslStream<SslIoWrapper<S>>>,
    external_key: ExternalKeySlot,
    #[cfg(not(any(libressl, boringssl, awslc)))]
    async_worker: Option<AsyncWorkerHandle>,
    sleep_future: Pin<Box<Sleep>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Drop for SslAcceptor<S> {
    fn drop(&mut self) {
        #[cfg(not(any(libressl, boringssl, awslc)))]
        self.abort_paused_external_key(io::Error::new(
            io::ErrorKind::Interrupted,
            "ssl acceptor dropped",
        ));
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> SslAcceptor<S> {
    pub fn new(ssl: Ssl, stream: S, timeout: Duration) -> Result<Self, ErrorStack> {
        #[cfg(not(any(libressl, boringssl, awslc)))]
        let async_worker = AsyncWorkerHandle::for_ssl(&ssl);
        let sleep_future = tokio::time::sleep(timeout);
        ssl::SslStream::new(ssl, SslIoWrapper::new(stream)).map(|inner| SslAcceptor {
            inner: Some(inner),
            external_key: ExternalKeySlot::default(),
            #[cfg(not(any(libressl, boringssl, awslc)))]
            async_worker,
            sleep_future: Box::pin(sleep_future),
        })
    }

    #[cfg(not(libressl))]
    pub(crate) fn with_inner(
        inner: ssl::SslStream<SslIoWrapper<S>>,
        timeout: Duration,
    ) -> Result<Self, ErrorStack> {
        #[cfg(not(any(libressl, boringssl, awslc)))]
        let async_worker = AsyncWorkerHandle::for_ssl(inner.ssl());
        let sleep_future = tokio::time::sleep(timeout);
        Ok(SslAcceptor {
            inner: Some(inner),
            external_key: ExternalKeySlot::default(),
            #[cfg(not(any(libressl, boringssl, awslc)))]
            async_worker,
            sleep_future: Box::pin(sleep_future),
        })
    }

    #[cfg(not(any(libressl, boringssl, awslc)))]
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

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        #[cfg(not(any(libressl, boringssl, awslc)))]
        if self.async_worker.is_none() {
            if let Err(e) = self.external_key.check_same_thread() {
                return Poll::Ready(Err(e));
            }
            if let Some(inner) = self.inner.as_ref()
                && !self.external_key.has_paused_job()
            {
                self.async_worker = AsyncWorkerHandle::for_ssl(inner.ssl());
            }
        }

        match Pin::new(&mut self.sleep_future).poll(cx) {
            Poll::Pending => {}
            Poll::Ready(_) => {
                #[cfg(not(any(libressl, boringssl, awslc)))]
                self.abort_paused_external_key(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ssl accept timed out",
                ));
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ssl accept timed out",
                )));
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
                #[cfg(not(any(libressl, boringssl, awslc)))]
                {
                    if let Some(worker) = &self.async_worker {
                        worker.run(|| external_key.enter_scope(|| inner.accept()))
                    } else {
                        external_key.enter_scope(|| inner.accept())
                    }
                }
                #[cfg(any(libressl, boringssl, awslc))]
                {
                    external_key.enter_scope(|| inner.accept())
                }
            };

            match res {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => return Poll::Pending,
                    #[cfg(any(boringssl, awslc))]
                    ErrorCode::WANT_PRIVATE_KEY_OPERATION => {
                        if self.external_key.is_running() {
                            continue;
                        }
                        return Poll::Pending;
                    }
                    #[cfg(not(any(libressl, boringssl, awslc)))]
                    ErrorCode::WANT_ASYNC => {
                        if self.external_key.is_running() {
                            continue;
                        }
                        return Poll::Ready(Err(io::Error::other(
                            "openssl async mode requires async-job feature or external private key",
                        )));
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

    pub async fn accept(mut self) -> io::Result<SslStream<S>> {
        poll_fn(|cx| self.poll_accept(cx)).await?;
        Ok(SslStream::new(self.inner.take().unwrap()))
    }
}
