/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use log::warn;
use openssl::md::{Md, MdRef};
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::pkey_ctx::PkeyCtx;
use openssl::rsa::Padding;
use openssl::sign::{RsaPssSaltlen, Signer};

use vey_keyless_protocol::{KeylessOpCode, KeylessRequestBuilder, KeylessServerError};
use vey_openssl::{
    DecryptRequest, ExternalKeyProvider, ExternalPrivateKey, MlDsaParam, PrivateKeyId,
    PrivateKeyOperation, RsaDecryptPadding, SignHash, SignRequest,
};

use crate::KeylessClient;
use crate::error::KeylessClientError;

/// `ExternalKeyProvider` backed by a Cloudflare Keyless client.
///
/// A local private key, when present, is carried on [`ExternalPrivateKey`] and
/// used only after the remote operation fails.
pub struct KeylessExternalKeyProvider {
    client: KeylessClient,
}

impl KeylessExternalKeyProvider {
    pub fn new(client: KeylessClient) -> Self {
        KeylessExternalKeyProvider { client }
    }

    #[inline]
    pub fn client(&self) -> &KeylessClient {
        &self.client
    }

    fn start_remote_or_fallback(
        &self,
        key_id: &PrivateKeyId,
        opcode: KeylessOpCode,
        payload: &[u8],
        local_key: Option<PKey<Private>>,
        make_local_op: impl FnOnce() -> LocalKeyOp,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        let req = match KeylessRequestBuilder::with_ski(key_id.as_bytes(), opcode).build(payload) {
            Ok(req) => req,
            Err(e) => {
                if let Some(key) = local_key {
                    warn!("failed to encode keyless request ({e}), falling back to local key");
                    return Ok(Box::new(ReadyPrivateKeyOp::new(
                        make_local_op().execute(&key),
                    )));
                }
                return Err(io::Error::other(e));
            }
        };

        let fallback = local_key.map(|key| (key, make_local_op()));
        let client = self.client.clone();
        Ok(Box::new(KeylessPrivateKeyOp {
            fut: Box::pin(async move {
                match client.request(req).await {
                    Ok(bytes) => Ok(bytes),
                    Err(e) => {
                        if let Some((key, op)) = fallback {
                            warn!("keyless request failed ({e}), falling back to local key");
                            op.execute(&key)
                        } else {
                            Err(map_keyless_error(e))
                        }
                    }
                }
            }),
        }))
    }
}

impl ExternalKeyProvider for KeylessExternalKeyProvider {
    fn start_sign(
        &self,
        key: &ExternalPrivateKey,
        req: SignRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        let local_key = key.private_key().cloned();
        let (opcode, payload) = match req {
            SignRequest::RsaPkcs1 { hash, digest } => (rsa_pkcs1_opcode(hash), digest),
            SignRequest::RsaPss { hash, digest } => match rsa_pss_opcode(hash) {
                Ok(opcode) => (opcode, digest),
                Err(e) => {
                    if let Some(key) = local_key {
                        warn!("keyless sign unsupported ({e}), falling back to local key");
                        return Ok(Box::new(ReadyPrivateKeyOp::new(
                            LocalKeyOp::from_sign(req).execute(&key),
                        )));
                    }
                    return Err(e);
                }
            },
            SignRequest::Ecdsa { hash, digest } => (ecdsa_opcode(hash), digest),
            SignRequest::Ed25519 { message } => (KeylessOpCode::Ed25519Sign, message),
            SignRequest::MlDsa { param, message } => (mldsa_opcode(param), message),
        };
        self.start_remote_or_fallback(key.ski(), opcode, payload, local_key, || {
            LocalKeyOp::from_sign(req)
        })
    }

    fn start_decrypt(
        &self,
        key: &ExternalPrivateKey,
        req: DecryptRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        let local_key = key.private_key().cloned();
        let opcode = match req.padding {
            RsaDecryptPadding::Pkcs1 => KeylessOpCode::RsaDecrypt,
            RsaDecryptPadding::None => KeylessOpCode::RsaDecryptRaw,
        };
        self.start_remote_or_fallback(key.ski(), opcode, req.ciphertext, local_key, || {
            LocalKeyOp::from_decrypt(req)
        })
    }
}

struct KeylessPrivateKeyOp {
    fut: Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send>>,
}

impl PrivateKeyOperation for KeylessPrivateKeyOp {
    fn poll_complete(&mut self, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>> {
        match self.fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(res) => Poll::Ready(write_output(res, out)),
        }
    }
}

struct ReadyPrivateKeyOp {
    result: Option<io::Result<Vec<u8>>>,
}

