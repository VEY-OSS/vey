/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::ptr;
use std::slice;
use std::sync::{Arc, OnceLock};

use libc::{c_int, size_t};
use openssl::error::ErrorStack;
use openssl::ex_data::Index;
use openssl::foreign_types::ForeignTypeRef;
use openssl::hash::{self, MessageDigest};
use openssl::pkey::{PKey, Private};
use openssl::ssl::{Ssl, SslContext, SslContextBuilder, SslContextRef, SslRef};
use openssl::x509::X509Ref;
use openssl_sys::{SSL, SSL_CTX, SSL_get_SSL_CTX, SSL_get_certificate};

use super::slot::with_current_slot;
use super::{
    DecryptRequest, ExternalKeyProvider, ExternalPrivateKey, MlDsaParam, PrivateKeyId,
    RsaDecryptPadding, SignHash, SignRequest, SslContextPrivateKeyExt, SslPrivateKeyExt,
};

const SSL_PRIVATE_KEY_SUCCESS: c_int = 0;
const SSL_PRIVATE_KEY_RETRY: c_int = 1;
const SSL_PRIVATE_KEY_FAILURE: c_int = 2;

const SSL_SIGN_RSA_PKCS1_SHA1: u16 = 0x0201;
const SSL_SIGN_RSA_PKCS1_SHA256: u16 = 0x0401;
const SSL_SIGN_RSA_PKCS1_SHA384: u16 = 0x0501;
const SSL_SIGN_RSA_PKCS1_SHA512: u16 = 0x0601;
const SSL_SIGN_ECDSA_SHA1: u16 = 0x0203;
const SSL_SIGN_ECDSA_SECP256R1_SHA256: u16 = 0x0403;
const SSL_SIGN_ECDSA_SECP384R1_SHA384: u16 = 0x0503;
const SSL_SIGN_ECDSA_SECP521R1_SHA512: u16 = 0x0603;
const SSL_SIGN_RSA_PSS_RSAE_SHA256: u16 = 0x0804;
const SSL_SIGN_RSA_PSS_RSAE_SHA384: u16 = 0x0805;
const SSL_SIGN_RSA_PSS_RSAE_SHA512: u16 = 0x0806;
const SSL_SIGN_ED25519: u16 = 0x0807;
const SSL_SIGN_MLDSA44: u16 = 0x0904;
const SSL_SIGN_MLDSA65: u16 = 0x0905;
const SSL_SIGN_MLDSA87: u16 = 0x0906;
const SSL_SIGN_RSA_PKCS1_MD5_SHA1: u16 = 0xff01;

#[repr(C)]
struct SSL_PRIVATE_KEY_METHOD {
    sign: unsafe extern "C" fn(
        ssl: *mut SSL,
        out: *mut u8,
        out_len: *mut size_t,
        max_out: size_t,
        signature_algorithm: u16,
        input: *const u8,
        in_len: size_t,
    ) -> c_int,
    decrypt: unsafe extern "C" fn(
        ssl: *mut SSL,
        out: *mut u8,
        out_len: *mut size_t,
        max_out: size_t,
        input: *const u8,
        in_len: size_t,
    ) -> c_int,
    complete: unsafe extern "C" fn(
        ssl: *mut SSL,
        out: *mut u8,
        out_len: *mut size_t,
        max_out: size_t,
    ) -> c_int,
}

unsafe extern "C" {
    fn SSL_CTX_set_private_key_method(ctx: *mut SSL_CTX, key_method: *const SSL_PRIVATE_KEY_METHOD);
}

static PRIVATE_KEY_METHOD: SSL_PRIVATE_KEY_METHOD = SSL_PRIVATE_KEY_METHOD {
    sign: bssl_sign,
    decrypt: bssl_decrypt,
    complete: bssl_complete,
};

/// One context's provider and certificates.
///
/// The builder uniquely owns the `SSL_CTX` until `build`, so `keys` is only
/// written then. Afterwards every connection on that context shares this vec
/// by shared reference.
struct CtxPrivateKeyData {
    provider: Arc<dyn ExternalKeyProvider>,
    keys: Vec<ExternalPrivateKey>,
}

fn ssl_key_index() -> Result<Index<Ssl, ExternalPrivateKey>, ErrorStack> {
    static INDEX: OnceLock<Index<Ssl, ExternalPrivateKey>> = OnceLock::new();
    if let Some(&idx) = INDEX.get() {
        return Ok(idx);
    }
    let idx = Ssl::new_ex_index()?;
    Ok(*INDEX.get_or_init(|| idx))
}

