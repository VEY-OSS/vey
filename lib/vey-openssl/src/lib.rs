/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

mod ffi;

// OpenSSL's ASYNC engine is the only backend that calls these crates. Other
// backends still turn on `async-job` for the external private-key API.
#[cfg(all(feature = "async-job", not(async_engine)))]
use {anyhow as _, atomic_waker as _, thiserror as _};

#[cfg(async_engine)]
pub mod async_pool;
#[cfg(async_engine)]
pub use async_pool::{
    AsyncJobPoolConfig, async_job_pool_config, is_async_job_pool_initialized,
    set_async_job_pool_config,
};

#[cfg(async_engine)]
mod poll_fd;
#[cfg(async_engine)]
mod retry;

#[cfg(async_engine)]
pub mod async_job;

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
pub use ssl::{SslAcceptor, SslConnector, SslError, SslInfoCallbackWhere, SslStream};

const OPENSSL_VARIANT: Option<&str> = option_env!("VEY_OPENSSL_VARIANT");

pub fn variant_name() -> Option<&'static str> {
    OPENSSL_VARIANT
}
