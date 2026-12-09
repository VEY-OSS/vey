/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
#[cfg(all(feature = "async-job", any(boringssl, awslc)))]
use std::task::ready;
use std::task::{Context, Poll};
use std::time::Duration;

use openssl::error::ErrorStack;
use openssl::ssl::{self, ErrorCode, Ssl};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Sleep;

use super::{ConvertSslError, SslErrorAction, SslIoWrapper, SslStream};
#[cfg(all(feature = "async-job", any(boringssl, awslc)))]
use crate::private_key::ExternalKeySlot;

pub struct SslAcceptor<S: AsyncRead + AsyncWrite + Unpin + Send> {
    inner: Option<ssl::SslStream<SslIoWrapper<S>>>,
    #[cfg(all(feature = "async-job", any(boringssl, awslc)))]
    external_key: ExternalKeySlot,
    sleep_future: Pin<Box<Sleep>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> SslAcceptor<S> {
    pub fn new(ssl: Ssl, stream: S, timeout: Duration) -> Result<Self, ErrorStack> {
        let sleep_future = tokio::time::sleep(timeout);
        ssl::SslStream::new(ssl, SslIoWrapper::new(stream)).map(|inner| SslAcceptor {
            inner: Some(inner),
            #[cfg(all(feature = "async-job", any(boringssl, awslc)))]
            external_key: ExternalKeySlot::default(),
            sleep_future: Box::pin(sleep_future),
        })
    }

    #[cfg(not(libressl))]
    pub(crate) fn with_inner(
        inner: ssl::SslStream<SslIoWrapper<S>>,
        timeout: Duration,
    ) -> Result<Self, ErrorStack> {
        let sleep_future = tokio::time::sleep(timeout);
        Ok(SslAcceptor {
            inner: Some(inner),
            #[cfg(all(feature = "async-job", any(boringssl, awslc)))]
            external_key: ExternalKeySlot::default(),
            sleep_future: Box::pin(sleep_future),
        })
    }

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.sleep_future).poll(cx) {
            Poll::Pending => {}
            Poll::Ready(_) => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ssl accept timed out",
                )));
            }
        }

        #[cfg_attr(
            not(all(feature = "async-job", any(boringssl, awslc))),
            allow(clippy::never_loop)
        )]
        loop {
            #[cfg(all(feature = "async-job", any(boringssl, awslc)))]
            if self.external_key.is_running() {
                ready!(self.external_key.poll_complete(cx));
            }

            let Some(inner) = self.inner.as_mut() else {
                return Poll::Ready(Err(io::Error::other("ssl acceptor already completed")));
            };
            inner.get_mut().set_cx(cx);

            let res = {
                #[cfg(all(feature = "async-job", any(boringssl, awslc)))]
                {
                    self.external_key.enter_scope(|| inner.accept())
                }
                #[cfg(not(all(feature = "async-job", any(boringssl, awslc))))]
                {
                    inner.accept()
                }
            };

            match res {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => return Poll::Pending,
                    #[cfg(all(feature = "async-job", any(boringssl, awslc)))]
                    ErrorCode::WANT_PRIVATE_KEY_OPERATION => {
                        if self.external_key.is_running() {
                            continue;
                        }
                        return Poll::Pending;
                    }
                    #[cfg(not(any(libressl, boringssl, awslc)))]
                    ErrorCode::WANT_ASYNC => {
                        return Poll::Ready(Err(io::Error::other(
                            "SslMode::ASYNC requires the async-job feature",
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
