/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

use openssl::error::ErrorStack;
use openssl::hash::{self, MessageDigest};
use openssl::pkey::{HasPublic, PKey, PKeyRef, Private};
#[cfg(not(any(async_engine, boringssl, awslc)))]
use openssl::ssl::SslContextBuilder;
use openssl::x509::{X509, X509Pubkey, X509Ref};

#[cfg(any(async_engine, boringssl, awslc))]
mod slot;
#[cfg(any(async_engine, boringssl, awslc))]
pub(crate) use slot::ExternalKeySlot;

#[cfg(any(boringssl, awslc))]
mod bssl;
#[cfg(async_engine)]
mod ossl;

/// Identifier of an external private key, defaulting to the 20-byte SHA-1
/// Subject Key Identifier (SKI) of the certificate's SubjectPublicKeyInfo.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct PrivateKeyId {
    pub ski: [u8; 20],
}

impl PrivateKeyId {
    pub const fn new(ski: [u8; 20]) -> Self {
        PrivateKeyId { ski }
    }

    pub fn from_public_key<T: HasPublic>(pkey: &PKeyRef<T>) -> Result<Self, ErrorStack> {
        let pubkey = X509Pubkey::from_pubkey(pkey)?;
        let encoded = pubkey.encoded_bytes()?;
        let digest = hash::hash(MessageDigest::sha1(), encoded)?;
        let mut ski = [0u8; 20];
        ski.copy_from_slice(&digest);
        Ok(PrivateKeyId { ski })
    }

    pub fn from_x509(cert: &X509Ref) -> Result<Self, ErrorStack> {
        let pubkey = cert.public_key()?;
        Self::from_public_key(&pubkey)
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.ski
    }
}

/// One certificate bound to the external private-key provider.
///
/// `ski` is computed once from the certificate. `private_key` is the optional
/// local key used when the remote operation fails.
#[derive(Clone)]
pub struct ExternalPrivateKey {
    certificate: X509,
    ski: PrivateKeyId,
    private_key: Option<PKey<Private>>,
}

impl ExternalPrivateKey {
    #[cfg_attr(not(any(async_engine, boringssl, awslc)), allow(dead_code))]
    fn new(certificate: X509, private_key: Option<PKey<Private>>) -> anyhow::Result<Self> {
        let ski = PrivateKeyId::from_x509(&certificate)
            .map_err(|e| anyhow::anyhow!("failed to compute certificate SKI: {e}"))?;
        if let Some(key) = &private_key {
            let key_ski = PrivateKeyId::from_public_key(key)
                .map_err(|e| anyhow::anyhow!("failed to compute private key SKI: {e}"))?;
            if key_ski != ski {
                return Err(anyhow::anyhow!("private key does not match certificate"));
            }
        }
        Ok(ExternalPrivateKey {
            certificate,
            ski,
            private_key,
        })
    }

    pub fn certificate(&self) -> &X509Ref {
        &self.certificate
    }

    pub fn ski(&self) -> &PrivateKeyId {
        &self.ski
    }

    pub fn private_key(&self) -> Option<&PKey<Private>> {
        self.private_key.as_ref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SignHash {
    Md5Sha1,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum RsaDecryptPadding {
    Pkcs1,
    None,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MlDsaParam {
    MlDsa44,
    MlDsa65,
    MlDsa87,
}

#[derive(Clone, Copy, Debug)]
pub enum SignRequest<'a> {
    RsaPkcs1 {
        hash: SignHash,
        digest: &'a [u8],
    },
    RsaPss {
        hash: SignHash,
        digest: &'a [u8],
    },
    Ecdsa {
        hash: SignHash,
        digest: &'a [u8],
    },
    Ed25519 {
        message: &'a [u8],
    },
    MlDsa {
        param: MlDsaParam,
        message: &'a [u8],
    },
}

#[derive(Clone, Copy, Debug)]
pub struct DecryptRequest<'a> {
    pub padding: RsaDecryptPadding,
    pub ciphertext: &'a [u8],
}

/// Per-operation state machine driven by `SslAcceptor::poll_accept`.
pub trait PrivateKeyOperation: Send + Unpin + 'static {
    /// Poll until the signature or decrypted plaintext is ready and write it
    /// into `out`, returning the number of bytes written.
    fn poll_complete(&mut self, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>>;
}

/// Shared private-key handler attached to an `SslContext`.
pub trait ExternalKeyProvider: Send + Sync + 'static {
    fn start_sign(
        &self,
        key: &ExternalPrivateKey,
        req: SignRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>>;

    fn start_decrypt(
        &self,
        key: &ExternalPrivateKey,
        req: DecryptRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>>;
}

/// Extension methods on `SslContextBuilder` to attach an external private-key
/// provider and bind certificates to it.
pub trait SslContextPrivateKeyExt {
    fn set_external_key_provider(
        &mut self,
        provider: Arc<dyn ExternalKeyProvider>,
    ) -> anyhow::Result<()>;

    /// Install `leaf_cert` and satisfy its private key through the external provider.
    /// `private_key`, when set, is the local fallback and must match the certificate.
    fn set_certificate_with_external_key(
        &mut self,
        leaf_cert: &X509Ref,
        private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()>;
}

#[cfg(not(any(async_engine, boringssl, awslc)))]
impl SslContextPrivateKeyExt for SslContextBuilder {
    fn set_external_key_provider(
        &mut self,
        _provider: Arc<dyn ExternalKeyProvider>,
    ) -> anyhow::Result<()> {
        Err(anyhow::anyhow!(
            "external private key is not supported by this OpenSSL backend"
        ))
    }

    fn set_certificate_with_external_key(
        &mut self,
        _leaf_cert: &X509Ref,
        _private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()> {
        Err(anyhow::anyhow!(
            "external private key is not supported by this OpenSSL backend"
        ))
    }
}

/// Install a leaf on an `Ssl` whose context already has an external key provider.
///
/// `private_key`, when set, stays on the SSL as the local fallback and must
/// match the certificate. Handshake private-key operations go to the provider.
pub trait SslPrivateKeyExt {
    fn set_certificate_with_external_key(
        &mut self,
        leaf_cert: &X509Ref,
        private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()>;
}

#[cfg(not(any(async_engine, boringssl, awslc)))]
impl SslPrivateKeyExt for openssl::ssl::SslRef {
    fn set_certificate_with_external_key(
        &mut self,
        _leaf_cert: &X509Ref,
        _private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()> {
        Err(anyhow::anyhow!(
            "external private key is not supported by this OpenSSL backend"
        ))
    }
}
