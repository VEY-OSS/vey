/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use openssl::error::ErrorStack;
use openssl::ssl::{Ssl, SslContext};

mod error;
pub use error::SslError;
use error::{ConvertSslError, SslErrorAction};

mod wrapper;
use wrapper::SslIoWrapper;

#[cfg(async_engine)]
mod async_mode;
#[cfg(async_engine)]
use async_mode::{AsyncEnginePoller, NullIo, SslAsyncModeExt};

mod stream;
pub use stream::SslStream;

#[cfg_attr(async_engine, path = "async_accept.rs")]
mod accept;
pub use accept::SslAcceptor;

#[cfg(not(libressl))]
mod lazy_accept;
#[cfg(not(libressl))]
pub use lazy_accept::SslLazyAcceptor;

#[cfg_attr(async_engine, path = "async_connect.rs")]
mod connect;
pub use connect::SslConnector;

/// Create an SSL object from this context.
///
/// With the OpenSSL or Tongsuo ASYNC engine, `tls_use_async_job` sets `SslMode::ASYNC`.
pub trait SslContextExt {
    fn new_ssl(&self, tls_use_async_job: bool) -> Result<Ssl, ErrorStack>;
}

impl SslContextExt for SslContext {
    fn new_ssl(
        &self,
        #[cfg_attr(not(async_engine), allow(unused_variables))] tls_use_async_job: bool,
    ) -> Result<Ssl, ErrorStack> {
        cfg_select! {
            async_engine => {
                {
                    use openssl::ssl::SslMode;

                    let mut ssl = Ssl::new(self)?;
                    if tls_use_async_job {
                        ssl.set_mode(SslMode::ASYNC);
                    }
                    Ok(ssl)
                }
            }
            _ => {
                Ssl::new(self)
            }
        }
    }
}

mod dtls;
pub use dtls::{DtlsAcceptor, DtlsBatchStats, DtlsConnector, DtlsStream};

mod types;
pub use types::SslInfoCallbackWhere;
