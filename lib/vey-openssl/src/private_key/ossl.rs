/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uchar, c_uint, c_void};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::{mem, ptr, slice};

use libc::size_t;
use openssl::error::ErrorStack;
use openssl::ex_data::Index;
use openssl::foreign_types::ForeignType;
use openssl::pkey::{Id, MlDsaParam as OpensslMlDsaParam, PKey, Private, Public};
use openssl::rand::rand_bytes;
use openssl::ssl::{SslContext, SslContextBuilder, SslMode, SslRef};
use openssl::x509::X509Ref;
use openssl_sys::{
    EVP_DigestFinal_ex, EVP_DigestInit_ex, EVP_DigestUpdate, EVP_MD, EVP_MD_CTX,
    EVP_MD_CTX_copy_ex, EVP_MD_CTX_free, EVP_MD_CTX_new, EVP_PKEY, EVP_PKEY_CTX_free,
    EVP_PKEY_CTX_new_from_name, EVP_PKEY_fromdata, EVP_PKEY_fromdata_init, EVP_PKEY_get_params,
    EVP_sha1, EVP_sha224, EVP_sha256, EVP_sha384, EVP_sha512, OSSL_LIB_CTX, OSSL_PARAM,
    OSSL_PARAM_construct_end, OSSL_PARAM_free, OSSL_PARAM_locate, OSSL_PARAM_locate_const,
    OSSL_PROVIDER, OSSL_PROVIDER_try_load,
};

use super::slot::with_current_slot;
use super::{
    DecryptRequest, ExternalKeyProvider, ExternalPrivateKey, MlDsaParam, PrivateKeyOperation,
    RsaDecryptPadding, SignHash, SignRequest, SslContextPrivateKeyExt, SslPrivateKeyExt,
};

const PROVIDER_NAME: &CStr = c"vey-extkey";
const PROP_DEF: &CStr = c"provider=vey-extkey,vey.extkey=yes";
const PROP_QUERY: &CStr = c"provider=vey-extkey";
const HANDLE_PARAM_KEY: &CStr = c"vey-extkey-handle";

const OSSL_PARAM_INTEGER: c_uint = 1;
const OSSL_PARAM_UNSIGNED_INTEGER: c_uint = 2;
const OSSL_PARAM_UTF8_STRING: c_uint = 4;
const OSSL_PARAM_OCTET_STRING: c_uint = 5;
const OSSL_PARAM_UTF8_PTR: c_uint = 6;

const OSSL_FUNC_PROVIDER_TEARDOWN: c_int = 1024;
const OSSL_FUNC_PROVIDER_GETTABLE_PARAMS: c_int = 1025;
const OSSL_FUNC_PROVIDER_GET_PARAMS: c_int = 1026;
const OSSL_FUNC_PROVIDER_QUERY_OPERATION: c_int = 1027;

const OSSL_OP_KEYMGMT: c_int = 10;
const OSSL_OP_SIGNATURE: c_int = 12;
const OSSL_OP_ASYM_CIPHER: c_int = 13;

const OSSL_KEYMGMT_SELECT_PRIVATE_KEY: c_int = 0x01;
const OSSL_KEYMGMT_SELECT_PUBLIC_KEY: c_int = 0x02;
const OSSL_KEYMGMT_SELECT_DOMAIN_PARAMETERS: c_int = 0x04;
const OSSL_KEYMGMT_SELECT_OTHER_PARAMETERS: c_int = 0x80;
const OSSL_KEYMGMT_SELECT_ALL_PARAMETERS: c_int =
    OSSL_KEYMGMT_SELECT_DOMAIN_PARAMETERS | OSSL_KEYMGMT_SELECT_OTHER_PARAMETERS;
const EVP_PKEY_PUBLIC_KEY: c_int =
    OSSL_KEYMGMT_SELECT_PUBLIC_KEY | OSSL_KEYMGMT_SELECT_ALL_PARAMETERS;
const EVP_PKEY_KEYPAIR: c_int = EVP_PKEY_PUBLIC_KEY | OSSL_KEYMGMT_SELECT_PRIVATE_KEY;

const OSSL_FUNC_KEYMGMT_NEW: c_int = 1;
const OSSL_FUNC_KEYMGMT_FREE: c_int = 10;
const OSSL_FUNC_KEYMGMT_GET_PARAMS: c_int = 11;
const OSSL_FUNC_KEYMGMT_GETTABLE_PARAMS: c_int = 12;
const OSSL_FUNC_KEYMGMT_QUERY_OPERATION_NAME: c_int = 20;
const OSSL_FUNC_KEYMGMT_HAS: c_int = 21;
const OSSL_FUNC_KEYMGMT_VALIDATE: c_int = 22;
const OSSL_FUNC_KEYMGMT_MATCH: c_int = 23;
const OSSL_FUNC_KEYMGMT_IMPORT: c_int = 40;
const OSSL_FUNC_KEYMGMT_IMPORT_TYPES: c_int = 41;
const OSSL_FUNC_KEYMGMT_EXPORT: c_int = 42;
const OSSL_FUNC_KEYMGMT_EXPORT_TYPES: c_int = 43;
const OSSL_FUNC_KEYMGMT_DUP: c_int = 44;

const OSSL_FUNC_SIGNATURE_NEWCTX: c_int = 1;
const OSSL_FUNC_SIGNATURE_SIGN_INIT: c_int = 2;
const OSSL_FUNC_SIGNATURE_SIGN: c_int = 3;
const OSSL_FUNC_SIGNATURE_DIGEST_SIGN_INIT: c_int = 8;
const OSSL_FUNC_SIGNATURE_DIGEST_SIGN_UPDATE: c_int = 9;
const OSSL_FUNC_SIGNATURE_DIGEST_SIGN_FINAL: c_int = 10;
const OSSL_FUNC_SIGNATURE_DIGEST_SIGN: c_int = 11;
const OSSL_FUNC_SIGNATURE_FREECTX: c_int = 16;
const OSSL_FUNC_SIGNATURE_DUPCTX: c_int = 17;
const OSSL_FUNC_SIGNATURE_GET_CTX_PARAMS: c_int = 18;
const OSSL_FUNC_SIGNATURE_GETTABLE_CTX_PARAMS: c_int = 19;
const OSSL_FUNC_SIGNATURE_SET_CTX_PARAMS: c_int = 20;
const OSSL_FUNC_SIGNATURE_SETTABLE_CTX_PARAMS: c_int = 21;

const OSSL_FUNC_ASYM_CIPHER_NEWCTX: c_int = 1;
const OSSL_FUNC_ASYM_CIPHER_DECRYPT_INIT: c_int = 4;
const OSSL_FUNC_ASYM_CIPHER_DECRYPT: c_int = 5;
const OSSL_FUNC_ASYM_CIPHER_FREECTX: c_int = 6;
const OSSL_FUNC_ASYM_CIPHER_DUPCTX: c_int = 7;
const OSSL_FUNC_ASYM_CIPHER_GET_CTX_PARAMS: c_int = 8;
const OSSL_FUNC_ASYM_CIPHER_GETTABLE_CTX_PARAMS: c_int = 9;
const OSSL_FUNC_ASYM_CIPHER_SET_CTX_PARAMS: c_int = 10;
const OSSL_FUNC_ASYM_CIPHER_SETTABLE_CTX_PARAMS: c_int = 11;

const RSA_PKCS1_PADDING: c_int = 1;
const RSA_NO_PADDING: c_int = 3;
const RSA_PKCS1_PSS_PADDING: c_int = 6;
const RSA_PKCS1_WITH_TLS_PADDING: c_int = 7;

