/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! intel-ipsec-mb ML-DSA, loaded with `dlopen` and `RTLD_DEEPBIND`.
//!
//! One [`Session`] is owned by a single worker task. Contexts are not safe to
//! share across threads. `RTLD_DEEPBIND` keeps this library's AVX2 NTT symbols
//! (`ml_dsa_poly_ntt_*_avx2`) from binding to OpenSSL's copies.

use std::collections::HashMap;
use std::ffi::{CStr, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;

use crate::dylib::{self, Loaded};

const IPSEC_MB_VERSIONS: &[&str] = &[".3", ".2", ".1", ""];

const PUBKEY_44: usize = 1312;
const PRIVKEY_44: usize = 2560;
const SIG_44: usize = 2420;
const PUBKEY_65: usize = 1952;
const PRIVKEY_65: usize = 4032;
const SIG_65: usize = 3309;
const PUBKEY_87: usize = 2592;
const PRIVKEY_87: usize = 4896;
const SIG_87: usize = 4627;

/// ML-DSA parameter set. Discriminants match `IMB_ML_DSA_ALG`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum MlDsaLevel {
    MlDsa44 = 1,
    MlDsa65 = 2,
    MlDsa87 = 3,
}

impl MlDsaLevel {
    pub fn pubkey_len(self) -> usize {
        match self {
            Self::MlDsa44 => PUBKEY_44,
            Self::MlDsa65 => PUBKEY_65,
            Self::MlDsa87 => PUBKEY_87,
        }
    }

    pub fn privkey_len(self) -> usize {
        match self {
            Self::MlDsa44 => PRIVKEY_44,
            Self::MlDsa65 => PRIVKEY_65,
            Self::MlDsa87 => PRIVKEY_87,
        }
    }

    pub fn signature_len(self) -> usize {
        match self {
            Self::MlDsa44 => SIG_44,
            Self::MlDsa65 => SIG_65,
            Self::MlDsa87 => SIG_87,
        }
    }

    fn alg(self) -> i32 {
        self as i32
    }
}

/// Private key bytes passed into [`Session::sign`].
pub enum PrivateKeyBytes<'a> {
    /// 32-byte FIPS 204 seed (`xi`).
    Seed(&'a [u8; 32]),
    /// Expanded private key (`IMB_ML_DSA_*_PRIVKEY_BYTES`).
    Expanded(&'a [u8]),
}

#[derive(Clone, Copy)]
struct Fns {
    alloc_mb_mgr: unsafe extern "C" fn(u64) -> *mut c_void,
    free_mb_mgr: unsafe extern "C" fn(*mut c_void),
    init_mb_mgr_auto: unsafe extern "C" fn(*mut c_void, *mut c_void),
    imb_get_errno: unsafe extern "C" fn(*mut c_void) -> c_int,
    imb_get_strerror: unsafe extern "C" fn(c_int) -> *const libc::c_char,
    imb_ml_dsa_new: unsafe extern "C" fn(*mut c_void, i32, *mut *mut c_void) -> c_int,
    imb_ml_dsa_free: unsafe extern "C" fn(*mut c_void),
    imb_ml_dsa_keypair: unsafe extern "C" fn(
        *mut c_void,
        *mut u8,
        usize,
        *mut u8,
        usize,
        *const KeygenParams,
    ) -> c_int,
    imb_ml_dsa_set_privkey: unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int,
    imb_ml_dsa_pubkey_from_privkey:
        unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut u8, usize) -> c_int,
    imb_ml_dsa_sign: unsafe extern "C" fn(
        *mut c_void,
        *mut u8,
        *mut usize,
        *const u8,
        usize,
        *const c_void,
    ) -> c_int,
    imb_ml_dsa_verify: unsafe extern "C" fn(
        *mut c_void,
        *const u8,
        usize,
        *const u8,
        usize,
        *const c_void,
    ) -> c_int,
}

#[repr(C)]
struct KeygenParams {
    size: usize,
    xi_32: *const u8,
    xi_len: usize,
}

pub struct Engine {
    fns: Fns,
    // Owns the `dlopen` mapping. Sessions only keep copied function pointers.
    _lib: Loaded,
}

