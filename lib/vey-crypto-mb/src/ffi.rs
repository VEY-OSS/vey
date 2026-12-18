/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! `libcrypto_mb` symbols resolved with `dlopen`.

use std::os::raw::c_int;
use std::sync::OnceLock;

use openssl_sys::BIGNUM;

use crate::dylib::{self, Loaded};

pub type MbStatus = u32;

pub const MBX_STATUS_OK: MbStatus = 0;
pub const MBX_STATUS_UNSUPPORTED_ISA_ERR: MbStatus = 10;

pub const BATCH_SIZE: usize = 8;

pub(crate) type Ed25519SignComponent = [u8; 32];
pub(crate) type Ed25519PublicKey = [u8; 32];
pub(crate) type Ed25519PrivateKey = [u8; 32];

const CRYPTO_MB_VERSIONS: &[&str] = &[".13", ".12", ".11", ""];

struct Api {
    _lib: Loaded,
    mbx_get_cpu_features: unsafe extern "C" fn() -> u64,
    mbx_is_crypto_mb_applicable: unsafe extern "C" fn(u64) -> c_int,
    mbx_rsa_private_crt_ssl_mb8: unsafe extern "C" fn(
        *const *const u8,
        *const *mut u8,
        *const *const BIGNUM,
        *const *const BIGNUM,
        *const *const BIGNUM,
        *const *const BIGNUM,
        *const *const BIGNUM,
        c_int,
    ) -> MbStatus,
    mbx_nistp256_ecdsa_sign_ssl_mb8: EcdsaSign,
    mbx_nistp384_ecdsa_sign_ssl_mb8: EcdsaSign,
    mbx_nistp521_ecdsa_sign_ssl_mb8: EcdsaSign,
    mbx_ed25519_sign_mb8: unsafe extern "C" fn(
        *const *mut Ed25519SignComponent,
        *const *mut Ed25519SignComponent,
        *const *const u8,
        *const u32,
        *const *const Ed25519PrivateKey,
        *const *const Ed25519PublicKey,
    ) -> MbStatus,
    mbx_ed25519_public_key_mb8: unsafe extern "C" fn(
        *const *mut Ed25519PublicKey,
        *const *const Ed25519PrivateKey,
    ) -> MbStatus,
}

type EcdsaSign = unsafe extern "C" fn(
    *const *mut u8,
    *const *mut u8,
    *const *const u8,
    *const *const BIGNUM,
    *const *const BIGNUM,
    *mut u8,
) -> MbStatus;

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load_api).as_ref()
}

fn load_api() -> Option<Api> {
    let search = dylib::search("VEY_CRYPTO_MB_SO", "libcrypto_mb", CRYPTO_MB_VERSIONS);
    let symbols = [
        c"mbx_get_cpu_features",
        c"mbx_is_crypto_mb_applicable",
        c"mbx_rsa_private_crt_ssl_mb8",
        c"mbx_nistp256_ecdsa_sign_ssl_mb8",
        c"mbx_nistp384_ecdsa_sign_ssl_mb8",
        c"mbx_nistp521_ecdsa_sign_ssl_mb8",
        c"mbx_ed25519_sign_mb8",
        c"mbx_ed25519_public_key_mb8",
    ];
    let lib = Loaded::open("VEY_CRYPTO_MB_SO", &search, &symbols, false)?;
    macro_rules! sym {
        ($name:expr) => {
            lib.symbol($name)?
        };
    }
    Some(Api {
        mbx_get_cpu_features: sym!(c"mbx_get_cpu_features"),
        mbx_is_crypto_mb_applicable: sym!(c"mbx_is_crypto_mb_applicable"),
        mbx_rsa_private_crt_ssl_mb8: sym!(c"mbx_rsa_private_crt_ssl_mb8"),
        mbx_nistp256_ecdsa_sign_ssl_mb8: sym!(c"mbx_nistp256_ecdsa_sign_ssl_mb8"),
        mbx_nistp384_ecdsa_sign_ssl_mb8: sym!(c"mbx_nistp384_ecdsa_sign_ssl_mb8"),
        mbx_nistp521_ecdsa_sign_ssl_mb8: sym!(c"mbx_nistp521_ecdsa_sign_ssl_mb8"),
        mbx_ed25519_sign_mb8: sym!(c"mbx_ed25519_sign_mb8"),
        mbx_ed25519_public_key_mb8: sym!(c"mbx_ed25519_public_key_mb8"),
        _lib: lib,
    })
}

pub(crate) fn loaded() -> bool {
    api().is_some()
}

pub(crate) fn mbx_get_cpu_features() -> u64 {
    let Some(api) = api() else {
        return 0;
    };
    unsafe { (api.mbx_get_cpu_features)() }
}

