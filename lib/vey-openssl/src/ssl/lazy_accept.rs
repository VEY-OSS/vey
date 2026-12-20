/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2024-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future;
use std::io;
#[cfg(async_engine)]
use std::task::ready;
use std::task::{Context, Poll};
use std::time::Duration;

use openssl::error::ErrorStack;
use openssl::ssl::{self, ErrorCode, Ssl, SslRef};
use tokio::io::{AsyncRead, AsyncWrite};

#[cfg(async_engine)]
use super::{AsyncEnginePoller, SslAsyncModeExt};
use super::{ConvertSslError, SslAcceptor, SslErrorAction, SslIoWrapper};

pub struct SslLazyAcceptor<S> {
    inner: ssl::SslStream<SslIoWrapper<S>>,
    #[cfg(async_engine)]
    async_engine: Option<AsyncEnginePoller>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> SslLazyAcceptor<S> {
    #[cfg(async_engine)]
    pub fn new(mut ssl: Ssl, stream: S) -> Result<Self, ErrorStack> {
        let async_engine = AsyncEnginePoller::new(&mut ssl)?;
        ssl::SslStream::new(ssl, SslIoWrapper::new(stream)).map(|inner| SslLazyAcceptor {
            inner,
            async_engine,
        })
    }

    #[cfg(not(async_engine))]
    pub fn new(ssl: Ssl, stream: S) -> Result<Self, ErrorStack> {
        ssl::SslStream::new(ssl, SslIoWrapper::new(stream)).map(|inner| SslLazyAcceptor { inner })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> SslLazyAcceptor<S> {
    #[cfg(async_engine)]
    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.async_engine.is_none() && self.inner.ssl().is_async() {
            match AsyncEnginePoller::new(self.inner.ssl_mut()) {
                Ok(engine) => self.async_engine = engine,
                Err(e) => return Poll::Ready(Err(io::Error::other(e))),
            }
        }

        self.inner.get_mut().set_cx(cx);
        if let Some(async_engine) = &self.async_engine {
            async_engine.set_cx(cx);
            if let Err(e) = crate::async_job::async_thread_init_from_env() {
                log::warn!("failed to init openssl async jobs: {e}");
            }
        }

        loop {
            match self.inner.accept() {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => return Poll::Pending,
                    #[cfg(not(any(awslc, boringssl)))]
                    ErrorCode::WANT_CLIENT_HELLO_CB => return Poll::Ready(Ok(())),
                    #[cfg(any(awslc, boringssl))]
                    ErrorCode::PENDING_CERTIFICATE => return Poll::Ready(Ok(())),
                    ErrorCode::WANT_ASYNC => {
                        if let Some(async_engine) = &mut self.async_engine {
                            ready!(async_engine.poll_ready(self.inner.ssl(), cx))?;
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

    #[cfg(not(async_engine))]
    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.get_mut().set_cx(cx);
        match self.inner.accept() {
            Ok(_) => Poll::Ready(Ok(())),
            Err(e) => match e.code() {
                ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => Poll::Pending,
                #[cfg(not(any(awslc, boringssl)))]
                ErrorCode::WANT_CLIENT_HELLO_CB => Poll::Ready(Ok(())),
                #[cfg(any(awslc, boringssl))]
                ErrorCode::PENDING_CERTIFICATE => Poll::Ready(Ok(())),
                _ => Poll::Ready(Err(e
                    .into_io_error()
                    .unwrap_or_else(|e| e.build_io_error(SslErrorAction::Accept)))),
            },
        }
    }

    pub async fn accept(&mut self) -> io::Result<()> {
        future::poll_fn(|cx| self.poll_accept(cx)).await
    }

    #[cfg(async_engine)]
    pub fn into_acceptor(self, timeout: Duration) -> Result<SslAcceptor<S>, ErrorStack>
    where
        S: Send,
    {
        SslAcceptor::with_inner(self.inner, self.async_engine, timeout)
    }

    #[cfg(not(async_engine))]
    pub fn into_acceptor(self, timeout: Duration) -> Result<SslAcceptor<S>, ErrorStack>
    where
        S: Send,
    {
        SslAcceptor::with_inner(self.inner, timeout)
    }

    pub fn ssl(&self) -> &SslRef {
        self.inner.ssl()
    }

    pub fn ssl_mut(&mut self) -> &mut SslRef {
        self.inner.ssl_mut()
    }
}