/// Worker-local ML-DSA contexts. Not safe to use from two tasks at once.
pub struct Session {
    fns: Fns,
    mgr: *mut c_void,
    cache: HashMap<CacheKey, *mut c_void>,
}

// One worker task owns the session and never shares the manager or contexts.
//
// SAFETY: the raw pointers are only used by `&mut self` methods on that task.
unsafe impl Send for Session {}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    level: u8,
    key: Vec<u8>,
}

impl Engine {
    pub fn open_session(&self) -> Option<Session> {
        Session::open(self.fns)
    }
}

pub fn engine() -> Option<&'static Engine> {
    static ENGINE: OnceLock<Option<Engine>> = OnceLock::new();
    ENGINE.get_or_init(load_engine).as_ref()
}

fn load_engine() -> Option<Engine> {
    let search = dylib::search("VEY_IPSEC_MB_SO", "libIPSec_MB", IPSEC_MB_VERSIONS);
    let symbols = [
        c"alloc_mb_mgr",
        c"free_mb_mgr",
        c"init_mb_mgr_auto",
        c"imb_get_errno",
        c"imb_get_strerror",
        c"imb_ml_dsa_new",
        c"imb_ml_dsa_free",
        c"imb_ml_dsa_keypair",
        c"imb_ml_dsa_set_privkey",
        c"imb_ml_dsa_pubkey_from_privkey",
        c"imb_ml_dsa_sign",
        c"imb_ml_dsa_verify",
    ];
    let lib = Loaded::open("VEY_IPSEC_MB_SO", &search, &symbols, true)?;
    macro_rules! sym {
        ($name:expr) => {
            lib.symbol($name)?
        };
    }
    let fns = Fns {
        alloc_mb_mgr: sym!(c"alloc_mb_mgr"),
        free_mb_mgr: sym!(c"free_mb_mgr"),
        init_mb_mgr_auto: sym!(c"init_mb_mgr_auto"),
        imb_get_errno: sym!(c"imb_get_errno"),
        imb_get_strerror: sym!(c"imb_get_strerror"),
        imb_ml_dsa_new: sym!(c"imb_ml_dsa_new"),
        imb_ml_dsa_free: sym!(c"imb_ml_dsa_free"),
        imb_ml_dsa_keypair: sym!(c"imb_ml_dsa_keypair"),
        imb_ml_dsa_set_privkey: sym!(c"imb_ml_dsa_set_privkey"),
        imb_ml_dsa_pubkey_from_privkey: sym!(c"imb_ml_dsa_pubkey_from_privkey"),
        imb_ml_dsa_sign: sym!(c"imb_ml_dsa_sign"),
        imb_ml_dsa_verify: sym!(c"imb_ml_dsa_verify"),
    };
    // Prove the manager's built-in KAT passes before advertising the engine.
    drop(Session::open(fns)?);
    Some(Engine { fns, _lib: lib })
}

impl Session {
    fn open(fns: Fns) -> Option<Self> {
        let mgr = unsafe { (fns.alloc_mb_mgr)(0) };
        if mgr.is_null() {
            log::warn!("intel-ipsec-mb alloc_mb_mgr failed");
            return None;
        }
        unsafe { (fns.init_mb_mgr_auto)(mgr, ptr::null_mut()) };
        let err = unsafe { (fns.imb_get_errno)(mgr) };
        if err != 0 {
            log::warn!("intel-ipsec-mb self-test failed ({})", strerror(fns, err));
            unsafe { (fns.free_mb_mgr)(mgr) };
            return None;
        }
        let mut session = Session {
            fns,
            mgr,
            cache: HashMap::new(),
        };
        if !session.symbol_probe() {
            log::warn!("intel-ipsec-mb ML-DSA sign/verify probe failed");
            return None;
        }
        Some(session)
    }