pub(crate) fn mbx_is_crypto_mb_applicable(cpu_features: u64) -> c_int {
    let Some(api) = api() else {
        return 0;
    };
    unsafe { (api.mbx_is_crypto_mb_applicable)(cpu_features) }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mbx_rsa_private_crt_ssl_mb8(
    from_pa: *const *const u8,
    to_pa: *const *mut u8,
    p_pa: *const *const BIGNUM,
    q_pa: *const *const BIGNUM,
    dp_pa: *const *const BIGNUM,
    dq_pa: *const *const BIGNUM,
    iq_pa: *const *const BIGNUM,
    expected_rsa_bitsize: c_int,
) -> MbStatus {
    let Some(api) = api() else {
        return MBX_STATUS_UNSUPPORTED_ISA_ERR;
    };
    unsafe {
        (api.mbx_rsa_private_crt_ssl_mb8)(
            from_pa,
            to_pa,
            p_pa,
            q_pa,
            dp_pa,
            dq_pa,
            iq_pa,
            expected_rsa_bitsize,
        )
    }
}

pub(crate) fn mbx_nistp256_ecdsa_sign_ssl_mb8(
    pa_sign_r: *const *mut u8,
    pa_sign_s: *const *mut u8,
    pa_msg: *const *const u8,
    pa_eph_skey: *const *const BIGNUM,
    pa_reg_skey: *const *const BIGNUM,
    p_buffer: *mut u8,
) -> MbStatus {
    ecdsa_sign(
        api().map(|api| api.mbx_nistp256_ecdsa_sign_ssl_mb8),
        pa_sign_r,
        pa_sign_s,
        pa_msg,
        pa_eph_skey,
        pa_reg_skey,
        p_buffer,
    )
}

pub(crate) fn mbx_nistp384_ecdsa_sign_ssl_mb8(
    pa_sign_r: *const *mut u8,
    pa_sign_s: *const *mut u8,
    pa_msg: *const *const u8,
    pa_eph_skey: *const *const BIGNUM,
    pa_reg_skey: *const *const BIGNUM,
    p_buffer: *mut u8,
) -> MbStatus {
    ecdsa_sign(
        api().map(|api| api.mbx_nistp384_ecdsa_sign_ssl_mb8),
        pa_sign_r,
        pa_sign_s,
        pa_msg,
        pa_eph_skey,
        pa_reg_skey,
        p_buffer,
    )
}

pub(crate) fn mbx_nistp521_ecdsa_sign_ssl_mb8(
    pa_sign_r: *const *mut u8,
    pa_sign_s: *const *mut u8,
    pa_msg: *const *const u8,
    pa_eph_skey: *const *const BIGNUM,
    pa_reg_skey: *const *const BIGNUM,
    p_buffer: *mut u8,
) -> MbStatus {
    ecdsa_sign(
        api().map(|api| api.mbx_nistp521_ecdsa_sign_ssl_mb8),
        pa_sign_r,
        pa_sign_s,
        pa_msg,
        pa_eph_skey,
        pa_reg_skey,
        p_buffer,
    )
}

fn ecdsa_sign(
    func: Option<EcdsaSign>,
    pa_sign_r: *const *mut u8,
    pa_sign_s: *const *mut u8,
    pa_msg: *const *const u8,
    pa_eph_skey: *const *const BIGNUM,
    pa_reg_skey: *const *const BIGNUM,
    p_buffer: *mut u8,
) -> MbStatus {
    let Some(func) = func else {
        return MBX_STATUS_UNSUPPORTED_ISA_ERR;
    };
    unsafe {
        func(
            pa_sign_r,
            pa_sign_s,
            pa_msg,
            pa_eph_skey,
            pa_reg_skey,
            p_buffer,
        )
    }
}

pub(crate) fn mbx_ed25519_sign_mb8(
    pa_sign_r: *const *mut Ed25519SignComponent,
    pa_sign_s: *const *mut Ed25519SignComponent,
    pa_msg: *const *const u8,
    msg_len: *const u32,
    pa_private_key: *const *const Ed25519PrivateKey,
    pa_public_key: *const *const Ed25519PublicKey,
) -> MbStatus {
    let Some(api) = api() else {
        return MBX_STATUS_UNSUPPORTED_ISA_ERR;
    };
    unsafe {
        (api.mbx_ed25519_sign_mb8)(
            pa_sign_r,
            pa_sign_s,
            pa_msg,
            msg_len,
            pa_private_key,
            pa_public_key,
        )
    }
}

pub(crate) fn mbx_ed25519_public_key_mb8(
    pa_public_key: *const *mut Ed25519PublicKey,
    pa_private_key: *const *const Ed25519PrivateKey,
) -> MbStatus {
    let Some(api) = api() else {
        return MBX_STATUS_UNSUPPORTED_ISA_ERR;
    };
    unsafe { (api.mbx_ed25519_public_key_mb8)(pa_public_key, pa_private_key) }
}

#[inline]
pub(crate) fn mbx_get_sts(status: MbStatus, index: usize) -> MbStatus {
    (status >> (index * 4)) & 0xF
}
