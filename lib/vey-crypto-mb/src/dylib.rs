/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Runtime `dlopen` of Intel shared libraries.
//!
//! `VEY_CRYPTO_MB_SO` / `VEY_IPSEC_MB_SO` is tried first. A missing or unusable
//! value is replaced by `ldconfig -p`: every `libcrypto_mb.so*` or
//! `libIPSec_MB.so*` whose arch tag and ELF class/machine match the libc this
//! process has loaded, highest soname first. These libraries are x86_64.

use std::cmp::Ordering;
use std::env;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::Read;
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use libc::dlsym;

pub(crate) struct Loaded {
    // Kept alive for the process. Function pointers point into this mapping.
    _handle: *mut c_void,
}

// The handle is only dropped by `dlclose` on a failed probe. A kept `Loaded`
// stays on one thread of ownership inside `OnceLock`.
unsafe impl Send for Loaded {}
unsafe impl Sync for Loaded {}

/// Open `env_key` when that file exports `symbols`. Otherwise probe `ldconfig -p`
/// for `soname_base` (`libcrypto_mb`, `libIPSec_MB`).
pub(crate) fn open_library(
    env_key: &'static str,
    soname_base: &str,
    symbols: &[&CStr],
    deepbind: bool,
) -> Option<Loaded> {
    let flags = dlopen_flags(deepbind);
    let configured = env::var(env_key).ok().map(|value| value.trim().to_string());
    let configured = configured.filter(|value| !value.is_empty());
    if let Some(path) = &configured {
        match open_one(path, flags, symbols) {
            Ok(loaded) => {
                log::info!("loaded {path} ({env_key})");
                return Some(loaded);
            }
            Err(err) => {
                log::warn!("{env_key}={path} failed to load ({err}); probing ldconfig");
            }
        }
    }
    let snap = ldconfig();
    for path in ranked_paths(&snap.entries, soname_base, &snap.tag) {
        if configured.as_deref() == Some(path.as_str()) {
            continue;
        }
        if let Some(native) = snap.elf {
            match elf_kind(Path::new(&path)) {
                Some(kind) if kind == native => {}
                _ => continue,
            }
        }
        match open_one(&path, flags, symbols) {
            Ok(loaded) => {
                log::info!("loaded {path} (ldconfig)");
                return Some(loaded);
            }
            Err(err) => {
                log::debug!("ldconfig: skip {path}: {err}");
            }
        }
    }
    None
}

impl Loaded {
    pub(crate) fn symbol<T>(&self, name: &CStr) -> Option<T> {
        let sym = unsafe { dlsym(self._handle, name.as_ptr()) };
        if sym.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&sym) })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ElfKind {
    class: u8,
    machine: u16,
}

struct LdEntry {
    name: String,
    arch: String,
    path: String,
}

struct Ldconfig {
    entries: Vec<LdEntry>,
    tag: String,
    elf: Option<ElfKind>,
}

fn ldconfig() -> &'static Ldconfig {
    static CACHE: OnceLock<Ldconfig> = OnceLock::new();
    CACHE.get_or_init(|| {
        let entries = ldconfig_stdout()
            .map(|text| parse_ldconfig(&text))
            .unwrap_or_default();
        let libc = mapped_libc();
        let elf = libc.as_deref().and_then(elf_kind);
        let tag = libc
            .as_deref()
            .map(|path| native_tag(&entries, path))
            .unwrap_or_default();
        Ldconfig { entries, tag, elf }
    })
}

fn ldconfig_stdout() -> Option<String> {
    for bin in ["ldconfig", "/usr/sbin/ldconfig", "/sbin/ldconfig"] {
        let Ok(output) = Command::new(bin).arg("-p").output() else {
            continue;
        };
        if output.status.success() {
            return Some(String::from_utf8_lossy(&output.stdout).into_owned());
        }
    }
    log::debug!("ldconfig -p failed; Intel libraries will not be probed");
    None
}

fn parse_ldconfig(text: &str) -> Vec<LdEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let Some((left, path)) = line.split_once("=>") else {
            continue;
        };
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        let left = left.trim();
        let Some(name) = left.split_whitespace().next() else {
            continue;
        };
        let arch = left
            .find('(')
            .and_then(|start| {
                let rest = &left[start + 1..];
                rest.find(')').map(|end| rest[..end].to_string())
            })
            .unwrap_or_default();
        entries.push(LdEntry {
            name: name.to_string(),
            arch,
            path: path.to_string(),
        });
    }
    entries
}

fn ranked_paths(entries: &[LdEntry], soname_base: &str, tag: &str) -> Vec<String> {
    let mut matched: Vec<&LdEntry> = entries
        .iter()
        .filter(|entry| is_soname(&entry.name, soname_base))
        .filter(|entry| tag.is_empty() || entry.arch == tag)
        .collect();
    matched.sort_by(|left, right| {
        cmp_version_desc(&version_rank(&left.name), &version_rank(&right.name))
            .then_with(|| left.name.cmp(&right.name))
    });
    let mut paths = Vec::new();
    for entry in matched {
        if !paths.iter().any(|path| path == &entry.path) {
            paths.push(entry.path.clone());
        }
    }
    paths
}