#[repr(C)]
struct OsslCoreHandle {
    _unused: [u8; 0],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct OsslDispatch {
    function_id: c_int,
    function: Option<unsafe extern "C" fn()>,
}

unsafe impl Sync for OsslDispatch {}

#[repr(C)]
#[derive(Copy, Clone)]
struct OsslAlgorithm {
    algorithm_names: *const c_char,
    property_definition: *const c_char,
    implementation: *const OsslDispatch,
    algorithm_description: *const c_char,
}

unsafe impl Sync for OsslAlgorithm {}

#[repr(C)]
struct SyncOsslParam(OSSL_PARAM);

unsafe impl Sync for SyncOsslParam {}

const fn param_desc(key: &'static CStr, data_type: c_uint) -> SyncOsslParam {
    SyncOsslParam(OSSL_PARAM {
        key: key.as_ptr(),
        data_type,
        data: ptr::null_mut(),
        data_size: 0,
        return_size: 0,
    })
}

const fn param_end() -> SyncOsslParam {
    SyncOsslParam(OSSL_PARAM {
        key: ptr::null(),
        data_type: 0,
        data: ptr::null_mut(),
        data_size: 0,
        return_size: 0,
    })
}

type OsslCallback = unsafe extern "C" fn(params: *const OSSL_PARAM, arg: *mut c_void) -> c_int;
type OsslProviderInitFn = unsafe extern "C" fn(
    handle: *const OsslCoreHandle,
    in_dispatch: *const OsslDispatch,
    out_dispatch: *mut *const OsslDispatch,
    provctx: *mut *mut c_void,
) -> c_int;

unsafe extern "C" {
    fn EVP_md5_sha1() -> *const EVP_MD;
    fn OSSL_PROVIDER_add_builtin(
        ctx: *mut OSSL_LIB_CTX,
        name: *const c_char,
        init_fn: Option<OsslProviderInitFn>,
    ) -> c_int;

    fn EVP_PKEY_todata(
        pkey: *const EVP_PKEY,
        selection: c_int,
        params: *mut *mut OSSL_PARAM,
    ) -> c_int;
    fn EVP_PKEY_eq(a: *const EVP_PKEY, b: *const EVP_PKEY) -> c_int;
    fn EVP_PKEY_get_security_bits(pkey: *const EVP_PKEY) -> c_int;
    fn EVP_PKEY_get_utf8_string_param(
        pkey: *const EVP_PKEY,
        key_name: *const c_char,
        str_buf: *mut c_char,
        max_buf_sz: size_t,
        out_sz: *mut size_t,
    ) -> c_int;

    fn OSSL_PARAM_get_int(p: *const OSSL_PARAM, val: *mut c_int) -> c_int;
    fn OSSL_PARAM_get_uint(p: *const OSSL_PARAM, val: *mut c_uint) -> c_int;
    fn OSSL_PARAM_set_int(p: *mut OSSL_PARAM, val: c_int) -> c_int;
    fn OSSL_PARAM_set_uint(p: *mut OSSL_PARAM, val: c_uint) -> c_int;
    fn OSSL_PARAM_set_utf8_string(p: *mut OSSL_PARAM, val: *const c_char) -> c_int;
    fn OSSL_PARAM_set_utf8_ptr(p: *mut OSSL_PARAM, val: *const c_char) -> c_int;
    fn OSSL_PARAM_get_utf8_string_ptr(p: *const OSSL_PARAM, val: *mut *const c_char) -> c_int;
    fn OSSL_PARAM_get_octet_string_ptr(
        p: *const OSSL_PARAM,
        val: *mut *const c_void,
        used_len: *mut size_t,
    ) -> c_int;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyKind {
    Rsa,
    Ec,
    Ed25519,
    MlDsa(MlDsaParam),
}

impl KeyKind {
    fn alg_name(self) -> &'static CStr {
        match self {
            KeyKind::Rsa => c"RSA",
            KeyKind::Ec => c"EC",
            KeyKind::Ed25519 => c"ED25519",
            KeyKind::MlDsa(MlDsaParam::MlDsa44) => c"ML-DSA-44",
            KeyKind::MlDsa(MlDsaParam::MlDsa65) => c"ML-DSA-65",
            KeyKind::MlDsa(MlDsaParam::MlDsa87) => c"ML-DSA-87",
        }
    }

    fn is_oneshot_no_digest(self) -> bool {
        matches!(self, KeyKind::Ed25519 | KeyKind::MlDsa(_))
    }
}

struct ExternalKeyData {
    kind: KeyKind,
    provider: Arc<dyn ExternalKeyProvider>,
    key: ExternalPrivateKey,
    pubkey: PKey<Public>,
    bits: c_int,
    security_bits: c_int,
    max_size: c_int,
    ec_group: Option<CString>,
}

enum ProvKeyInner {
    External(Arc<ExternalKeyData>),
    PublicOnly(PKey<Public>),
}

impl ProvKeyInner {
    fn pubkey(&self) -> &PKey<Public> {
        match self {
            ProvKeyInner::External(d) => &d.pubkey,
            ProvKeyInner::PublicOnly(p) => p,
        }
    }

    fn as_external(&self) -> Option<&Arc<ExternalKeyData>> {
        match self {
            ProvKeyInner::External(d) => Some(d),
            ProvKeyInner::PublicOnly(_) => None,
        }
    }
}

struct ProvKeySlot {
    kind: KeyKind,
    inner: Option<ProvKeyInner>,
}

struct LoadedProviders {
    _default: *mut OSSL_PROVIDER,
    _extkey: *mut OSSL_PROVIDER,
}

unsafe impl Send for LoadedProviders {}
unsafe impl Sync for LoadedProviders {}

fn ensure_provider_loaded() -> Result<(), ErrorStack> {
    static LOADED: OnceLock<Result<LoadedProviders, ()>> = OnceLock::new();
    let res = LOADED.get_or_init(|| unsafe {
        let default_prov = OSSL_PROVIDER_try_load(ptr::null_mut(), c"default".as_ptr(), 1);
        if default_prov.is_null() {
            return Err(());
        }
        if OSSL_PROVIDER_add_builtin(ptr::null_mut(), PROVIDER_NAME.as_ptr(), Some(provider_init))
            != 1
        {
            return Err(());
        }
        let extkey_prov = OSSL_PROVIDER_try_load(ptr::null_mut(), PROVIDER_NAME.as_ptr(), 1);
        if extkey_prov.is_null() {
            return Err(());
        }
        Ok(LoadedProviders {
            _default: default_prov,
            _extkey: extkey_prov,
        })
    });
    match res {
        Ok(_) => Ok(()),
        Err(()) => Err(ErrorStack::get()),
    }
}

fn pending_import_map() -> &'static Mutex<HashMap<u64, Arc<ExternalKeyData>>> {
    static MAP: OnceLock<Mutex<HashMap<u64, Arc<ExternalKeyData>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn insert_import_token(data: Arc<ExternalKeyData>) -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    pending_import_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, data);
    id
}

fn take_import_token(id: u64) -> Option<Arc<ExternalKeyData>> {
    pending_import_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
}

fn ctx_ex_index() -> Result<Index<SslContext, Arc<dyn ExternalKeyProvider>>, ErrorStack> {
    static INDEX: OnceLock<Index<SslContext, Arc<dyn ExternalKeyProvider>>> = OnceLock::new();
    if let Some(&idx) = INDEX.get() {
        return Ok(idx);
    }
    let idx = SslContext::new_ex_index()?;
    Ok(*INDEX.get_or_init(|| idx))
}

fn detect_key_kind(pubkey: &PKey<Public>) -> Option<KeyKind> {
    match pubkey.id() {
        Id::RSA => Some(KeyKind::Rsa),
        Id::EC => Some(KeyKind::Ec),
        Id::ED25519 => Some(KeyKind::Ed25519),
        _ => pubkey.ml_dsa_param().map(|param| match param {
            OpensslMlDsaParam::MlDsa44 => KeyKind::MlDsa(MlDsaParam::MlDsa44),
            OpensslMlDsaParam::MlDsa65 => KeyKind::MlDsa(MlDsaParam::MlDsa65),
            OpensslMlDsaParam::MlDsa87 => KeyKind::MlDsa(MlDsaParam::MlDsa87),
        }),
    }
}

fn read_ec_group(pubkey: &PKey<Public>) -> Option<CString> {
    let mut buf = [0u8; 128];
    let mut out_sz: size_t = 0;
    let r = unsafe {
        EVP_PKEY_get_utf8_string_param(
            pubkey.as_ptr(),
            c"group".as_ptr(),
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len(),
            &mut out_sz,
        )
    };
    if r == 1 && out_sz > 0 && out_sz < buf.len() {
        CString::new(&buf[..out_sz]).ok()
    } else {
        None
    }
}

fn provider_from_ssl(ssl: &SslRef) -> anyhow::Result<Arc<dyn ExternalKeyProvider>> {
    let idx = ctx_ex_index()?;
    match ssl.ssl_context().ex_data(idx) {
        Some(provider) => Ok(Arc::clone(provider)),
        None => Err(anyhow::anyhow!("external private key provider is not set")),
    }
}

fn import_external_pkey(
    provider: Arc<dyn ExternalKeyProvider>,
    leaf_cert: &X509Ref,
    private_key: Option<PKey<Private>>,
) -> anyhow::Result<PKey<Private>> {
    let key = ExternalPrivateKey::new(leaf_cert.to_owned(), private_key)?;
    ensure_provider_loaded()?;
    let pubkey = leaf_cert.public_key()?;
    let Some(kind) = detect_key_kind(&pubkey) else {
        return Err(anyhow::anyhow!(
            "unsupported public key type for external private key"
        ));
    };
    let bits = pubkey.bits() as c_int;
    let max_size = pubkey.size() as c_int;
    let security_bits = unsafe { EVP_PKEY_get_security_bits(pubkey.as_ptr()) };
    let ec_group = if kind == KeyKind::Ec {
        read_ec_group(&pubkey)
    } else {
        None
    };

    let data = Arc::new(ExternalKeyData {
        kind,
        provider,
        key,
        pubkey,
        bits,
        security_bits,
        max_size,
        ec_group,
    });

    let token = insert_import_token(data);
    let mut token_bytes = token.to_ne_bytes();

    let pkey_ptr = unsafe {
        let ctx = EVP_PKEY_CTX_new_from_name(
            ptr::null_mut(),
            kind.alg_name().as_ptr(),
            PROP_QUERY.as_ptr(),
        );
        if ctx.is_null() {
            take_import_token(token);
            return Err(ErrorStack::get().into());
        }
        if EVP_PKEY_fromdata_init(ctx) <= 0 {
            EVP_PKEY_CTX_free(ctx);
            take_import_token(token);
            return Err(ErrorStack::get().into());
        }
        let mut params = [
            OSSL_PARAM {
                key: HANDLE_PARAM_KEY.as_ptr(),
                data_type: OSSL_PARAM_OCTET_STRING,
                data: token_bytes.as_mut_ptr().cast::<c_void>(),
                data_size: token_bytes.len(),
                return_size: 0,
            },
            OSSL_PARAM_construct_end(),
        ];
        let mut pkey: *mut EVP_PKEY = ptr::null_mut();
        let rc = EVP_PKEY_fromdata(ctx, &mut pkey, EVP_PKEY_KEYPAIR, params.as_mut_ptr());
        EVP_PKEY_CTX_free(ctx);
        if rc <= 0 || pkey.is_null() {
            take_import_token(token);
            return Err(ErrorStack::get().into());
        }
        pkey
    };

    Ok(unsafe { PKey::from_ptr(pkey_ptr) })
}

fn install_external_pkey(
    ssl: &mut SslRef,
    leaf_cert: &X509Ref,
    private_key: Option<PKey<Private>>,
    install: impl FnOnce(&mut SslRef, &X509Ref, &PKey<Private>) -> Result<(), ErrorStack>,
) -> anyhow::Result<()> {
    let provider = provider_from_ssl(ssl)?;
    let pkey = import_external_pkey(provider, leaf_cert, private_key)?;
    ssl.set_mode(SslMode::ASYNC);
    install(ssl, leaf_cert, &pkey)?;
    Ok(())
}

