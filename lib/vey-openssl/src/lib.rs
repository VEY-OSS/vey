/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

mod ffi;

#[cfg(feature = "async-job")]
#[cfg_attr(async_engine, path = "async_job/mod.rs")]
#[cfg_attr(not(async_engine), path = "no_async_engine/async_job.rs")]
pub mod async_job;

#[cfg(feature = "async-job")]
#[cfg_attr(async_engine, path = "async_pool.rs")]
#[cfg_attr(not(async_engine), path = "no_async_engine/async_pool.rs")]
pub mod async_pool;

#[cfg(async_engine)]
mod poll_fd;
#[cfg(async_engine)]
mod retry;

// Non-blocking external private keys are enabled by `async-job` on every backend.
#[cfg(feature = "async-job")]
pub mod private_key;
#[cfg(feature = "async-job")]
pub use private_key::{
    DecryptRequest, MlDsaParam, PrivateKeyId, PrivateKeyOperation, PrivateKeyProvider,
    RsaDecryptPadding, SignHash, SignRequest, SslContextPrivateKeyExt,
};

mod ssl;
#[cfg(async_engine)]
pub use ssl::SslAsyncModeExt;
#[cfg(not(libressl))]
pub use ssl::SslLazyAcceptor;
pub use ssl::{
    SslAcceptor, SslConnector, SslContextExt, SslError, SslInfoCallbackWhere, SslStream,
};

const OPENSSL_VARIANT: Option<&str> = option_env!("VEY_OPENSSL_VARIANT");

pub fn variant_name() -> Option<&'static str> {
    OPENSSL_VARIANT
}
