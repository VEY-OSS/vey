/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

use openssl::error::ErrorStack;
use openssl::hash::{self, MessageDigest};
use openssl::pkey::{HasPublic, PKeyRef};
use openssl::ssl::SslContextBuilder;
use openssl::x509::{X509Pubkey, X509Ref};

// `async-job` enables these crates for the OpenSSL ASYNC engine. Name them in
// this module so the feature keeps them in use on every backend.
use {anyhow as _, atomic_waker as _, log as _, thiserror as _};

#[cfg(not(libressl))]
mod slot;
#[cfg(not(libressl))]
pub(crate) use slot::ExternalKeySlot;

#[cfg(any(boringssl, awslc))]
mod boringssl;
#[cfg(async_engine)]
mod openssl3;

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
pub trait PrivateKeyProvider: Send + Sync + 'static {
    fn start_sign(
        &self,
        key_id: &PrivateKeyId,
        req: SignRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>>;

    fn start_decrypt(
        &self,
        key_id: &PrivateKeyId,
        req: DecryptRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>>;
}

/// Extension methods on `SslContextBuilder` to attach an external private-key
/// provider and bind certificates without local private-key material.
pub trait SslContextPrivateKeyExt {
    fn set_private_key_provider(
        &mut self,
        provider: Arc<dyn PrivateKeyProvider>,
    ) -> Result<(), ErrorStack>;

    fn set_external_certificate(
        &mut self,
        leaf_cert: &X509Ref,
        key_id: PrivateKeyId,
    ) -> Result<(), ErrorStack>;

    fn set_external_certificate_by_ski(
        &mut self,
        leaf_cert: &X509Ref,
    ) -> Result<PrivateKeyId, ErrorStack> {
        let key_id = PrivateKeyId::from_x509(leaf_cert)?;
        self.set_external_certificate(leaf_cert, key_id.clone())?;
        Ok(key_id)
    }
}

impl SslContextPrivateKeyExt for SslContextBuilder {
    fn set_private_key_provider(
        &mut self,
        provider: Arc<dyn PrivateKeyProvider>,
    ) -> Result<(), ErrorStack> {
        cfg_select! {
            async_engine => {
                openssl3::set_private_key_provider(self, provider)
            }
            any(boringssl, awslc) => {
                boringssl::set_private_key_provider(self, provider)
            }
            _ => {
                let _ = provider;
                Err(ErrorStack::get())
            }
        }
    }

    fn set_external_certificate(
        &mut self,
        leaf_cert: &X509Ref,
        key_id: PrivateKeyId,
    ) -> Result<(), ErrorStack> {
        cfg_select! {
            async_engine => {
                openssl3::set_external_certificate(self, leaf_cert, key_id)
            }
            any(boringssl, awslc) => {
                boringssl::set_external_certificate(self, leaf_cert, key_id)
            }
            _ => {
                let _ = (leaf_cert, key_id);
                Err(ErrorStack::get())
            }
        }
    }
}