impl SslContextPrivateKeyExt for SslContextBuilder {
    fn set_external_key_provider(
        &mut self,
        provider: Arc<dyn ExternalKeyProvider>,
    ) -> anyhow::Result<()> {
        ensure_provider_loaded()?;
        let idx = ctx_ex_index()?;
        self.set_ex_data(idx, provider);
        self.set_mode(SslMode::ASYNC);
        Ok(())
    }

    fn set_certificate_with_external_key(
        &mut self,
        leaf_cert: &X509Ref,
        private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()> {
        let idx = ctx_ex_index()?;
        let provider = {
            let Some(p) = self.ex_data_mut(idx) else {
                return Err(anyhow::anyhow!("external private key provider is not set"));
            };
            Arc::clone(p)
        };
        let pkey = import_external_pkey(provider, leaf_cert, private_key)?;
        self.set_certificate(leaf_cert)?;
        self.set_private_key(&pkey)?;
        Ok(())
    }
}

impl SslPrivateKeyExt for SslRef {
    fn set_certificate_with_external_key(
        &mut self,
        leaf_cert: &X509Ref,
        private_key: Option<PKey<Private>>,
    ) -> anyhow::Result<()> {
        install_external_pkey(self, leaf_cert, private_key, |ssl, cert, pkey| {
            ssl.set_certificate(cert)?;
            ssl.set_private_key(pkey)
        })
    }
}

/* ---------------- OpenSSL 3 Provider Dispatch ---------------- */

unsafe extern "C" fn provider_init(
    handle: *const OsslCoreHandle,
    _in_dispatch: *const OsslDispatch,
    out_dispatch: *mut *const OsslDispatch,
    provctx: *mut *mut c_void,
) -> c_int {
    if out_dispatch.is_null() || provctx.is_null() {
        return 0;
    }
    unsafe {
        *provctx = handle.cast_mut().cast::<c_void>();
        *out_dispatch = PROVIDER_DISPATCH.as_ptr();
    }
    1
}

unsafe extern "C" fn provider_teardown(_provctx: *mut c_void) {}

static PROVIDER_PARAM_TYPES: [SyncOsslParam; 3] = [
    param_desc(c"name", OSSL_PARAM_UTF8_STRING),
    param_desc(c"status", OSSL_PARAM_INTEGER),
    param_end(),
];

unsafe extern "C" fn provider_gettable_params(_provctx: *mut c_void) -> *const OSSL_PARAM {
    PROVIDER_PARAM_TYPES.as_ptr().cast::<OSSL_PARAM>()
}

unsafe extern "C" fn provider_get_params(_provctx: *mut c_void, params: *mut OSSL_PARAM) -> c_int {
    unsafe {
        let p = OSSL_PARAM_locate(params, c"name".as_ptr());
        if !p.is_null() && OSSL_PARAM_set_utf8_ptr(p, PROVIDER_NAME.as_ptr()) != 1 {
            return 0;
        }
        let p = OSSL_PARAM_locate(params, c"status".as_ptr());
        if !p.is_null() && OSSL_PARAM_set_int(p, 1) != 1 {
            return 0;
        }
    }
    1
}

unsafe extern "C" fn provider_query_operation(
    _provctx: *mut c_void,
    operation_id: c_int,
    no_cache: *mut c_int,
) -> *const OsslAlgorithm {
    if !no_cache.is_null() {
        unsafe {
            *no_cache = 0;
        }
    }
    match operation_id {
        OSSL_OP_KEYMGMT => KEYMGMT_ALGS.as_ptr(),
        OSSL_OP_SIGNATURE => SIGNATURE_ALGS.as_ptr(),
        OSSL_OP_ASYM_CIPHER => ASYM_CIPHER_ALGS.as_ptr(),
        _ => ptr::null(),
    }
}

macro_rules! dispatch {
    ($id:expr, $f:expr) => {
        OsslDispatch {
            function_id: $id,
            function: Some(unsafe {
                mem::transmute::<*const (), unsafe extern "C" fn()>($f as *const ())
            }),
        }
    };
}

const DISPATCH_END: OsslDispatch = OsslDispatch {
    function_id: 0,
    function: None,
};

static PROVIDER_DISPATCH: [OsslDispatch; 5] = [
    dispatch!(OSSL_FUNC_PROVIDER_TEARDOWN, provider_teardown),
    dispatch!(OSSL_FUNC_PROVIDER_GETTABLE_PARAMS, provider_gettable_params),
    dispatch!(OSSL_FUNC_PROVIDER_GET_PARAMS, provider_get_params),
    dispatch!(OSSL_FUNC_PROVIDER_QUERY_OPERATION, provider_query_operation),
    DISPATCH_END,
];

/* ---------------- KEYMGMT ---------------- */

fn keymgmt_new_kind(kind: KeyKind) -> *mut c_void {
    Box::into_raw(Box::new(ProvKeySlot { kind, inner: None })).cast::<c_void>()
}

unsafe extern "C" fn keymgmt_new_rsa(_provctx: *mut c_void) -> *mut c_void {
    keymgmt_new_kind(KeyKind::Rsa)
}
unsafe extern "C" fn keymgmt_new_ec(_provctx: *mut c_void) -> *mut c_void {
    keymgmt_new_kind(KeyKind::Ec)
}
unsafe extern "C" fn keymgmt_new_ed25519(_provctx: *mut c_void) -> *mut c_void {
    keymgmt_new_kind(KeyKind::Ed25519)
}
unsafe extern "C" fn keymgmt_new_mldsa44(_provctx: *mut c_void) -> *mut c_void {
    keymgmt_new_kind(KeyKind::MlDsa(MlDsaParam::MlDsa44))
}
unsafe extern "C" fn keymgmt_new_mldsa65(_provctx: *mut c_void) -> *mut c_void {
    keymgmt_new_kind(KeyKind::MlDsa(MlDsaParam::MlDsa65))
}
unsafe extern "C" fn keymgmt_new_mldsa87(_provctx: *mut c_void) -> *mut c_void {
    keymgmt_new_kind(KeyKind::MlDsa(MlDsaParam::MlDsa87))
}

unsafe extern "C" fn keymgmt_free(keydata: *mut c_void) {
    if !keydata.is_null() {
        unsafe {
            drop(Box::from_raw(keydata.cast::<ProvKeySlot>()));
        }
    }
}

unsafe extern "C" fn keymgmt_dup(keydata_from: *const c_void, _selection: c_int) -> *mut c_void {
    if keydata_from.is_null() {
        return ptr::null_mut();
    }
    let from = unsafe { &*keydata_from.cast::<ProvKeySlot>() };
    let inner = match &from.inner {
        Some(ProvKeyInner::External(d)) => Some(ProvKeyInner::External(Arc::clone(d))),
        Some(ProvKeyInner::PublicOnly(p)) => Some(ProvKeyInner::PublicOnly(p.clone())),
        None => None,
    };
    Box::into_raw(Box::new(ProvKeySlot {
        kind: from.kind,
        inner,
    }))
    .cast::<c_void>()
}

unsafe extern "C" fn keymgmt_has(keydata: *const c_void, selection: c_int) -> c_int {
    if keydata.is_null() {
        return 0;
    }
    let slot = unsafe { &*keydata.cast::<ProvKeySlot>() };
    let Some(inner) = &slot.inner else {
        return 0;
    };
    if selection == 0 {
        return 1;
    }
    let mut available = OSSL_KEYMGMT_SELECT_PUBLIC_KEY;
    if matches!(inner, ProvKeyInner::External(_)) {
        available |= OSSL_KEYMGMT_SELECT_PRIVATE_KEY;
    }
    if slot.kind == KeyKind::Ec {
        available |= OSSL_KEYMGMT_SELECT_DOMAIN_PARAMETERS;
    }
    let check = selection
        & (OSSL_KEYMGMT_SELECT_PRIVATE_KEY
            | OSSL_KEYMGMT_SELECT_PUBLIC_KEY
            | OSSL_KEYMGMT_SELECT_DOMAIN_PARAMETERS);
    if (check & available) == check { 1 } else { 0 }
}

unsafe extern "C" fn keymgmt_validate(
    keydata: *const c_void,
    _selection: c_int,
    _checktype: c_int,
) -> c_int {
    if keydata.is_null() {
        return 0;
    }
    let slot = unsafe { &*keydata.cast::<ProvKeySlot>() };
    if slot.inner.is_some() { 1 } else { 0 }
}

unsafe extern "C" fn keymgmt_match(
    keydata1: *const c_void,
    keydata2: *const c_void,
    _selection: c_int,
) -> c_int {
    if keydata1.is_null() || keydata2.is_null() {
        return 0;
    }
    let s1 = unsafe { &*keydata1.cast::<ProvKeySlot>() };
    let s2 = unsafe { &*keydata2.cast::<ProvKeySlot>() };
    match (&s1.inner, &s2.inner) {
        (Some(d1), Some(d2)) => {
            c_int::from(unsafe { EVP_PKEY_eq(d1.pubkey().as_ptr(), d2.pubkey().as_ptr()) } == 1)
        }
        _ => 0,
    }
}

static KEYMGMT_IMPORT_PARAM_TYPES: [SyncOsslParam; 6] = [
    param_desc(HANDLE_PARAM_KEY, OSSL_PARAM_OCTET_STRING),
    param_desc(c"n", OSSL_PARAM_UNSIGNED_INTEGER),
    param_desc(c"e", OSSL_PARAM_UNSIGNED_INTEGER),
    param_desc(c"group", OSSL_PARAM_UTF8_STRING),
    param_desc(c"pub", OSSL_PARAM_OCTET_STRING),
    param_end(),
];

unsafe extern "C" fn keymgmt_import_types(_selection: c_int) -> *const OSSL_PARAM {
    KEYMGMT_IMPORT_PARAM_TYPES.as_ptr().cast::<OSSL_PARAM>()
}

unsafe extern "C" fn keymgmt_import(
    keydata: *mut c_void,
    selection: c_int,
    params: *const OSSL_PARAM,
) -> c_int {
    if keydata.is_null() || params.is_null() {
        return 0;
    }
    let slot = unsafe { &mut *keydata.cast::<ProvKeySlot>() };
    let p = unsafe { OSSL_PARAM_locate_const(params, HANDLE_PARAM_KEY.as_ptr()) };
    if !p.is_null() {
        let mut ptr_val: *const c_void = ptr::null();
        let mut len: size_t = 0;
        if unsafe { OSSL_PARAM_get_octet_string_ptr(p, &mut ptr_val, &mut len) } != 1
            || ptr_val.is_null()
            || len != mem::size_of::<u64>()
        {
            return 0;
        }
        let mut bytes = [0u8; 8];
        unsafe {
            ptr::copy_nonoverlapping(ptr_val.cast::<u8>(), bytes.as_mut_ptr(), 8);
        }
        let token = u64::from_ne_bytes(bytes);
        let Some(data) = take_import_token(token) else {
            return 0;
        };
        if data.kind != slot.kind {
            return 0;
        }
        slot.inner = Some(ProvKeyInner::External(data));
        return 1;
    }

    // Cross-provider public key import (e.g. from X509_check_private_key -> EVP_PKEY_eq).
    let pub_sel = selection & (OSSL_KEYMGMT_SELECT_PUBLIC_KEY | OSSL_KEYMGMT_SELECT_ALL_PARAMETERS);
    if pub_sel == 0 {
        return 0;
    }
    let pkey_ptr = unsafe {
        let ctx = EVP_PKEY_CTX_new_from_name(
            ptr::null_mut(),
            slot.kind.alg_name().as_ptr(),
            c"provider=default".as_ptr(),
        );
        if ctx.is_null() {
            return 0;
        }
        if EVP_PKEY_fromdata_init(ctx) <= 0 {
            EVP_PKEY_CTX_free(ctx);
            return 0;
        }
        let mut pkey: *mut EVP_PKEY = ptr::null_mut();
        let rc = EVP_PKEY_fromdata(ctx, &mut pkey, pub_sel, params.cast_mut());
        EVP_PKEY_CTX_free(ctx);
        if rc <= 0 || pkey.is_null() {
            return 0;
        }
        pkey
    };
    let pubkey: PKey<Public> = unsafe { PKey::from_ptr(pkey_ptr) };
    slot.inner = Some(ProvKeyInner::PublicOnly(pubkey));
    1
}

static RSA_EXPORT_PARAM_TYPES: [SyncOsslParam; 3] = [
    param_desc(c"n", OSSL_PARAM_UNSIGNED_INTEGER),
    param_desc(c"e", OSSL_PARAM_UNSIGNED_INTEGER),
    param_end(),
];

static EC_EXPORT_PARAM_TYPES: [SyncOsslParam; 3] = [
    param_desc(c"group", OSSL_PARAM_UTF8_STRING),
    param_desc(c"pub", OSSL_PARAM_OCTET_STRING),
    param_end(),
];

static RAW_PUB_EXPORT_PARAM_TYPES: [SyncOsslParam; 2] =
    [param_desc(c"pub", OSSL_PARAM_OCTET_STRING), param_end()];

unsafe extern "C" fn keymgmt_export_types_rsa(_selection: c_int) -> *const OSSL_PARAM {
    RSA_EXPORT_PARAM_TYPES.as_ptr().cast::<OSSL_PARAM>()
}
unsafe extern "C" fn keymgmt_export_types_ec(_selection: c_int) -> *const OSSL_PARAM {
    EC_EXPORT_PARAM_TYPES.as_ptr().cast::<OSSL_PARAM>()
}
unsafe extern "C" fn keymgmt_export_types_raw_pub(_selection: c_int) -> *const OSSL_PARAM {
    RAW_PUB_EXPORT_PARAM_TYPES.as_ptr().cast::<OSSL_PARAM>()
}

unsafe extern "C" fn keymgmt_export(
    keydata: *mut c_void,
    selection: c_int,
    param_cb: Option<OsslCallback>,
    cbarg: *mut c_void,
) -> c_int {
    if keydata.is_null() {
        return 0;
    }
    let Some(cb) = param_cb else {
        return 0;
    };
    let slot = unsafe { &*keydata.cast::<ProvKeySlot>() };
    let Some(inner) = &slot.inner else {
        return 0;
    };
    if (selection & OSSL_KEYMGMT_SELECT_PRIVATE_KEY) != 0 {
        return 0;
    }
    let pub_sel = selection & (OSSL_KEYMGMT_SELECT_PUBLIC_KEY | OSSL_KEYMGMT_SELECT_ALL_PARAMETERS);
    if pub_sel == 0 {
        return 0;
    }
    let mut exported: *mut OSSL_PARAM = ptr::null_mut();
    let rc = unsafe { EVP_PKEY_todata(inner.pubkey().as_ptr(), pub_sel, &mut exported) };
    if rc != 1 || exported.is_null() {
        return 0;
    }
    let cb_rc = unsafe { cb(exported, cbarg) };
    unsafe {
        OSSL_PARAM_free(exported);
    }
    cb_rc
}

static KEYMGMT_GETTABLE_PARAMS: [SyncOsslParam; 7] = [
    param_desc(c"bits", OSSL_PARAM_INTEGER),
    param_desc(c"security-bits", OSSL_PARAM_INTEGER),
    param_desc(c"max-size", OSSL_PARAM_INTEGER),
    param_desc(c"default-digest", OSSL_PARAM_UTF8_STRING),
    param_desc(c"mandatory-digest", OSSL_PARAM_UTF8_STRING),
    param_desc(c"group", OSSL_PARAM_UTF8_STRING),
    param_end(),
];

unsafe extern "C" fn keymgmt_gettable_params(_provctx: *mut c_void) -> *const OSSL_PARAM {
    KEYMGMT_GETTABLE_PARAMS.as_ptr().cast::<OSSL_PARAM>()
}

unsafe extern "C" fn keymgmt_get_params(keydata: *mut c_void, params: *mut OSSL_PARAM) -> c_int {
    if keydata.is_null() || params.is_null() {
        return 0;
    }
    let slot = unsafe { &*keydata.cast::<ProvKeySlot>() };
    let Some(inner) = &slot.inner else {
        return 0;
    };
    let pubkey = inner.pubkey();
    let (bits, security_bits, max_size, ec_group) = match inner {
        ProvKeyInner::External(data) => (
            data.bits,
            data.security_bits,
            data.max_size,
            data.ec_group.as_deref(),
        ),
        ProvKeyInner::PublicOnly(p) => (
            p.bits() as c_int,
            unsafe { EVP_PKEY_get_security_bits(p.as_ptr()) },
            p.size() as c_int,
            None,
        ),
    };

    unsafe {
        let _ = EVP_PKEY_get_params(pubkey.as_ptr(), params);

        let p = OSSL_PARAM_locate(params, c"bits".as_ptr());
        if !p.is_null() && OSSL_PARAM_set_int(p, bits) != 1 {
            return 0;
        }
        let p = OSSL_PARAM_locate(params, c"security-bits".as_ptr());
        if !p.is_null() && OSSL_PARAM_set_int(p, security_bits) != 1 {
            return 0;
        }
        let p = OSSL_PARAM_locate(params, c"max-size".as_ptr());
        if !p.is_null() && OSSL_PARAM_set_int(p, max_size) != 1 {
            return 0;
        }
        let p = OSSL_PARAM_locate(params, c"default-digest".as_ptr());
        if !p.is_null() {
            let val = if slot.kind.is_oneshot_no_digest() {
                c"".as_ptr()
            } else {
                c"SHA256".as_ptr()
            };
            if OSSL_PARAM_set_utf8_string(p, val) != 1 {
                return 0;
            }
        }
        if slot.kind.is_oneshot_no_digest() {
            let p = OSSL_PARAM_locate(params, c"mandatory-digest".as_ptr());
            if !p.is_null() && OSSL_PARAM_set_utf8_string(p, c"".as_ptr()) != 1 {
                return 0;
            }
        }
        if let Some(group) = ec_group {
            let p = OSSL_PARAM_locate(params, c"group".as_ptr());
            if !p.is_null() && OSSL_PARAM_set_utf8_string(p, group.as_ptr()) != 1 {
                return 0;
            }
        }
    }
    1
}

unsafe extern "C" fn keymgmt_query_op_rsa(op_id: c_int) -> *const c_char {
    match op_id {
        OSSL_OP_SIGNATURE | OSSL_OP_ASYM_CIPHER => c"RSA".as_ptr(),
        _ => ptr::null(),
    }
}
unsafe extern "C" fn keymgmt_query_op_ec(op_id: c_int) -> *const c_char {
    match op_id {
        OSSL_OP_SIGNATURE => c"ECDSA".as_ptr(),
        _ => ptr::null(),
    }
}
unsafe extern "C" fn keymgmt_query_op_ed25519(op_id: c_int) -> *const c_char {
    match op_id {
        OSSL_OP_SIGNATURE => c"ED25519".as_ptr(),
        _ => ptr::null(),
    }
}
unsafe extern "C" fn keymgmt_query_op_mldsa44(op_id: c_int) -> *const c_char {
    match op_id {
        OSSL_OP_SIGNATURE => c"ML-DSA-44".as_ptr(),
        _ => ptr::null(),
    }
}
unsafe extern "C" fn keymgmt_query_op_mldsa65(op_id: c_int) -> *const c_char {
    match op_id {
        OSSL_OP_SIGNATURE => c"ML-DSA-65".as_ptr(),
        _ => ptr::null(),
    }
}
unsafe extern "C" fn keymgmt_query_op_mldsa87(op_id: c_int) -> *const c_char {
    match op_id {
        OSSL_OP_SIGNATURE => c"ML-DSA-87".as_ptr(),
        _ => ptr::null(),
    }
}

macro_rules! keymgmt_dispatch {
    ($name:ident, $new_fn:ident, $query_fn:ident, $export_types_fn:ident) => {
        static $name: [OsslDispatch; 14] = [
            dispatch!(OSSL_FUNC_KEYMGMT_NEW, $new_fn),
            dispatch!(OSSL_FUNC_KEYMGMT_FREE, keymgmt_free),
            dispatch!(OSSL_FUNC_KEYMGMT_DUP, keymgmt_dup),
            dispatch!(OSSL_FUNC_KEYMGMT_HAS, keymgmt_has),
            dispatch!(OSSL_FUNC_KEYMGMT_VALIDATE, keymgmt_validate),
            dispatch!(OSSL_FUNC_KEYMGMT_MATCH, keymgmt_match),
            dispatch!(OSSL_FUNC_KEYMGMT_IMPORT, keymgmt_import),
            dispatch!(OSSL_FUNC_KEYMGMT_IMPORT_TYPES, keymgmt_import_types),
            dispatch!(OSSL_FUNC_KEYMGMT_EXPORT, keymgmt_export),
            dispatch!(OSSL_FUNC_KEYMGMT_EXPORT_TYPES, $export_types_fn),
            dispatch!(OSSL_FUNC_KEYMGMT_GET_PARAMS, keymgmt_get_params),
            dispatch!(OSSL_FUNC_KEYMGMT_GETTABLE_PARAMS, keymgmt_gettable_params),
            dispatch!(OSSL_FUNC_KEYMGMT_QUERY_OPERATION_NAME, $query_fn),
            DISPATCH_END,
        ];
    };
}

keymgmt_dispatch!(
    RSA_KEYMGMT_DISPATCH,
    keymgmt_new_rsa,
    keymgmt_query_op_rsa,
    keymgmt_export_types_rsa
);
keymgmt_dispatch!(
    EC_KEYMGMT_DISPATCH,
    keymgmt_new_ec,
    keymgmt_query_op_ec,
    keymgmt_export_types_ec
);
keymgmt_dispatch!(
    ED25519_KEYMGMT_DISPATCH,
    keymgmt_new_ed25519,
    keymgmt_query_op_ed25519,
    keymgmt_export_types_raw_pub
);
keymgmt_dispatch!(
    MLDSA44_KEYMGMT_DISPATCH,
    keymgmt_new_mldsa44,
    keymgmt_query_op_mldsa44,
    keymgmt_export_types_raw_pub
);
keymgmt_dispatch!(
    MLDSA65_KEYMGMT_DISPATCH,
    keymgmt_new_mldsa65,
    keymgmt_query_op_mldsa65,
    keymgmt_export_types_raw_pub
);
keymgmt_dispatch!(
    MLDSA87_KEYMGMT_DISPATCH,
    keymgmt_new_mldsa87,
    keymgmt_query_op_mldsa87,
    keymgmt_export_types_raw_pub
);

static KEYMGMT_ALGS: [OsslAlgorithm; 7] = [
    OsslAlgorithm {
        algorithm_names: c"RSA:rsaEncryption".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: RSA_KEYMGMT_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external RSA key".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"EC:id-ecPublicKey".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: EC_KEYMGMT_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external EC key".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ED25519".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: ED25519_KEYMGMT_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external Ed25519 key".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ML-DSA-44".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: MLDSA44_KEYMGMT_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ML-DSA-44 key".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ML-DSA-65".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: MLDSA65_KEYMGMT_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ML-DSA-65 key".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ML-DSA-87".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: MLDSA87_KEYMGMT_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ML-DSA-87 key".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: ptr::null(),
        property_definition: ptr::null(),
        implementation: ptr::null(),
        algorithm_description: ptr::null(),
    },
];

/* ---------------- Async Job Bridge ---------------- */

fn run_external_op(op: Box<dyn PrivateKeyOperation>, max_out: usize) -> io::Result<Vec<u8>> {
    // Must be inside an OpenSSL ASYNC_JOB driven by SslAcceptor.
    if unsafe { crate::ffi::ASYNC_get_current_job() }.is_null() {
        return Err(io::Error::other(
            "external private key requires OpenSSL SSL_MODE_ASYNC",
        ));
    }
    let tid = std::thread::current().id();
    let started = with_current_slot(|slot| slot.start_paused(op, max_out, tid));
    match started {
        Some(Ok(())) => {}
        Some(Err(e)) => return Err(e),
        None => {
            return Err(io::Error::other(
                "external private key invoked outside SslAcceptor scope",
            ));
        }
    }

    let paused = unsafe { crate::ffi::ASYNC_pause_job() };
    if paused != 1 {
        let _ = with_current_slot(|slot| {
            slot.abort_paused(io::Error::other("ASYNC_pause_job failed"));
            slot.take_completed()
        });
        return Err(io::Error::other("ASYNC_pause_job failed"));
    }

    // Resumed inside SslAcceptor::poll_accept after poll_complete finished.
    debug_assert_eq!(tid, std::thread::current().id());
    match with_current_slot(|slot| slot.take_completed()) {
        Some(Some(res)) => res,
        _ => Err(io::Error::other(
            "external private key operation resumed without result",
        )),
    }
}

/* ---------------- SIGNATURE ---------------- */

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RsaSigPadMode {
    Pkcs1,
    Pss,
}

struct SigCtx {
    kind: KeyKind,
    key: Option<Arc<ExternalKeyData>>,
    hash: Option<SignHash>,
    rsa_pad_mode: RsaSigPadMode,
    saltlen: c_int,
    md_ctx: *mut EVP_MD_CTX,
}

impl Drop for SigCtx {
    fn drop(&mut self) {
        if !self.md_ctx.is_null() {
            unsafe {
                EVP_MD_CTX_free(self.md_ctx);
            }
            self.md_ctx = ptr::null_mut();
        }
    }
}

fn parse_md_name(raw: *const c_char) -> Option<SignHash> {
    if raw.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(raw) }.to_str().ok()?;
    let norm: String = s
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match norm.as_str() {
        "md5sha1" => Some(SignHash::Md5Sha1),
        "sha1" => Some(SignHash::Sha1),
        "sha224" | "sha2224" => Some(SignHash::Sha224),
        "sha256" | "sha2256" => Some(SignHash::Sha256),
        "sha384" | "sha2384" => Some(SignHash::Sha384),
        "sha512" | "sha2512" => Some(SignHash::Sha512),
        _ => None,
    }
}

