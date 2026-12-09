/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 */

mod error;
pub use error::SslError;
use error::{ConvertSslError, SslErrorAction};

mod wrapper;
use wrapper::SslIoWrapper;

#[cfg(async_engine)]
mod async_mode;
#[cfg(async_engine)]
pub use async_mode::SslAsyncModeExt;
#[cfg(async_engine)]
use async_mode::{AsyncEnginePoller, NullIo, detach_ssl_for_drain};

mod stream;
pub use stream::SslStream;

#[cfg_attr(not(async_engine), path = "accept.rs")]
#[cfg_attr(async_engine, path = "async_accept.rs")]
mod accept;
pub use accept::SslAcceptor;

#[cfg(not(libressl))]
mod lazy_accept;
#[cfg(not(libressl))]
pub use lazy_accept::SslLazyAcceptor;

#[cfg_attr(not(async_engine), path = "connect.rs")]
#[cfg_attr(async_engine, path = "async_connect.rs")]
mod connect;
pub use connect::SslConnector;

mod types;
pub use types::SslInfoCallbackWhere;