    /// One keygen, sign, and verify so a library that exports the symbols but
    /// disagrees with itself is rejected before any worker uses it.
    fn symbol_probe(&mut self) -> bool {
        let level = MlDsaLevel::MlDsa65;
        let seed = [0x42u8; 32];
        let mut ctx = ptr::null_mut();
        let rc = unsafe { (self.fns.imb_ml_dsa_new)(self.mgr, level.alg(), &mut ctx) };
        if rc != 0 || ctx.is_null() {
            return false;
        }
        let mut pk = vec![0u8; level.pubkey_len()];
        let mut sk = vec![0u8; level.privkey_len()];
        let params = KeygenParams {
            size: size_of::<KeygenParams>(),
            xi_32: seed.as_ptr(),
            xi_len: seed.len(),
        };
        let key_rc = unsafe {
            (self.fns.imb_ml_dsa_keypair)(
                ctx,
                pk.as_mut_ptr(),
                pk.len(),
                sk.as_mut_ptr(),
                sk.len(),
                &params,
            )
        };
        let message = b"vey-ipsec-mb-probe";
        let mut signature = vec![0u8; level.signature_len()];
        let mut sig_len = signature.len();
        let sign_rc = unsafe {
            (self.fns.imb_ml_dsa_sign)(
                ctx,
                signature.as_mut_ptr(),
                &mut sig_len,
                message.as_ptr(),
                message.len(),
                ptr::null(),
            )
        };
        if key_rc != 0 || sign_rc != 0 || sig_len > signature.len() {
            unsafe { (self.fns.imb_ml_dsa_free)(ctx) };
            return false;
        }
        let verify_rc = unsafe {
            (self.fns.imb_ml_dsa_verify)(
                ctx,
                message.as_ptr(),
                message.len(),
                signature.as_ptr(),
                sig_len,
                ptr::null(),
            )
        };
        unsafe { (self.fns.imb_ml_dsa_free)(ctx) };
        verify_rc == 0
    }

    /// Sign `message` with an empty ML-DSA context and a hedged randomizer.
    ///
    /// The derived public key must equal `public_key`. A mismatch leaves the
    /// cache unchanged so the caller can use another implementation.
    pub fn sign(
        &mut self,
        level: MlDsaLevel,
        private_key: PrivateKeyBytes<'_>,
        public_key: &[u8],
        message: &[u8],
        signature: &mut [u8],
    ) -> Option<usize> {
        if public_key.len() != level.pubkey_len() || signature.len() < level.signature_len() {
            return None;
        }
        let cache_key = cache_key(level, &private_key)?;
        let ctx = if let Some(ctx) = self.cache.get(&cache_key) {
            *ctx
        } else {
            let ctx = self.import(level, &private_key, public_key)?;
            self.cache.insert(cache_key, ctx);
            ctx
        };
        let mut sig_len = signature.len();
        let rc = unsafe {
            (self.fns.imb_ml_dsa_sign)(
                ctx,
                signature.as_mut_ptr(),
                &mut sig_len,
                message.as_ptr(),
                message.len(),
                ptr::null(),
            )
        };
        if rc != 0 || sig_len > signature.len() {
            return None;
        }
        Some(sig_len)
    }

    fn import(
        &mut self,
        level: MlDsaLevel,
        private_key: &PrivateKeyBytes<'_>,
        public_key: &[u8],
    ) -> Option<*mut c_void> {
        let mut ctx = ptr::null_mut();
        let rc = unsafe { (self.fns.imb_ml_dsa_new)(self.mgr, level.alg(), &mut ctx) };
        if rc != 0 || ctx.is_null() {
            return None;
        }
        let imported = match private_key {
            PrivateKeyBytes::Seed(seed) => self.import_seed(ctx, level, seed, public_key),
            PrivateKeyBytes::Expanded(sk) => self.import_expanded(ctx, level, sk, public_key),
        };
        if !imported {
            unsafe { (self.fns.imb_ml_dsa_free)(ctx) };
            return None;
        }
        Some(ctx)
    }

    fn import_seed(
        &self,
        ctx: *mut c_void,
        level: MlDsaLevel,
        seed: &[u8; 32],
        public_key: &[u8],
    ) -> bool {
        let mut pk = vec![0u8; level.pubkey_len()];
        let mut sk = vec![0u8; level.privkey_len()];
        let params = KeygenParams {
            size: size_of::<KeygenParams>(),
            xi_32: seed.as_ptr(),
            xi_len: seed.len(),
        };
        let rc = unsafe {
            (self.fns.imb_ml_dsa_keypair)(
                ctx,
                pk.as_mut_ptr(),
                pk.len(),
                sk.as_mut_ptr(),
                sk.len(),
                &params,
            )
        };
        rc == 0 && pk.as_slice() == public_key
    }