fn hash_to_evp_md(hash: SignHash) -> *const EVP_MD {
    unsafe {
        match hash {
            SignHash::Md5Sha1 => EVP_md5_sha1(),
            SignHash::Sha1 => EVP_sha1(),
            SignHash::Sha224 => EVP_sha224(),
            SignHash::Sha256 => EVP_sha256(),
            SignHash::Sha384 => EVP_sha384(),
            SignHash::Sha512 => EVP_sha512(),
        }
    }
}

fn hash_to_cstr(hash: SignHash) -> &'static CStr {
    match hash {
        SignHash::Md5Sha1 => c"MD5-SHA1",
        SignHash::Sha1 => c"SHA1",
        SignHash::Sha224 => c"SHA224",
        SignHash::Sha256 => c"SHA256",
        SignHash::Sha384 => c"SHA384",
        SignHash::Sha512 => c"SHA512",
    }
}

fn read_param_str(p: *const OSSL_PARAM) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let param = unsafe { &*p };
    if (param.data_type == OSSL_PARAM_UTF8_STRING || param.data_type == OSSL_PARAM_UTF8_PTR)
        && !param.data.is_null()
    {
        let mut ptr_val: *const c_char = ptr::null();
        if unsafe { OSSL_PARAM_get_utf8_string_ptr(p, &mut ptr_val) } == 1 && !ptr_val.is_null() {
            return unsafe { CStr::from_ptr(ptr_val) }
                .to_str()
                .ok()
                .map(|s| s.to_owned());
        }
    }
    None
}