fn is_soname(name: &str, base: &str) -> bool {
    let stem = format!("{base}.so");
    name == stem || name.starts_with(&format!("{stem}."))
}

fn version_rank(name: &str) -> Vec<u64> {
    let Some((_, after)) = name.split_once(".so") else {
        return Vec::new();
    };
    after
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Higher soname first. An unversioned `libfoo.so` sorts after numbered sonames.
fn cmp_version_desc(left: &[u64], right: &[u64]) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (lhs, rhs) in left.iter().zip(right.iter()) {
                match rhs.cmp(lhs) {
                    Ordering::Equal => {}
                    other => return other,
                }
            }
            right.len().cmp(&left.len())
        }
    }
}

fn mapped_libc() -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in text.lines() {
        let Some(path) = line
            .split_whitespace()
            .rev()
            .find(|field| field.starts_with('/'))
        else {
            continue;
        };
        if path.contains("/libc.so") || path.contains("/libc-") {
            return Some(PathBuf::from(path));
        }
    }
    None
}

fn native_tag(entries: &[LdEntry], libc_path: &Path) -> String {
    let want = std::fs::canonicalize(libc_path).unwrap_or_else(|_| libc_path.to_path_buf());
    for entry in entries {
        if entry.name != "libc.so.6" {
            continue;
        }
        let path = Path::new(&entry.path);
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if real == want {
            return entry.arch.clone();
        }
    }
    String::new()
}

fn elf_kind(path: &Path) -> Option<ElfKind> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 20];
    file.read_exact(&mut buf).ok()?;
    if buf[0..4] != [0x7f, b'E', b'L', b'F'] {
        return None;
    }
    let class = buf[4];
    let machine = match buf[5] {
        1 => u16::from_le_bytes([buf[18], buf[19]]),
        2 => u16::from_be_bytes([buf[18], buf[19]]),
        _ => return None,
    };
    Some(ElfKind { class, machine })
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

#[cfg(target_env = "gnu")]
fn dlopen_flags(deepbind: bool) -> c_int {
    let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
    if deepbind {
        flags | libc::RTLD_DEEPBIND
    } else {
        flags
    }
}

#[cfg(not(target_env = "gnu"))]
fn dlopen_flags(deepbind: bool) -> c_int {
    if deepbind {
        log::warn!(
            "RTLD_DEEPBIND is unavailable; libIPSec_MB may fail its ML-DSA self-test \
             when OpenSSL exports ml_dsa_poly_ntt_*_avx2"
        );
    }
    libc::RTLD_NOW | libc::RTLD_LOCAL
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

    fn sample() -> &'static str {
        "\tlibcrypto_mb.so.2 (libc6,x86-64) => /lib/libcrypto_mb.so.2\n\
         \tlibcrypto_mb.so.11 (libc6,x86-64) => /lib/libcrypto_mb.so.11\n\
         \tlibcrypto_mb.so.9 (libc6,x86-64) => /lib/libcrypto_mb.so.9\n\
         \tlibcrypto_mb.so (libc6,x86-64) => /lib/libcrypto_mb.so\n\
         \tlibcrypto_mb.so.1.10 (libc6,x86-64) => /lib/libcrypto_mb.so.1.10\n\
         \tlibcrypto_mb.so.30 (libc6,i386) => /lib/i386/libcrypto_mb.so.30\n\
         \tlibIPSec_MB.so.1 (libc6,AArch64) => /lib/libIPSec_MB.so.1\n\
         \tlibc.so.6 (libc6,x86-64) => /lib/x86_64-linux-gnu/libc.so.6\n"
    }

    #[test]
    fn ldconfig_ranks_native_sonames_highest_first() {
        let entries = parse_ldconfig(sample());
        let paths = ranked_paths(&entries, "libcrypto_mb", "libc6,x86-64");
        assert_eq!(
            paths,
            [
                "/lib/libcrypto_mb.so.11",
                "/lib/libcrypto_mb.so.9",
                "/lib/libcrypto_mb.so.2",
                "/lib/libcrypto_mb.so.1.10",
                "/lib/libcrypto_mb.so",
            ]
        );
    }

    #[test]
    fn ldconfig_keeps_every_soname_of_the_native_arch() {
        let entries = parse_ldconfig(sample());
        let paths = ranked_paths(&entries, "libIPSec_MB", "libc6,AArch64");
        assert_eq!(paths, ["/lib/libIPSec_MB.so.1"]);
        assert!(ranked_paths(&entries, "libIPSec_MB", "libc6,x86-64").is_empty());
    }

    #[test]
    fn elf_kind_reads_class_and_machine() {
        let path = std::env::temp_dir().join(format!("vey-crypto-mb-elf-{}", std::process::id()));
        let mut buf = [0u8; 20];
        buf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        buf[4] = 2;
        buf[5] = 1;
        buf[18] = 62;
        std::fs::write(&path, buf).unwrap();
        assert_eq!(
            elf_kind(&path),
            Some(ElfKind {
                class: 2,
                machine: 62
            })
        );
        let _ = std::fs::remove_file(&path);
    }
}