    fn import_expanded(
        &self,
        ctx: *mut c_void,
        level: MlDsaLevel,
        sk: &[u8],
        public_key: &[u8],
    ) -> bool {
        if sk.len() != level.privkey_len() {
            return false;
        }
        let rc = unsafe { (self.fns.imb_ml_dsa_set_privkey)(ctx, sk.as_ptr(), sk.len()) };
        if rc != 0 {
            return false;
        }
        let mut pk = vec![0u8; level.pubkey_len()];
        let rc = unsafe {
            (self.fns.imb_ml_dsa_pubkey_from_privkey)(
                ctx,
                sk.as_ptr(),
                sk.len(),
                pk.as_mut_ptr(),
                pk.len(),
            )
        };
        rc == 0 && pk.as_slice() == public_key
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for (_, ctx) in self.cache.drain() {
            unsafe { (self.fns.imb_ml_dsa_free)(ctx) };
        }
        if !self.mgr.is_null() {
            unsafe { (self.fns.free_mb_mgr)(self.mgr) };
        }
    }
}

fn cache_key(level: MlDsaLevel, private_key: &PrivateKeyBytes<'_>) -> Option<CacheKey> {
    let key = match private_key {
        PrivateKeyBytes::Seed(seed) => seed.to_vec(),
        PrivateKeyBytes::Expanded(sk) => {
            if sk.len() != level.privkey_len() {
                return None;
            }
            sk.to_vec()
        }
    };
    Some(CacheKey {
        level: level.alg() as u8,
        key,
    })
}

fn strerror(fns: Fns, err: c_int) -> String {
    let msg = unsafe { (fns.imb_get_strerror)(err) };
    if msg.is_null() {
        return format!("errno {err}");
    }
    unsafe { CStr::from_ptr(msg) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_when_so_path_is_configured() {
        if std::env::var_os("VEY_IPSEC_MB_SO").is_none() {
            return;
        }
        let engine = engine().expect("VEY_IPSEC_MB_SO should load libIPSec_MB");
        let mut session = engine.open_session().expect("self-test");
        let seed = [0x42u8; 32];
        let level = MlDsaLevel::MlDsa65;
        let mut ctx = ptr::null_mut();
        let rc = unsafe { (session.fns.imb_ml_dsa_new)(session.mgr, level.alg(), &mut ctx) };
        assert_eq!(rc, 0);
        let mut pk = vec![0u8; level.pubkey_len()];
        let mut sk = vec![0u8; level.privkey_len()];
        let params = KeygenParams {
            size: size_of::<KeygenParams>(),
            xi_32: seed.as_ptr(),
            xi_len: seed.len(),
        };
        let rc = unsafe {
            (session.fns.imb_ml_dsa_keypair)(
                ctx,
                pk.as_mut_ptr(),
                pk.len(),
                sk.as_mut_ptr(),
                sk.len(),
                &params,
            )
        };
        assert_eq!(rc, 0);
        unsafe { (session.fns.imb_ml_dsa_free)(ctx) };

        let mut signature = vec![0u8; level.signature_len()];
        let len = session
            .sign(
                level,
                PrivateKeyBytes::Seed(&seed),
                &pk,
                b"vey-ipsec-mb",
                &mut signature,
            )
            .expect("sign");
        signature.truncate(len);

        let mut verify_ctx = ptr::null_mut();
        let rc = unsafe { (session.fns.imb_ml_dsa_new)(session.mgr, level.alg(), &mut verify_ctx) };
        assert_eq!(rc, 0);
        let rc = unsafe { (session.fns.imb_ml_dsa_set_privkey)(verify_ctx, sk.as_ptr(), sk.len()) };
        assert_eq!(rc, 0);
        let message = b"vey-ipsec-mb";
        let rc = unsafe {
            (session.fns.imb_ml_dsa_verify)(
                verify_ctx,
                message.as_ptr(),
                message.len(),
                signature.as_ptr(),
                signature.len(),
                ptr::null(),
            )
        };
        unsafe { (session.fns.imb_ml_dsa_free)(verify_ctx) };
        assert_eq!(rc, 0);
    }
}