impl ReadyPrivateKeyOp {
    fn new(result: io::Result<Vec<u8>>) -> Self {
        ReadyPrivateKeyOp {
            result: Some(result),
        }
    }
}

impl PrivateKeyOperation for ReadyPrivateKeyOp {
    fn poll_complete(&mut self, _cx: &mut Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>> {
        let res = self.result.take().unwrap_or_else(|| {
            Err(io::Error::other(
                "keyless operation polled after completion",
            ))
        });
        Poll::Ready(write_output(res, out))
    }
}

fn write_output(res: io::Result<Vec<u8>>, out: &mut [u8]) -> io::Result<usize> {
    let bytes = res?;
    if bytes.len() > out.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "keyless response is larger than the output buffer",
        ));
    }
    out[..bytes.len()].copy_from_slice(&bytes);
    Ok(bytes.len())
}

enum LocalKeyOp {
    RsaPkcs1 {
        hash: SignHash,
        digest: Vec<u8>,
    },
    RsaPss {
        hash: SignHash,
        digest: Vec<u8>,
    },
    Ecdsa {
        hash: SignHash,
        digest: Vec<u8>,
    },
    Ed25519 {
        message: Vec<u8>,
    },
    MlDsa {
        param: MlDsaParam,
        message: Vec<u8>,
    },
    Decrypt {
        padding: RsaDecryptPadding,
        ciphertext: Vec<u8>,
    },
}

impl LocalKeyOp {
    fn from_sign(req: SignRequest<'_>) -> Self {
        match req {
            SignRequest::RsaPkcs1 { hash, digest } => LocalKeyOp::RsaPkcs1 {
                hash,
                digest: digest.to_vec(),
            },
            SignRequest::RsaPss { hash, digest } => LocalKeyOp::RsaPss {
                hash,
                digest: digest.to_vec(),
            },
            SignRequest::Ecdsa { hash, digest } => LocalKeyOp::Ecdsa {
                hash,
                digest: digest.to_vec(),
            },
            SignRequest::Ed25519 { message } => LocalKeyOp::Ed25519 {
                message: message.to_vec(),
            },
            SignRequest::MlDsa { param, message } => LocalKeyOp::MlDsa {
                param,
                message: message.to_vec(),
            },
        }
    }

    fn from_decrypt(req: DecryptRequest<'_>) -> Self {
        LocalKeyOp::Decrypt {
            padding: req.padding,
            ciphertext: req.ciphertext.to_vec(),
        }
    }

    fn execute(&self, key: &PKey<Private>) -> io::Result<Vec<u8>> {
        match self {
            LocalKeyOp::RsaPkcs1 { hash, digest } => {
                let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
                ctx.sign_init().map_err(io::Error::other)?;
                ctx.set_signature_md(sign_hash_to_md(*hash)?)
                    .map_err(io::Error::other)?;
                ctx.set_rsa_padding(Padding::PKCS1)
                    .map_err(io::Error::other)?;
                let mut out = vec![0u8; key.size()];
                let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
                out.truncate(len);
                Ok(out)
            }
            LocalKeyOp::RsaPss { hash, digest } => {
                let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
                ctx.sign_init().map_err(io::Error::other)?;
                ctx.set_signature_md(sign_hash_to_md(*hash)?)
                    .map_err(io::Error::other)?;
                ctx.set_rsa_padding(Padding::PKCS1_PSS)
                    .map_err(io::Error::other)?;
                ctx.set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                    .map_err(io::Error::other)?;
                let mut out = vec![0u8; key.size()];
                let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
                out.truncate(len);
                Ok(out)
            }
            LocalKeyOp::Ecdsa { hash, digest } => {
                let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
                ctx.sign_init().map_err(io::Error::other)?;
                ctx.set_signature_md(sign_hash_to_md(*hash)?)
                    .map_err(io::Error::other)?;
                let mut out = vec![0u8; key.size()];
                let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
                out.truncate(len);
                Ok(out)
            }
            LocalKeyOp::Ed25519 { message } => {
                let mut signer = Signer::new_without_digest(key).map_err(io::Error::other)?;
                let mut out = vec![0u8; key.size()];
                let len = signer
                    .sign_oneshot(&mut out, message)
                    .map_err(io::Error::other)?;
                out.truncate(len);
                Ok(out)
            }
            LocalKeyOp::MlDsa { param, message } => {
                let mut signer = Signer::new_without_digest(key).map_err(io::Error::other)?;
                let mut out = vec![0u8; key.size().max(ml_dsa_signature_len(*param))];
                let len = signer
                    .sign_oneshot(&mut out, message)
                    .map_err(io::Error::other)?;
                out.truncate(len);
                Ok(out)
            }
            LocalKeyOp::Decrypt {
                padding,
                ciphertext,
            } => {
                let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
                ctx.decrypt_init().map_err(io::Error::other)?;
                let pad = match padding {
                    RsaDecryptPadding::Pkcs1 => Padding::PKCS1,
                    RsaDecryptPadding::None => Padding::NONE,
                };
                ctx.set_rsa_padding(pad).map_err(io::Error::other)?;
                let mut out = vec![0u8; key.size()];
                let len = ctx.decrypt(ciphertext, Some(&mut out)).map_err(|e| {
                    // Surface PKCS#1 decrypt failures as InvalidData so OpenSSL's
                    // TLS 1.2 RSA path can apply RFC 5246 §7.4.7.1 random-PMS fallback.
                    io::Error::new(io::ErrorKind::InvalidData, e)
                })?;
                out.truncate(len);
                Ok(out)
            }
        }
    }
}