fn sig_newctx_kind(kind: KeyKind) -> *mut c_void {
    Box::into_raw(Box::new(SigCtx {
        kind,
        key: None,
        hash: None,
        rsa_pad_mode: RsaSigPadMode::Pkcs1,
        saltlen: -1, // RSA_PSS_SALTLEN_DIGEST
        md_ctx: ptr::null_mut(),
    }))
    .cast::<c_void>()
}

unsafe extern "C" fn sig_newctx_rsa(_provctx: *mut c_void, _propq: *const c_char) -> *mut c_void {
    sig_newctx_kind(KeyKind::Rsa)
}
unsafe extern "C" fn sig_newctx_ec(_provctx: *mut c_void, _propq: *const c_char) -> *mut c_void {
    sig_newctx_kind(KeyKind::Ec)
}
unsafe extern "C" fn sig_newctx_ed25519(
    _provctx: *mut c_void,
    _propq: *const c_char,
) -> *mut c_void {
    sig_newctx_kind(KeyKind::Ed25519)
}
unsafe extern "C" fn sig_newctx_mldsa44(
    _provctx: *mut c_void,
    _propq: *const c_char,
) -> *mut c_void {
    sig_newctx_kind(KeyKind::MlDsa(MlDsaParam::MlDsa44))
}
unsafe extern "C" fn sig_newctx_mldsa65(
    _provctx: *mut c_void,
    _propq: *const c_char,
) -> *mut c_void {
    sig_newctx_kind(KeyKind::MlDsa(MlDsaParam::MlDsa65))
}
unsafe extern "C" fn sig_newctx_mldsa87(
    _provctx: *mut c_void,
    _propq: *const c_char,
) -> *mut c_void {
    sig_newctx_kind(KeyKind::MlDsa(MlDsaParam::MlDsa87))
}

unsafe extern "C" fn sig_freectx(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe {
            drop(Box::from_raw(ctx.cast::<SigCtx>()));
        }
    }
}

