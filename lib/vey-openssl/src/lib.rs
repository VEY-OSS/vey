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

// External private keys are always defined. BoringSSL and AWS-LC implement them
// directly. OpenSSL and Tongsuo implement them only with the `async-job` feature;
// other backends keep the types and return an error from the context methods.
pub mod private_key;
pub use private_key::{
    DecryptRequest, ExternalKeyProvider, ExternalPrivateKey, MlDsaParam, PrivateKeyId,
    PrivateKeyOperation, RsaDecryptPadding, SignHash, SignRequest, SslContextPrivateKeyExt,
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