fn map_keyless_error(err: KeylessClientError) -> io::Error {
    match err {
        KeylessClientError::ServerError(KeylessServerError::CryptographyFailure) => {
            io::Error::new(io::ErrorKind::InvalidData, err)
        }
        other => io::Error::other(other),
    }
}

fn sign_hash_to_md(hash: SignHash) -> io::Result<&'static MdRef> {
    let nid = match hash {
        SignHash::Md5Sha1 => Nid::MD5_SHA1,
        SignHash::Sha1 => Nid::SHA1,
        SignHash::Sha224 => Nid::SHA224,
        SignHash::Sha256 => Nid::SHA256,
        SignHash::Sha384 => Nid::SHA384,
        SignHash::Sha512 => Nid::SHA512,
    };
    Md::from_nid(nid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "unsupported digest"))
}

fn ml_dsa_signature_len(param: MlDsaParam) -> usize {
    match param {
        MlDsaParam::MlDsa44 => 2420,
        MlDsaParam::MlDsa65 => 3309,
        MlDsaParam::MlDsa87 => 4627,
    }
}

fn rsa_pkcs1_opcode(hash: SignHash) -> KeylessOpCode {
    match hash {
        SignHash::Md5Sha1 => KeylessOpCode::RsaSignMd5Sha1,
        SignHash::Sha1 => KeylessOpCode::RsaSignSha1,
        SignHash::Sha224 => KeylessOpCode::RsaSignSha224,
        SignHash::Sha256 => KeylessOpCode::RsaSignSha256,
        SignHash::Sha384 => KeylessOpCode::RsaSignSha384,
        SignHash::Sha512 => KeylessOpCode::RsaSignSha512,
    }
}

fn rsa_pss_opcode(hash: SignHash) -> io::Result<KeylessOpCode> {
    match hash {
        SignHash::Sha256 => Ok(KeylessOpCode::RsaPssSignSha256),
        SignHash::Sha384 => Ok(KeylessOpCode::RsaPssSignSha384),
        SignHash::Sha512 => Ok(KeylessOpCode::RsaPssSignSha512),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported RSA-PSS hash for keyless",
        )),
    }
}

fn ecdsa_opcode(hash: SignHash) -> KeylessOpCode {
    match hash {
        SignHash::Md5Sha1 => KeylessOpCode::EcdsaSignMd5Sha1,
        SignHash::Sha1 => KeylessOpCode::EcdsaSignSha1,
        SignHash::Sha224 => KeylessOpCode::EcdsaSignSha224,
        SignHash::Sha256 => KeylessOpCode::EcdsaSignSha256,
        SignHash::Sha384 => KeylessOpCode::EcdsaSignSha384,
        SignHash::Sha512 => KeylessOpCode::EcdsaSignSha512,
    }
}

fn mldsa_opcode(param: MlDsaParam) -> KeylessOpCode {
    match param {
        MlDsaParam::MlDsa44 => KeylessOpCode::MlDsa44Sign,
        MlDsaParam::MlDsa65 => KeylessOpCode::MlDsa65Sign,
        MlDsaParam::MlDsa87 => KeylessOpCode::MlDsa87Sign,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cryptography_failure_maps_to_invalid_data() {
        let err = map_keyless_error(KeylessClientError::ServerError(
            KeylessServerError::CryptographyFailure,
        ));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn other_server_errors_stay_other() {
        let err = map_keyless_error(KeylessClientError::ServerError(
            KeylessServerError::KeyNotFound,
        ));
        assert_eq!(err.kind(), io::ErrorKind::Other);
    }
}