unsafe extern "C" fn sig_dupctx(ctx: *mut c_void) -> *mut c_void {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    let src = unsafe { &*ctx.cast::<SigCtx>() };
    let new_md = if !src.md_ctx.is_null() {
        let md = unsafe { EVP_MD_CTX_new() };
        if md.is_null() {
            return ptr::null_mut();
        }
        if unsafe { EVP_MD_CTX_copy_ex(md, src.md_ctx) } != 1 {
            unsafe {
                EVP_MD_CTX_free(md);
            }
            return ptr::null_mut();
        }
        md
    } else {
        ptr::null_mut()
    };
    Box::into_raw(Box::new(SigCtx {
        kind: src.kind,
        key: src.key.clone(),
        hash: src.hash,
        rsa_pad_mode: src.rsa_pad_mode,
        saltlen: src.saltlen,
        md_ctx: new_md,
    }))
    .cast::<c_void>()
}

unsafe extern "C" fn sig_set_ctx_params(ctx: *mut c_void, params: *const OSSL_PARAM) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    if params.is_null() {
        return 1;
    }
    let ctx = unsafe { &mut *ctx.cast::<SigCtx>() };

    unsafe {
        let p = OSSL_PARAM_locate_const(params, c"pad-mode".as_ptr());
        if !p.is_null() {
            if let Some(s) = read_param_str(p) {
                match s.to_ascii_lowercase().as_str() {
                    "pkcs1" => ctx.rsa_pad_mode = RsaSigPadMode::Pkcs1,
                    "pss" => ctx.rsa_pad_mode = RsaSigPadMode::Pss,
                    _ => return 0,
                }
            } else {
                let mut val: c_int = 0;
                if OSSL_PARAM_get_int(p, &mut val) == 1 {
                    match val {
                        RSA_PKCS1_PADDING => ctx.rsa_pad_mode = RsaSigPadMode::Pkcs1,
                        RSA_PKCS1_PSS_PADDING => ctx.rsa_pad_mode = RsaSigPadMode::Pss,
                        _ => return 0,
                    }
                } else {
                    return 0;
                }
            }
        }

        let p = OSSL_PARAM_locate_const(params, c"digest".as_ptr());
        if !p.is_null() {
            let Some(s) = read_param_str(p) else {
                return 0;
            };
            if !s.is_empty() {
                let Ok(cstr) = CString::new(s) else {
                    return 0;
                };
                let Some(h) = parse_md_name(cstr.as_ptr()) else {
                    return 0;
                };
                ctx.hash = Some(h);
            }
        }

        let p = OSSL_PARAM_locate_const(params, c"mgf1-digest".as_ptr());
        if !p.is_null() {
            let Some(s) = read_param_str(p) else {
                return 0;
            };
            if !s.is_empty() {
                let Ok(cstr) = CString::new(s) else {
                    return 0;
                };
                let Some(mgf1) = parse_md_name(cstr.as_ptr()) else {
                    return 0;
                };
                if let Some(digest) = ctx.hash
                    && digest != mgf1
                {
                    // SignRequest::RsaPss cannot express mismatched digests.
                    return 0;
                }
            }
        }

        let p = OSSL_PARAM_locate_const(params, c"saltlen".as_ptr());
        if !p.is_null() {
            if let Some(s) = read_param_str(p) {
                match s.to_ascii_lowercase().as_str() {
                    // Only DIGEST-length salts can be carried by SignRequest::RsaPss.
                    "digest" => ctx.saltlen = -1,
                    _ => return 0,
                }
            } else {
                let mut val: c_int = 0;
                if OSSL_PARAM_get_int(p, &mut val) == 1 {
                    if val != -1 {
                        return 0;
                    }
                    ctx.saltlen = val;
                } else {
                    return 0;
                }
            }
        }
    }
    1
}

static SIG_SETTABLE_PARAMS: [SyncOsslParam; 5] = [
    param_desc(c"pad-mode", OSSL_PARAM_UTF8_STRING),
    param_desc(c"digest", OSSL_PARAM_UTF8_STRING),
    param_desc(c"mgf1-digest", OSSL_PARAM_UTF8_STRING),
    param_desc(c"saltlen", OSSL_PARAM_UTF8_STRING),
    param_end(),
];

unsafe extern "C" fn sig_settable_ctx_params(
    _ctx: *mut c_void,
    _provctx: *mut c_void,
) -> *const OSSL_PARAM {
    SIG_SETTABLE_PARAMS.as_ptr().cast::<OSSL_PARAM>()
}

static SIG_GETTABLE_PARAMS: [SyncOsslParam; 4] = [
    param_desc(c"pad-mode", OSSL_PARAM_UTF8_STRING),
    param_desc(c"digest", OSSL_PARAM_UTF8_STRING),
    param_desc(c"saltlen", OSSL_PARAM_UTF8_STRING),
    param_end(),
];

unsafe extern "C" fn sig_gettable_ctx_params(
    _ctx: *mut c_void,
    _provctx: *mut c_void,
) -> *const OSSL_PARAM {
    SIG_GETTABLE_PARAMS.as_ptr().cast::<OSSL_PARAM>()
}

unsafe extern "C" fn sig_get_ctx_params(ctx: *mut c_void, params: *mut OSSL_PARAM) -> c_int {
    if ctx.is_null() || params.is_null() {
        return 0;
    }
    let ctx = unsafe { &*ctx.cast::<SigCtx>() };
    unsafe {
        let p = OSSL_PARAM_locate(params, c"pad-mode".as_ptr());
        if !p.is_null() {
            let dt = (*p).data_type;
            if dt == OSSL_PARAM_INTEGER {
                let v = match ctx.rsa_pad_mode {
                    RsaSigPadMode::Pkcs1 => RSA_PKCS1_PADDING,
                    RsaSigPadMode::Pss => RSA_PKCS1_PSS_PADDING,
                };
                if OSSL_PARAM_set_int(p, v) != 1 {
                    return 0;
                }
            } else {
                let s = match ctx.rsa_pad_mode {
                    RsaSigPadMode::Pkcs1 => c"pkcs1".as_ptr(),
                    RsaSigPadMode::Pss => c"pss".as_ptr(),
                };
                if OSSL_PARAM_set_utf8_string(p, s) != 1 {
                    return 0;
                }
            }
        }
        let p = OSSL_PARAM_locate(params, c"digest".as_ptr());
        if !p.is_null() {
            let s = match ctx.hash {
                Some(h) => hash_to_cstr(h).as_ptr(),
                None => c"".as_ptr(),
            };
            if OSSL_PARAM_set_utf8_string(p, s) != 1 {
                return 0;
            }
        }
        let p = OSSL_PARAM_locate(params, c"saltlen".as_ptr());
        if !p.is_null() {
            let dt = (*p).data_type;
            if dt == OSSL_PARAM_INTEGER {
                if OSSL_PARAM_set_int(p, ctx.saltlen) != 1 {
                    return 0;
                }
            } else {
                let s = match ctx.saltlen {
                    -1 => c"digest".as_ptr(),
                    -2 => c"auto".as_ptr(),
                    -3 => c"max".as_ptr(),
                    _ => c"digest".as_ptr(),
                };
                if OSSL_PARAM_set_utf8_string(p, s) != 1 {
                    return 0;
                }
            }
        }
    }
    1
}

unsafe extern "C" fn sig_sign_init(
    ctx: *mut c_void,
    provkey: *mut c_void,
    params: *const OSSL_PARAM,
) -> c_int {
    if ctx.is_null() || provkey.is_null() {
        return 0;
    }
    let ctx_ref = unsafe { &mut *ctx.cast::<SigCtx>() };
    let slot = unsafe { &*provkey.cast::<ProvKeySlot>() };
    let Some(data) = slot.inner.as_ref().and_then(ProvKeyInner::as_external) else {
        return 0;
    };
    ctx_ref.key = Some(Arc::clone(data));
    unsafe { sig_set_ctx_params(ctx, params) }
}

fn dispatch_sign_op(
    ctx: &SigCtx,
    data: &ExternalKeyData,
    input: &[u8],
    sig: *mut c_uchar,
    siglen: *mut size_t,
    sigsize: size_t,
) -> c_int {
    if siglen.is_null() {
        return 0;
    }
    let max_size = data.max_size as usize;
    if sig.is_null() {
        unsafe {
            *siglen = max_size;
        }
        return 1;
    }

    let req = match ctx.kind {
        KeyKind::Rsa => {
            let Some(hash) = ctx.hash else {
                return 0;
            };
            match ctx.rsa_pad_mode {
                RsaSigPadMode::Pkcs1 => SignRequest::RsaPkcs1 {
                    hash,
                    digest: input,
                },
                RsaSigPadMode::Pss => {
                    if ctx.saltlen != -1 {
                        // SignRequest::RsaPss always uses DIGEST-length salts.
                        return 0;
                    }
                    SignRequest::RsaPss {
                        hash,
                        digest: input,
                    }
                }
            }
        }
        KeyKind::Ec => {
            let Some(hash) = ctx.hash else {
                return 0;
            };
            SignRequest::Ecdsa {
                hash,
                digest: input,
            }
        }
        KeyKind::Ed25519 => SignRequest::Ed25519 { message: input },
        KeyKind::MlDsa(param) => SignRequest::MlDsa {
            param,
            message: input,
        },
    };

    let Ok(op) = data.provider.start_sign(&data.key, req) else {
        return 0;
    };
    let out_cap = sigsize.max(max_size);
    let Ok(bytes) = run_external_op(op, out_cap) else {
        return 0;
    };
    if bytes.len() > sigsize {
        return 0;
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), sig, bytes.len());
        *siglen = bytes.len();
    }
    1
}

unsafe extern "C" fn sig_sign(
    ctx: *mut c_void,
    sig: *mut c_uchar,
    siglen: *mut size_t,
    sigsize: size_t,
    tbs: *const c_uchar,
    tbslen: size_t,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    let ctx = unsafe { &*ctx.cast::<SigCtx>() };
    let Some(data) = &ctx.key else {
        return 0;
    };
    if sig.is_null() {
        if siglen.is_null() {
            return 0;
        }
        unsafe {
            *siglen = data.max_size as usize;
        }
        return 1;
    }
    let input = if tbslen == 0 {
        &[]
    } else if tbs.is_null() {
        return 0;
    } else {
        unsafe { slice::from_raw_parts(tbs, tbslen) }
    };
    dispatch_sign_op(ctx, data, input, sig, siglen, sigsize)
}