impl CtxPrivateKeyData {
    fn resolve_key(&self, ssl: *mut SSL) -> Option<ExternalPrivateKey> {
        if let Ok(idx) = ssl_key_index() {
            let key = unsafe { SslRef::from_ptr(ssl).ex_data(idx).cloned() };
            if let Some(key) = key {
                return Some(key);
            }
        }
        let cert_ptr = unsafe { SSL_get_certificate(ssl) };
        if !cert_ptr.is_null() {
            if let Some(key) = self
                .keys
                .iter()
                .find(|key| key.certificate().as_ptr() == cert_ptr)
            {
                return Some(key.clone());
            }
            // Pointer equality can miss re-parsed certificate copies; fall back to SKI.
            let cert = unsafe { X509Ref::from_ptr(cert_ptr) };
            if let Ok(ski) = PrivateKeyId::from_x509(cert)
                && let Some(key) = self.keys.iter().find(|key| *key.ski() == ski)
            {
                return Some(key.clone());
            }
        }
        if self.keys.len() == 1 {
            return Some(self.keys[0].clone());
        }
        None
    }
}

fn ctx_ex_index() -> Result<Index<SslContext, CtxPrivateKeyData>, ErrorStack> {
    static INDEX: OnceLock<Index<SslContext, CtxPrivateKeyData>> = OnceLock::new();
    if let Some(&idx) = INDEX.get() {
        return Ok(idx);
    }
    let idx = SslContext::new_ex_index()?;
    Ok(*INDEX.get_or_init(|| idx))
}

impl SslContextPrivateKeyExt for SslContextBuilder {
    fn set_external_key_provider(
        &mut self,
        provider: Arc<dyn ExternalKeyProvider>,
    ) -> anyhow::Result<()> {
        let idx = ctx_ex_index()?;
        self.set_ex_data(
            idx,
            CtxPrivateKeyData {
                provider,
                keys: Vec::new(),
            },
        );
        unsafe {
            SSL_CTX_set_private_key_method(self.as_ptr(), &PRIVATE_KEY_METHOD);
        }
        Ok(())
    }

    fn set_certificate_with_external_key(
        &mut self,
        leaf_cert: &X509Ref,
        private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()> {
        let key = ExternalPrivateKey::new(leaf_cert.to_owned(), private_key)?;
        let idx = ctx_ex_index()?;
        {
            let Some(data) = self.ex_data_mut(idx) else {
                return Err(anyhow::anyhow!("external private key provider is not set"));
            };
            if let Some(existing) = data.keys.iter_mut().find(|existing| {
                existing.certificate().as_ptr() == key.certificate().as_ptr()
                    || existing.ski() == key.ski()
            }) {
                *existing = key.clone();
            } else {
                data.keys.push(key.clone());
            }
        }
        self.set_certificate(key.certificate())?;
        unsafe {
            SSL_CTX_set_private_key_method(self.as_ptr(), &PRIVATE_KEY_METHOD);
        }
        Ok(())
    }
}

impl SslPrivateKeyExt for SslRef {
    fn set_certificate_with_external_key(
        &mut self,
        leaf_cert: &X509Ref,
        private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()> {
        let idx = ctx_ex_index()?;
        if self
            .ssl_context()
            .ex_data::<CtxPrivateKeyData>(idx)
            .is_none()
        {
            return Err(anyhow::anyhow!("external private key provider is not set"));
        }
        let key = ExternalPrivateKey::new(leaf_cert.to_owned(), private_key)?;
        let ssl_idx = ssl_key_index()?;
        self.set_certificate(key.certificate())
            .map_err(|e| anyhow::anyhow!("failed to set certificate: {e}"))?;
        self.set_ex_data(ssl_idx, key);
        Ok(())
    }
}

fn get_ctx_data<'a>(ssl: *mut SSL) -> Option<&'a CtxPrivateKeyData> {
    let idx = ctx_ex_index().ok()?;
    let ctx_ptr = unsafe { SSL_get_SSL_CTX(ssl) };
    if ctx_ptr.is_null() {
        return None;
    }
    let ctx = unsafe { SslContextRef::from_ptr(ctx_ptr) };
    ctx.ex_data(idx)
}

fn hash_md5_sha1(input: &[u8]) -> Result<[u8; 36], ErrorStack> {
    let md5 = hash::hash(MessageDigest::md5(), input)?;
    let sha1 = hash::hash(MessageDigest::sha1(), input)?;
    let mut out = [0u8; 36];
    out[..16].copy_from_slice(&md5);
    out[16..].copy_from_slice(&sha1);
    Ok(out)
}

unsafe extern "C" fn bssl_sign(
    ssl: *mut SSL,
    _out: *mut u8,
    _out_len: *mut size_t,
    max_out: size_t,
    signature_algorithm: u16,
    input: *const u8,
    in_len: size_t,
) -> c_int {
    let Some(data) = get_ctx_data(ssl) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };
    let Some(key) = data.resolve_key(ssl) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };
    let input = if in_len == 0 {
        &[]
    } else if input.is_null() {
        return SSL_PRIVATE_KEY_FAILURE;
    } else {
        unsafe { slice::from_raw_parts(input, in_len) }
    };

