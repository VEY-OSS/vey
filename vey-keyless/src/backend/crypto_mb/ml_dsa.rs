/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! ML-DSA via intel-ipsec-mb. One session per worker. OpenSSL remains the
//! fallback when the library, the seed, or the public key does not match.

use std::sync::OnceLock;

use openssl::pkey::{MlDsaParam, PKey, Private};
use openssl::sign::Verifier;
use tokio::sync::mpsc;

use vey_crypto_mb::{IpsecMbSession, MlDsaLevel, PrivateKeyBytes};

use super::process_openssl;
use crate::backend::DispatchedKeylessRequest;
use crate::protocol::{KeylessAction, KeylessDataResponse, KeylessResponse};

/// Load `libIPSec_MB` and check it against OpenSSL. Call once at process start.
pub(super) fn prepare() {
    let _ = ready();
}

pub(super) async fn run(mut receiver: mpsc::Receiver<DispatchedKeylessRequest>) {
    let mut session = ready_session();
    while let Some(req) = receiver.recv().await {
        if let Some(session) = session.as_mut()
            && let Some(rsp) = sign(session, &req)
        {
            let _ = req.rsp_sender.send(req.inner.build_response(rsp)).await;
            continue;
        }
        process_openssl(req).await;
    }
}

fn ready_session() -> Option<IpsecMbSession> {
    if !ready() {
        return None;
    }
    vey_crypto_mb::ipsec_mb_engine()?.open_session()
}

fn ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        let Some(engine) = vey_crypto_mb::ipsec_mb_engine() else {
            log::warn!(
                "libIPSec_MB was not loaded; ML-DSA stays on OpenSSL. \
                 Install libIPSec_MB so ldconfig can see it, or set VEY_IPSEC_MB_SO"
            );
            return false;
        };
        match cross_check(engine) {
            Some(true) => true,
            Some(false) => {
                log::warn!("intel-ipsec-mb ML-DSA did not match OpenSSL; ML-DSA stays on OpenSSL");
                false
            }
            None => {
                log::warn!("intel-ipsec-mb ML-DSA session failed to start");
                false
            }
        }
    })
}

fn cross_check(engine: &vey_crypto_mb::IpsecMbEngine) -> Option<bool> {
    let mut session = engine.open_session()?;
    let seed = [0x42u8; 32];
    let key = PKey::ml_dsa_from_seed(MlDsaParam::MlDsa65, &seed).ok()?;
    let public_key = key.raw_public_key().ok()?;
    let mut signature = vec![0u8; MlDsaParam::MlDsa65.signature_len()];
    let message = b"vey-ipsec-mb-kat";
    let Some(len) = session.sign(
        MlDsaLevel::MlDsa65,
        PrivateKeyBytes::Seed(&seed),
        &public_key,
        message,
        &mut signature,
    ) else {
        return Some(false);
    };
    signature.truncate(len);
    let mut verifier = Verifier::new_without_digest(&key).ok()?;
    Some(
        verifier
            .verify_oneshot(&signature, message)
            .unwrap_or(false),
    )
}

fn sign(session: &mut IpsecMbSession, req: &DispatchedKeylessRequest) -> Option<KeylessResponse> {
    let KeylessAction::MlDsaSign(param) = req.inner.inner.action else {
        return None;
    };
    let level = level_of(param);
    let public_key = req.key.raw_public_key().ok()?;
    let material = private_material(&req.key)?;
    let private_key = private_key_bytes(&material);
    let mut signature = vec![0u8; level.signature_len()];
    let len = session.sign(
        level,
        private_key,
        &public_key,
        req.inner.inner.payload.as_ref(),
        &mut signature,
    )?;
    signature.truncate(len);
    req.inner.stats.add_passed();
    Some(KeylessResponse::Data(KeylessDataResponse::with_payload(
        req.inner.inner.id,
        signature,
    )))
}

enum OwnedKey {
    Seed([u8; 32]),
    #[cfg(any(boringssl, awslc))]
    Expanded(Vec<u8>),
}

fn level_of(param: MlDsaParam) -> MlDsaLevel {
    match param {
        MlDsaParam::MlDsa44 => MlDsaLevel::MlDsa44,
        MlDsaParam::MlDsa65 => MlDsaLevel::MlDsa65,
        MlDsaParam::MlDsa87 => MlDsaLevel::MlDsa87,
    }
}

#[cfg(ossl350)]
fn private_material(key: &PKey<Private>) -> Option<OwnedKey> {
    let mut seed = [0u8; 32];
    if key.seed_into(&mut seed).ok() == Some(32) {
        Some(OwnedKey::Seed(seed))
    } else {
        None
    }
}

#[cfg(any(boringssl, awslc))]
fn private_material(key: &PKey<Private>) -> Option<OwnedKey> {
    let raw = key.raw_private_key().ok()?;
    if raw.len() == 32 {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&raw);
        return Some(OwnedKey::Seed(seed));
    }
    if matches!(raw.len(), 2560 | 4032 | 4896) {
        return Some(OwnedKey::Expanded(raw));
    }
    None
}

#[cfg(ossl350)]
fn private_key_bytes(material: &OwnedKey) -> PrivateKeyBytes<'_> {
    match material {
        OwnedKey::Seed(seed) => PrivateKeyBytes::Seed(seed),
    }
}

#[cfg(any(boringssl, awslc))]
fn private_key_bytes(material: &OwnedKey) -> PrivateKeyBytes<'_> {
    match material {
        OwnedKey::Seed(seed) => PrivateKeyBytes::Seed(seed),
        OwnedKey::Expanded(sk) => PrivateKeyBytes::Expanded(sk),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ipsec_signature_verifies_with_openssl_when_so_is_configured() {
        if std::env::var_os("VEY_IPSEC_MB_SO").is_none() {
            return;
        }
        let engine = vey_crypto_mb::ipsec_mb_engine().expect("VEY_IPSEC_MB_SO should load");
        assert_eq!(super::cross_check(engine), Some(true));
    }
}