unsafe extern "C" fn sig_digest_sign_init(
    ctx: *mut c_void,
    mdname: *const c_char,
    provkey: *mut c_void,
    params: *const OSSL_PARAM,
) -> c_int {
    if ctx.is_null() || provkey.is_null() {
        return 0;
    }
    let ctx_ref = unsafe { &mut *ctx.cast::<SigCtx>() };
    let slot = unsafe { &*provkey.cast::<ProvKeySlot>() };
    let Some(data) = slot.inner.as_ref().and_then(ProvKeyInner::as_external) else {
        return 0;
    };
    ctx_ref.key = Some(Arc::clone(data));

    if !ctx_ref.kind.is_oneshot_no_digest() {
        let hash = if !mdname.is_null() {
            let s = unsafe { CStr::from_ptr(mdname) };
            if s.to_bytes().is_empty() {
                SignHash::Sha256
            } else {
                let Some(h) = parse_md_name(mdname) else {
                    return 0;
                };
                h
            }
        } else {
            SignHash::Sha256
        };
        ctx_ref.hash = Some(hash);

        if ctx_ref.md_ctx.is_null() {
            ctx_ref.md_ctx = unsafe { EVP_MD_CTX_new() };
            if ctx_ref.md_ctx.is_null() {
                return 0;
            }
        }
        let md = hash_to_evp_md(hash);
        if md.is_null() || unsafe { EVP_DigestInit_ex(ctx_ref.md_ctx, md, ptr::null_mut()) } != 1 {
            return 0;
        }
    }

    unsafe { sig_set_ctx_params(ctx, params) }
}

unsafe extern "C" fn sig_digest_sign_update(
    ctx: *mut c_void,
    data: *const c_uchar,
    datalen: size_t,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    let ctx = unsafe { &mut *ctx.cast::<SigCtx>() };
    if ctx.md_ctx.is_null() {
        return 0;
    }
    if datalen == 0 {
        return 1;
    }
    if data.is_null() {
        return 0;
    }
    unsafe { EVP_DigestUpdate(ctx.md_ctx, data.cast::<c_void>(), datalen) }
}

unsafe extern "C" fn sig_digest_sign_final(
    ctx: *mut c_void,
    sig: *mut c_uchar,
    siglen: *mut size_t,
    sigsize: size_t,
) -> c_int {
    if ctx.is_null() || siglen.is_null() {
        return 0;
    }
    let ctx = unsafe { &mut *ctx.cast::<SigCtx>() };
    let Some(data) = &ctx.key else {
        return 0;
    };
    if sig.is_null() {
        unsafe {
            *siglen = data.max_size as usize;
        }
        return 1;
    }
    if ctx.md_ctx.is_null() {
        return 0;
    }
    let mut digest = [0u8; 64];
    let mut dlen: c_uint = 0;
    if unsafe { EVP_DigestFinal_ex(ctx.md_ctx, digest.as_mut_ptr(), &mut dlen) } != 1 {
        return 0;
    }
    dispatch_sign_op(ctx, data, &digest[..dlen as usize], sig, siglen, sigsize)
}

unsafe extern "C" fn sig_digest_sign(
    ctx: *mut c_void,
    sig: *mut c_uchar,
    siglen: *mut size_t,
    sigsize: size_t,
    tbs: *const c_uchar,
    tbslen: size_t,
) -> c_int {
    if ctx.is_null() || siglen.is_null() {
        return 0;
    }
    let ctx = unsafe { &mut *ctx.cast::<SigCtx>() };
    let Some(data) = &ctx.key else {
        return 0;
    };
    if sig.is_null() {
        unsafe {
            *siglen = data.max_size as usize;
        }
        return 1;
    }

    let input = if tbslen == 0 {
        &[]
    } else if tbs.is_null() {
        return 0;
    } else {
        unsafe { slice::from_raw_parts(tbs, tbslen) }
    };

    if ctx.kind.is_oneshot_no_digest() {
        return dispatch_sign_op(ctx, data, input, sig, siglen, sigsize);
    }

    if ctx.md_ctx.is_null() {
        return 0;
    }
    if !input.is_empty()
        && unsafe { EVP_DigestUpdate(ctx.md_ctx, input.as_ptr().cast::<c_void>(), input.len()) }
            != 1
    {
        return 0;
    }
    let mut digest = [0u8; 64];
    let mut dlen: c_uint = 0;
    if unsafe { EVP_DigestFinal_ex(ctx.md_ctx, digest.as_mut_ptr(), &mut dlen) } != 1 {
        return 0;
    }
    dispatch_sign_op(ctx, data, &digest[..dlen as usize], sig, siglen, sigsize)
}

macro_rules! sig_dispatch {
    ($name:ident, $new_fn:ident) => {
        static $name: [OsslDispatch; 14] = [
            dispatch!(OSSL_FUNC_SIGNATURE_NEWCTX, $new_fn),
            dispatch!(OSSL_FUNC_SIGNATURE_FREECTX, sig_freectx),
            dispatch!(OSSL_FUNC_SIGNATURE_DUPCTX, sig_dupctx),
            dispatch!(OSSL_FUNC_SIGNATURE_SIGN_INIT, sig_sign_init),
            dispatch!(OSSL_FUNC_SIGNATURE_SIGN, sig_sign),
            dispatch!(OSSL_FUNC_SIGNATURE_DIGEST_SIGN_INIT, sig_digest_sign_init),
            dispatch!(
                OSSL_FUNC_SIGNATURE_DIGEST_SIGN_UPDATE,
                sig_digest_sign_update
            ),
            dispatch!(OSSL_FUNC_SIGNATURE_DIGEST_SIGN_FINAL, sig_digest_sign_final),
            dispatch!(OSSL_FUNC_SIGNATURE_DIGEST_SIGN, sig_digest_sign),
            dispatch!(OSSL_FUNC_SIGNATURE_GET_CTX_PARAMS, sig_get_ctx_params),
            dispatch!(
                OSSL_FUNC_SIGNATURE_GETTABLE_CTX_PARAMS,
                sig_gettable_ctx_params
            ),
            dispatch!(OSSL_FUNC_SIGNATURE_SET_CTX_PARAMS, sig_set_ctx_params),
            dispatch!(
                OSSL_FUNC_SIGNATURE_SETTABLE_CTX_PARAMS,
                sig_settable_ctx_params
            ),
            DISPATCH_END,
        ];
    };
}

sig_dispatch!(RSA_SIG_DISPATCH, sig_newctx_rsa);
sig_dispatch!(EC_SIG_DISPATCH, sig_newctx_ec);
sig_dispatch!(ED25519_SIG_DISPATCH, sig_newctx_ed25519);
sig_dispatch!(MLDSA44_SIG_DISPATCH, sig_newctx_mldsa44);
sig_dispatch!(MLDSA65_SIG_DISPATCH, sig_newctx_mldsa65);
sig_dispatch!(MLDSA87_SIG_DISPATCH, sig_newctx_mldsa87);

static SIGNATURE_ALGS: [OsslAlgorithm; 7] = [
    OsslAlgorithm {
        algorithm_names: c"RSA:rsaEncryption".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: RSA_SIG_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external RSA signature".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ECDSA".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: EC_SIG_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ECDSA signature".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ED25519".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: ED25519_SIG_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external Ed25519 signature".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ML-DSA-44".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: MLDSA44_SIG_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ML-DSA-44 signature".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ML-DSA-65".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: MLDSA65_SIG_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ML-DSA-65 signature".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: c"ML-DSA-87".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: MLDSA87_SIG_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external ML-DSA-87 signature".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: ptr::null(),
        property_definition: ptr::null(),
        implementation: ptr::null(),
        algorithm_description: ptr::null(),
    },
];

/* ---------------- ASYM_CIPHER (RSA Decrypt) ---------------- */

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AsymDecryptPadMode {
    Pkcs1,
    None,
    TlsPkcs1,
}

struct AsymCtx {
    key: Option<Arc<ExternalKeyData>>,
    pad_mode: AsymDecryptPadMode,
    tls_client_version: Option<u32>,
    tls_negotiated_version: Option<u32>,
}

unsafe extern "C" fn asym_newctx(_provctx: *mut c_void) -> *mut c_void {
    Box::into_raw(Box::new(AsymCtx {
        key: None,
        pad_mode: AsymDecryptPadMode::Pkcs1,
        tls_client_version: None,
        tls_negotiated_version: None,
    }))
    .cast::<c_void>()
}

unsafe extern "C" fn asym_freectx(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe {
            drop(Box::from_raw(ctx.cast::<AsymCtx>()));
        }
    }
}

unsafe extern "C" fn asym_dupctx(ctx: *mut c_void) -> *mut c_void {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    let src = unsafe { &*ctx.cast::<AsymCtx>() };
    Box::into_raw(Box::new(AsymCtx {
        key: src.key.clone(),
        pad_mode: src.pad_mode,
        tls_client_version: src.tls_client_version,
        tls_negotiated_version: src.tls_negotiated_version,
    }))
    .cast::<c_void>()
}