    let op = match signature_algorithm {
        SSL_SIGN_RSA_PKCS1_MD5_SHA1 => match hash_md5_sha1(input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Md5Sha1,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA1 => match hash::hash(MessageDigest::sha1(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha1,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA256 => match hash::hash(MessageDigest::sha256(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha256,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA384 => match hash::hash(MessageDigest::sha384(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha384,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA512 => match hash::hash(MessageDigest::sha512(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha512,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PSS_RSAE_SHA256 => match hash::hash(MessageDigest::sha256(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPss {
                    hash: SignHash::Sha256,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PSS_RSAE_SHA384 => match hash::hash(MessageDigest::sha384(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPss {
                    hash: SignHash::Sha384,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PSS_RSAE_SHA512 => match hash::hash(MessageDigest::sha512(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::RsaPss {
                    hash: SignHash::Sha512,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SHA1 => match hash::hash(MessageDigest::sha1(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha1,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SECP256R1_SHA256 => match hash::hash(MessageDigest::sha256(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha256,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SECP384R1_SHA384 => match hash::hash(MessageDigest::sha384(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha384,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SECP521R1_SHA512 => match hash::hash(MessageDigest::sha512(), input) {
            Ok(digest) => data.provider.start_sign(
                &key,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha512,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ED25519 => data
            .provider
            .start_sign(&key, SignRequest::Ed25519 { message: input }),
        SSL_SIGN_MLDSA44 => data.provider.start_sign(
            &key,
            SignRequest::MlDsa {
                param: MlDsaParam::MlDsa44,
                message: input,
            },
        ),
        SSL_SIGN_MLDSA65 => data.provider.start_sign(
            &key,
            SignRequest::MlDsa {
                param: MlDsaParam::MlDsa65,
                message: input,
            },
        ),
        SSL_SIGN_MLDSA87 => data.provider.start_sign(
            &key,
            SignRequest::MlDsa {
                param: MlDsaParam::MlDsa87,
                message: input,
            },
        ),
        _ => return SSL_PRIVATE_KEY_FAILURE,
    };

    let Ok(op) = op else {
        return SSL_PRIVATE_KEY_FAILURE;
    };

    match with_current_slot(|slot| slot.start(op, max_out)) {
        Some(Ok(())) => SSL_PRIVATE_KEY_RETRY,
        _ => SSL_PRIVATE_KEY_FAILURE,
    }
}

unsafe extern "C" fn bssl_decrypt(
    ssl: *mut SSL,
    _out: *mut u8,
    _out_len: *mut size_t,
    max_out: size_t,
    input: *const u8,
    in_len: size_t,
) -> c_int {
    let Some(data) = get_ctx_data(ssl) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };
    let Some(key) = data.resolve_key(ssl) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };
    if input.is_null() || in_len == 0 {
        return SSL_PRIVATE_KEY_FAILURE;
    }
    let ciphertext = unsafe { slice::from_raw_parts(input, in_len) };

    let Ok(op) = data.provider.start_decrypt(
        &key,
        DecryptRequest {
            padding: RsaDecryptPadding::None,
            ciphertext,
        },
    ) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };

    match with_current_slot(|slot| slot.start(op, max_out)) {
        Some(Ok(())) => SSL_PRIVATE_KEY_RETRY,
        _ => SSL_PRIVATE_KEY_FAILURE,
    }
}

unsafe extern "C" fn bssl_complete(
    _ssl: *mut SSL,
    out: *mut u8,
    out_len: *mut size_t,
    max_out: size_t,
) -> c_int {
    let Some(completed) = with_current_slot(|slot| {
        if slot.is_running() {
            None
        } else {
            slot.take_completed()
        }
    }) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };

    let Some(result) = completed else {
        return SSL_PRIVATE_KEY_RETRY;
    };

    match result {
        Ok(bytes) if bytes.len() <= max_out && !out.is_null() && !out_len.is_null() => {
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
                *out_len = bytes.len();
            }
            SSL_PRIVATE_KEY_SUCCESS
        }
        _ => SSL_PRIVATE_KEY_FAILURE,
    }
}
