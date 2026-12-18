/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Runtime `dlopen` of distro-packaged Intel shared libraries.

use std::env;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};

use libc::dlsym;

const DISTRO_LIB_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/usr/lib",
    "/usr/local/lib",
    "/usr/local/lib64",
];

pub(crate) struct Loaded {
    // Kept alive for the process. Function pointers point into this mapping.
    _handle: *mut c_void,
}

// The handle is only dropped by `dlclose` on a failed probe. A kept `Loaded`
// stays on one thread of ownership inside `OnceLock`.
unsafe impl Send for Loaded {}
unsafe impl Sync for Loaded {}

pub(crate) struct Search {
    paths: Vec<String>,
    exclusive: bool,
}

pub(crate) fn search(env_key: &str, soname: &str, versions: &[&str]) -> Search {
    match env::var(env_key) {
        Ok(value) if !value.trim().is_empty() => Search {
            paths: vec![value.trim().to_string()],
            exclusive: true,
        },
        _ => Search {
            paths: default_paths(soname, versions),
            exclusive: false,
        },
    }
}

pub(crate) fn default_paths(soname: &str, versions: &[&str]) -> Vec<String> {
    let mut paths = Vec::new();
    for dir in DISTRO_LIB_DIRS {
        for version in versions {
            paths.push(format!("{dir}/{soname}.so{version}"));
        }
    }
    for version in versions {
        paths.push(format!("{soname}.so{version}"));
    }
    paths
}

impl Loaded {
    pub(crate) fn open(
        env_key: &str,
        search: &Search,
        symbols: &[&CStr],
        deepbind: bool,
    ) -> Option<Self> {
        let flags = dlopen_flags(deepbind);
        let mut exclusive_error = None;
        for path in &search.paths {
            match open_one(path, flags, symbols) {
                Ok(loaded) => {
                    log::info!("loaded {path} ({env_key})");
                    return Some(loaded);
                }
                Err(err) => {
                    if search.exclusive {
                        exclusive_error = Some(err);
                        break;
                    }
                    log::debug!("{env_key}: skip {path}: {err}");
                }
            }
        }
        if search.exclusive {
            let err = exclusive_error.unwrap_or_else(|| "dlopen failed".to_string());
            log::warn!(
                "{env_key}={} failed to load ({err}); the Intel path will not be used",
                search.paths.first().map(String::as_str).unwrap_or("")
            );
        }
        None
    }

    pub(crate) fn symbol<T>(&self, name: &CStr) -> Option<T> {
        let sym = unsafe { dlsym(self._handle, name.as_ptr()) };
        if sym.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&sym) })
    }
}

fn open_one(path: &str, flags: c_int, symbols: &[&CStr]) -> Result<Loaded, String> {
    let c_path = CString::new(path).map_err(|_| "path contains an interior nul".to_string())?;
    unsafe { libc::dlerror() };
    let handle = unsafe { libc::dlopen(c_path.as_ptr(), flags) };
    if handle.is_null() {
        return Err(dlerror_message());
    }
    let loaded = Loaded { _handle: handle };
    for name in symbols {
        if loaded.symbol::<usize>(name).is_none() {
            unsafe { libc::dlclose(handle) };
            let missing = name.to_string_lossy();
            return Err(format!("missing symbol {missing}"));
        }
    }
    Ok(loaded)
}

fn dlopen_flags(deepbind: bool) -> c_int {
    #[cfg(target_env = "gnu")]
    {
        let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
        if deepbind {
            flags | libc::RTLD_DEEPBIND
        } else {
            flags
        }
    }
    #[cfg(not(target_env = "gnu"))]
    {
        if deepbind {
            log::warn!(
                "RTLD_DEEPBIND is unavailable; libIPSec_MB may fail its ML-DSA self-test \
                 when OpenSSL exports ml_dsa_poly_ntt_*_avx2"
            );
        }
        libc::RTLD_NOW | libc::RTLD_LOCAL
    }
}

fn dlerror_message() -> String {
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        return "dlopen failed".to_string();
    }
    unsafe { CStr::from_ptr(err as *const c_char) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distro_paths_list_packaged_sonames_before_the_loader_search() {
        let paths = default_paths("libcrypto_mb", &[".13", ".12", ".11", ""]);
        assert_eq!(paths[0], "/usr/lib/x86_64-linux-gnu/libcrypto_mb.so.13");
        assert!(paths.iter().any(|p| p == "/usr/lib64/libcrypto_mb.so.11"));
        assert!(
            !paths
                .iter()
                .any(|p| p == "/usr/lib/x86_64-linux-gnu/libIPSec_MB.so.2")
        );
        assert_eq!(paths.last().map(String::as_str), Some("libcrypto_mb.so"));
    }

    #[test]
    fn ipsec_distro_paths_prefer_the_ml_dsa_soname() {
        let paths = default_paths("libIPSec_MB", &[".3", ".2", ".1", ""]);
        assert_eq!(paths[0], "/usr/lib/x86_64-linux-gnu/libIPSec_MB.so.3");
        assert!(paths.iter().any(|p| p == "/usr/lib64/libIPSec_MB.so.1"));
        assert!(paths.iter().any(|p| p == "/usr/local/lib/libIPSec_MB.so.3"));
        assert_eq!(paths.last().map(String::as_str), Some("libIPSec_MB.so"));
    }

    #[test]
    fn missing_explicit_path_does_not_fall_through() {
        let search = Search {
            paths: vec!["/no/such/libcrypto_mb.so".to_string()],
            exclusive: true,
        };
        let loaded = Loaded::open("VEY_CRYPTO_MB_SO_TEST", &search, &[], false);
        assert!(loaded.is_none());
    }
}