unsafe extern "C" fn asym_set_ctx_params(ctx: *mut c_void, params: *const OSSL_PARAM) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    if params.is_null() {
        return 1;
    }
    let ctx = unsafe { &mut *ctx.cast::<AsymCtx>() };
    unsafe {
        let p = OSSL_PARAM_locate_const(params, c"pad-mode".as_ptr());
        if !p.is_null() {
            if let Some(s) = read_param_str(p) {
                match s.to_ascii_lowercase().as_str() {
                    "pkcs1" => ctx.pad_mode = AsymDecryptPadMode::Pkcs1,
                    "none" => ctx.pad_mode = AsymDecryptPadMode::None,
                    "tls-pkcs1" => ctx.pad_mode = AsymDecryptPadMode::TlsPkcs1,
                    _ => return 0,
                }
            } else {
                let mut val: c_int = 0;
                if OSSL_PARAM_get_int(p, &mut val) == 1 {
                    match val {
                        RSA_PKCS1_PADDING => ctx.pad_mode = AsymDecryptPadMode::Pkcs1,
                        RSA_NO_PADDING => ctx.pad_mode = AsymDecryptPadMode::None,
                        RSA_PKCS1_WITH_TLS_PADDING => ctx.pad_mode = AsymDecryptPadMode::TlsPkcs1,
                        _ => return 0,
                    }
                } else {
                    return 0;
                }
            }
        }

        let p = OSSL_PARAM_locate_const(params, c"tls-client-version".as_ptr());
        if !p.is_null() {
            let mut val: c_uint = 0;
            if OSSL_PARAM_get_uint(p, &mut val) == 1 {
                ctx.tls_client_version = Some(val);
            } else {
                return 0;
            }
        }

        let p = OSSL_PARAM_locate_const(params, c"tls-negotiated-version".as_ptr());
        if !p.is_null() {
            let mut val: c_uint = 0;
            if OSSL_PARAM_get_uint(p, &mut val) == 1 {
                ctx.tls_negotiated_version = Some(val);
            } else {
                return 0;
            }
        }
    }
    1
}

static ASYM_SETTABLE_PARAMS: [SyncOsslParam; 4] = [
    param_desc(c"pad-mode", OSSL_PARAM_UTF8_STRING),
    param_desc(c"tls-client-version", OSSL_PARAM_UNSIGNED_INTEGER),
    param_desc(c"tls-negotiated-version", OSSL_PARAM_UNSIGNED_INTEGER),
    param_end(),
];

unsafe extern "C" fn asym_settable_ctx_params(
    _ctx: *mut c_void,
    _provctx: *mut c_void,
) -> *const OSSL_PARAM {
    ASYM_SETTABLE_PARAMS.as_ptr().cast::<OSSL_PARAM>()
}

static ASYM_GETTABLE_PARAMS: [SyncOsslParam; 4] = [
    param_desc(c"pad-mode", OSSL_PARAM_UTF8_STRING),
    param_desc(c"tls-client-version", OSSL_PARAM_UNSIGNED_INTEGER),
    param_desc(c"tls-negotiated-version", OSSL_PARAM_UNSIGNED_INTEGER),
    param_end(),
];

unsafe extern "C" fn asym_gettable_ctx_params(
    _ctx: *mut c_void,
    _provctx: *mut c_void,
) -> *const OSSL_PARAM {
    ASYM_GETTABLE_PARAMS.as_ptr().cast::<OSSL_PARAM>()
}

unsafe extern "C" fn asym_get_ctx_params(ctx: *mut c_void, params: *mut OSSL_PARAM) -> c_int {
    if ctx.is_null() || params.is_null() {
        return 0;
    }
    let ctx = unsafe { &*ctx.cast::<AsymCtx>() };
    unsafe {
        let p = OSSL_PARAM_locate(params, c"pad-mode".as_ptr());
        if !p.is_null() {
            let dt = (*p).data_type;
            if dt == OSSL_PARAM_INTEGER {
                let v = match ctx.pad_mode {
                    AsymDecryptPadMode::Pkcs1 => RSA_PKCS1_PADDING,
                    AsymDecryptPadMode::None => RSA_NO_PADDING,
                    AsymDecryptPadMode::TlsPkcs1 => RSA_PKCS1_WITH_TLS_PADDING,
                };
                if OSSL_PARAM_set_int(p, v) != 1 {
                    return 0;
                }
            } else {
                let s = match ctx.pad_mode {
                    AsymDecryptPadMode::Pkcs1 => c"pkcs1".as_ptr(),
                    AsymDecryptPadMode::None => c"none".as_ptr(),
                    AsymDecryptPadMode::TlsPkcs1 => c"tls-pkcs1".as_ptr(),
                };
                if OSSL_PARAM_set_utf8_string(p, s) != 1 {
                    return 0;
                }
            }
        }
        let p = OSSL_PARAM_locate(params, c"tls-client-version".as_ptr());
        if !p.is_null()
            && let Some(v) = ctx.tls_client_version
            && OSSL_PARAM_set_uint(p, v) != 1
        {
            return 0;
        }
        let p = OSSL_PARAM_locate(params, c"tls-negotiated-version".as_ptr());
        if !p.is_null()
            && let Some(v) = ctx.tls_negotiated_version
            && OSSL_PARAM_set_uint(p, v) != 1
        {
            return 0;
        }
    }
    1
}

unsafe extern "C" fn asym_decrypt_init(
    ctx: *mut c_void,
    provkey: *mut c_void,
    params: *const OSSL_PARAM,
) -> c_int {
    if ctx.is_null() || provkey.is_null() {
        return 0;
    }
    let ctx_ref = unsafe { &mut *ctx.cast::<AsymCtx>() };
    let slot = unsafe { &*provkey.cast::<ProvKeySlot>() };
    let Some(data) = slot.inner.as_ref().and_then(ProvKeyInner::as_external) else {
        return 0;
    };
    ctx_ref.key = Some(Arc::clone(data));
    ctx_ref.pad_mode = AsymDecryptPadMode::Pkcs1;
    ctx_ref.tls_client_version = None;
    ctx_ref.tls_negotiated_version = None;
    unsafe { asym_set_ctx_params(ctx, params) }
}

unsafe extern "C" fn asym_decrypt(
    ctx: *mut c_void,
    out: *mut c_uchar,
    outlen: *mut size_t,
    outsize: size_t,
    input: *const c_uchar,
    inlen: size_t,
) -> c_int {
    if ctx.is_null() || outlen.is_null() {
        return 0;
    }
    let ctx = unsafe { &*ctx.cast::<AsymCtx>() };
    let Some(data) = &ctx.key else {
        return 0;
    };
    let max_size = data.max_size as usize;
    if out.is_null() {
        unsafe {
            *outlen = max_size;
        }
        return 1;
    }
    if input.is_null() || inlen == 0 {
        return 0;
    }
    let ciphertext = unsafe { slice::from_raw_parts(input, inlen) };
    let padding = match ctx.pad_mode {
        AsymDecryptPadMode::Pkcs1 | AsymDecryptPadMode::TlsPkcs1 => RsaDecryptPadding::Pkcs1,
        AsymDecryptPadMode::None => RsaDecryptPadding::None,
    };

    let Ok(op) = data.provider.start_decrypt(
        &data.key,
        DecryptRequest {
            padding,
            ciphertext,
        },
    ) else {
        return 0;
    };

    let out_cap = outsize.max(max_size);
    let result = run_external_op(op, out_cap);

    if ctx.pad_mode == AsymDecryptPadMode::TlsPkcs1 || ctx.tls_client_version.is_some() {
        const TLS_PMS_LEN: usize = 48;
        if outsize < TLS_PMS_LEN {
            return 0;
        }
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Vec::new(),
            Err(_) => return 0,
        };
        let valid = if bytes.len() == TLS_PMS_LEN {
            let ver = ((bytes[0] as u32) << 8) | (bytes[1] as u32);
            let match_client = ctx.tls_client_version.is_none_or(|v| v == ver);
            let match_neg = ctx.tls_negotiated_version.is_some_and(|v| v == ver);
            match_client || match_neg
        } else {
            false
        };
        if valid {
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), out, TLS_PMS_LEN);
                *outlen = TLS_PMS_LEN;
            }
            return 1;
        }
        // RFC 5246 §7.4.7.1: substitute random 48-byte PMS on bad padding/version.
        let mut fake = [0u8; TLS_PMS_LEN];
        if rand_bytes(&mut fake).is_err() {
            return 0;
        }
        unsafe {
            ptr::copy_nonoverlapping(fake.as_ptr(), out, TLS_PMS_LEN);
            *outlen = TLS_PMS_LEN;
        }
        return 1;
    }

    let Ok(bytes) = result else {
        return 0;
    };
    if bytes.len() > outsize {
        return 0;
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *outlen = bytes.len();
    }
    1
}

static RSA_ASYM_DISPATCH: [OsslDispatch; 10] = [
    dispatch!(OSSL_FUNC_ASYM_CIPHER_NEWCTX, asym_newctx),
    dispatch!(OSSL_FUNC_ASYM_CIPHER_FREECTX, asym_freectx),
    dispatch!(OSSL_FUNC_ASYM_CIPHER_DUPCTX, asym_dupctx),
    dispatch!(OSSL_FUNC_ASYM_CIPHER_DECRYPT_INIT, asym_decrypt_init),
    dispatch!(OSSL_FUNC_ASYM_CIPHER_DECRYPT, asym_decrypt),
    dispatch!(OSSL_FUNC_ASYM_CIPHER_GET_CTX_PARAMS, asym_get_ctx_params),
    dispatch!(
        OSSL_FUNC_ASYM_CIPHER_GETTABLE_CTX_PARAMS,
        asym_gettable_ctx_params
    ),
    dispatch!(OSSL_FUNC_ASYM_CIPHER_SET_CTX_PARAMS, asym_set_ctx_params),
    dispatch!(
        OSSL_FUNC_ASYM_CIPHER_SETTABLE_CTX_PARAMS,
        asym_settable_ctx_params
    ),
    DISPATCH_END,
];

static ASYM_CIPHER_ALGS: [OsslAlgorithm; 2] = [
    OsslAlgorithm {
        algorithm_names: c"RSA:rsaEncryption".as_ptr(),
        property_definition: PROP_DEF.as_ptr(),
        implementation: RSA_ASYM_DISPATCH.as_ptr(),
        algorithm_description: c"VEY external RSA decrypt".as_ptr(),
    },
    OsslAlgorithm {
        algorithm_names: ptr::null(),
        property_definition: ptr::null(),
        implementation: ptr::null(),
        algorithm_description: ptr::null(),
    },
];
