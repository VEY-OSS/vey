/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::ptr;
use std::slice;
use std::sync::{Arc, OnceLock, RwLock};

use libc::{c_int, size_t};
use openssl::error::ErrorStack;
use openssl::ex_data::Index;
use openssl::foreign_types::ForeignTypeRef;
use openssl::hash::{self, MessageDigest};
use openssl::ssl::{SslContext, SslContextBuilder, SslContextRef};
use openssl::x509::X509Ref;
use openssl_sys::{SSL, SSL_CTX, SSL_get_SSL_CTX, SSL_get_certificate};

use super::slot::with_current_slot;
use super::{
    DecryptRequest, MlDsaParam, PrivateKeyId, PrivateKeyProvider, RsaDecryptPadding, SignHash,
    SignRequest,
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

struct CtxPrivateKeyData {
    provider: Arc<dyn PrivateKeyProvider>,
    keys: RwLock<Vec<([u8; 20], PrivateKeyId)>>,
}

impl CtxPrivateKeyData {
    fn resolve_key_id(&self, ssl: *mut SSL) -> Option<PrivateKeyId> {
        let cert_ptr = unsafe { SSL_get_certificate(ssl) };
        let cert_ski = if !cert_ptr.is_null() {
            let cert = unsafe { X509Ref::from_ptr(cert_ptr) };
            PrivateKeyId::from_x509(cert).ok()
        } else {
            None
        };

        let keys = self.keys.read().ok()?;
        if let Some(ski) = &cert_ski
            && let Some((_, id)) = keys.iter().find(|(k, _)| k == &ski.ski)
        {
            return Some(id.clone());
        }
        if keys.len() == 1 {
            return Some(keys[0].1.clone());
        }
        cert_ski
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

pub(super) fn set_private_key_provider(
    ssl_builder: &mut SslContextBuilder,
    provider: Arc<dyn PrivateKeyProvider>,
) -> Result<(), ErrorStack> {
    let idx = ctx_ex_index()?;
    ssl_builder.set_ex_data(
        idx,
        CtxPrivateKeyData {
            provider,
            keys: RwLock::new(Vec::new()),
        },
    );
    unsafe {
        SSL_CTX_set_private_key_method(ssl_builder.as_ptr(), &PRIVATE_KEY_METHOD);
    }
    Ok(())
}

pub(super) fn set_external_certificate(
    ssl_builder: &mut SslContextBuilder,
    leaf_cert: &X509Ref,
    key_id: PrivateKeyId,
) -> Result<(), ErrorStack> {
    let idx = ctx_ex_index()?;
    let cert_ski = PrivateKeyId::from_x509(leaf_cert)?;
    {
        let ctx = unsafe { SslContextRef::from_ptr(ssl_builder.as_ptr()) };
        let Some(data) = ctx.ex_data(idx) else {
            return Err(ErrorStack::get());
        };
        if let Ok(mut keys) = data.keys.write() {
            if let Some((_, existing)) = keys.iter_mut().find(|(k, _)| k == &cert_ski.ski) {
                *existing = key_id;
            } else {
                keys.push((cert_ski.ski, key_id));
            }
        }
    }
    ssl_builder.set_certificate(leaf_cert)?;
    unsafe {
        SSL_CTX_set_private_key_method(ssl_builder.as_ptr(), &PRIVATE_KEY_METHOD);
    }
    Ok(())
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
    let Some(key_id) = data.resolve_key_id(ssl) else {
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
                &key_id,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Md5Sha1,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA1 => match hash::hash(MessageDigest::sha1(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha1,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA256 => match hash::hash(MessageDigest::sha256(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha256,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA384 => match hash::hash(MessageDigest::sha384(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha384,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PKCS1_SHA512 => match hash::hash(MessageDigest::sha512(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPkcs1 {
                    hash: SignHash::Sha512,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PSS_RSAE_SHA256 => match hash::hash(MessageDigest::sha256(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPss {
                    hash: SignHash::Sha256,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PSS_RSAE_SHA384 => match hash::hash(MessageDigest::sha384(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPss {
                    hash: SignHash::Sha384,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_RSA_PSS_RSAE_SHA512 => match hash::hash(MessageDigest::sha512(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::RsaPss {
                    hash: SignHash::Sha512,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SHA1 => match hash::hash(MessageDigest::sha1(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha1,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SECP256R1_SHA256 => match hash::hash(MessageDigest::sha256(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha256,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SECP384R1_SHA384 => match hash::hash(MessageDigest::sha384(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha384,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ECDSA_SECP521R1_SHA512 => match hash::hash(MessageDigest::sha512(), input) {
            Ok(digest) => data.provider.start_sign(
                &key_id,
                SignRequest::Ecdsa {
                    hash: SignHash::Sha512,
                    digest: &digest,
                },
            ),
            Err(_) => return SSL_PRIVATE_KEY_FAILURE,
        },
        SSL_SIGN_ED25519 => data
            .provider
            .start_sign(&key_id, SignRequest::Ed25519 { message: input }),
        SSL_SIGN_MLDSA44 => data.provider.start_sign(
            &key_id,
            SignRequest::MlDsa {
                param: MlDsaParam::MlDsa44,
                message: input,
            },
        ),
        SSL_SIGN_MLDSA65 => data.provider.start_sign(
            &key_id,
            SignRequest::MlDsa {
                param: MlDsaParam::MlDsa65,
                message: input,
            },
        ),
        SSL_SIGN_MLDSA87 => data.provider.start_sign(
            &key_id,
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
    let Some(key_id) = data.resolve_key_id(ssl) else {
        return SSL_PRIVATE_KEY_FAILURE;
    };
    if input.is_null() || in_len == 0 {
        return SSL_PRIVATE_KEY_FAILURE;
    }
    let ciphertext = unsafe { slice::from_raw_parts(input, in_len) };

    let Ok(op) = data.provider.start_decrypt(
        &key_id,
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
