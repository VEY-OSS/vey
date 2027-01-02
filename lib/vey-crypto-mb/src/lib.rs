/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! High-level helpers around Intel `crypto_mb` multi-buffer primitives.
//!
//! Supported only on Linux `x86_64`. The shared libraries are loaded at runtime.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::sync::OnceLock;

mod dylib;
mod ecdsa;
mod ed25519;
mod ffi;
mod ipsec_mb;
mod openssl_ffi;
mod rsa;

pub use ipsec_mb::{
    Engine as IpsecMbEngine, MlDsaLevel, PrivateKeyBytes, Session as IpsecMbSession,
};

pub use ecdsa::{
    EcdsaP256Slot, EcdsaP384Slot, EcdsaP521Slot, EcdsaSlot, MAX_FIELD_LEN as ECDSA_MAX_FIELD_LEN,
    P256_FIELD_LEN as ECDSA_P256_FIELD_LEN, P384_FIELD_LEN as ECDSA_P384_FIELD_LEN,
    P521_FIELD_LEN as ECDSA_P521_FIELD_LEN, sign_mb8 as ecdsa_sign_mb8,
};
pub use ed25519::{
    Ed25519Slot, is_applicable as ed25519_is_applicable, sign_mb8 as ed25519_sign_mb8,
};
pub use rsa::{
    MAX_RSA_LEN as RSA_MAX_LEN, PreparedKind as RsaPreparedKind, RSA_2K_LEN, RSA_3K_LEN,
    RSA_4K_LEN, Rsa2kSlot, Rsa3kSlot, Rsa4kSlot, RsaSlot, has_crt_params, private_crt_mb8,
    rsa_from_pkey,
};

pub const BATCH_SIZE: usize = ffi::BATCH_SIZE;
pub const MBX_STATUS_OK: MbStatus = ffi::MBX_STATUS_OK;
pub const MBX_STATUS_UNSUPPORTED_ISA_ERR: MbStatus = ffi::MBX_STATUS_UNSUPPORTED_ISA_ERR;
pub type MbStatus = ffi::MbStatus;

/// Open `libcrypto_mb` and `libIPSec_MB` and run the checks that decide
/// whether each path can be used.
///
/// Call this once while the process starts. Later calls reuse the result.
pub fn load() {
    let _ = is_applicable();
    let _ = ed25519_is_applicable();
    let _ = ipsec_mb_engine();
}

/// Returns whether `libcrypto_mb` loaded and can run on this CPU.
///
/// The library is opened at runtime from `VEY_CRYPTO_MB_SO` or `ldconfig -p`.
/// Calling multi-buffer kernels without a supported ISA (for example AVX-512
/// IFMA or AVX2-IFMA) may raise SIGILL.
///
/// Logs a warning once when the library is missing or not applicable.
pub fn is_applicable() -> bool {
    static APPLICABLE: OnceLock<bool> = OnceLock::new();
    *APPLICABLE.get_or_init(|| {
        if !ffi::loaded() {
            log::warn!(
                "libcrypto_mb was not loaded; multi-buffer kernels will not be used. \
                 Install libcrypto_mb so ldconfig can see it, or set VEY_CRYPTO_MB_SO"
            );
            return false;
        }
        let features = ffi::mbx_get_cpu_features();
        let ok = ffi::mbx_is_crypto_mb_applicable(features) != 0;
        if !ok {
            log::warn!(
                "crypto_mb is not applicable on this CPU (missing supported ISA); \
                 multi-buffer kernels will not be used"
            );
        }
        ok
    })
}

/// Loaded intel-ipsec-mb ML-DSA engine, if `libIPSec_MB` exports it.
///
/// `VEY_IPSEC_MB_SO` is tried first, then `ldconfig -p`. The library is opened
/// with `RTLD_DEEPBIND` so its NTT symbols stay separate from OpenSSL.
pub fn ipsec_mb_engine() -> Option<&'static IpsecMbEngine> {
    ipsec_mb::engine()
}

pub fn status_ok(status: MbStatus) -> bool {
    status == MBX_STATUS_OK
}
