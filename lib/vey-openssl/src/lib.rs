/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

mod ffi;

pub mod async_pool;
pub use async_pool::{
    AsyncJobPoolConfig, async_job_pool_config, is_async_job_pool_initialized,
    set_async_job_pool_config,
};

#[cfg(feature = "async-job")]
mod poll_fd;
#[cfg(feature = "async-job")]
mod retry;

#[cfg(feature = "async-job")]
pub mod async_job;

pub mod private_key;
pub use private_key::{
    DecryptRequest, MlDsaParam, PrivateKeyId, PrivateKeyOperation, PrivateKeyProvider,
    RsaDecryptPadding, SignHash, SignRequest, SslContextPrivateKeyExt,
};

mod ssl;
#[cfg(feature = "async-job")]
pub use ssl::SslAsyncModeExt;
#[cfg(not(libressl))]
pub use ssl::SslLazyAcceptor;
pub use ssl::{SslAcceptor, SslConnector, SslError, SslInfoCallbackWhere, SslStream};

const OPENSSL_VARIANT: Option<&str> = option_env!("VEY_OPENSSL_VARIANT");

pub fn variant_name() -> Option<&'static str> {
    OPENSSL_VARIANT
}
