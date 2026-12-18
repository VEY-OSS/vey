/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::env;

#[allow(clippy::unusual_byte_groupings)]
const MIN_OPENSSL_VERSION: u64 = 0x3_05_00_00_0;
#[allow(clippy::unusual_byte_groupings)]
const MIN_TONGSUO_VERSION: u64 = 0x8_05_00_00_0;

fn version_number(var: &str) -> Option<u64> {
    let text = env::var(var).ok()?;
    Some(u64::from_str_radix(&text, 16).unwrap_or_else(|_| panic!("invalid {var} value {text:?}")))
}

/// OpenSSL >= 3.5.0 and Tongsuo >= 8.5.0 are required. Both ship ASYNC_JOB.
fn require_async_engine(version_var: &str, min: u64, requirement: &str) {
    let version = version_number(version_var)
        .unwrap_or_else(|| panic!("vey-openssl requires {requirement} ({version_var} is not set)"));
    assert!(
        version >= min,
        "vey-openssl requires {requirement} (found version 0x{version:x})"
    );
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(libressl)");
    println!("cargo:rustc-check-cfg=cfg(tongsuo)");
    println!("cargo:rustc-check-cfg=cfg(boringssl)");
    println!("cargo:rustc-check-cfg=cfg(awslc)");
    println!("cargo:rustc-check-cfg=cfg(awslc_fips)");
    println!("cargo:rustc-check-cfg=cfg(async_engine)");
    println!("cargo:rustc-check-cfg=cfg(dtls_batch)");

    let async_engine = if env::var("DEP_OPENSSL_LIBRESSL").is_ok() {
        println!("cargo:rustc-cfg=libressl");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=LibreSSL");
        false
    } else if env::var("DEP_OPENSSL_TONGSUO").is_ok() {
        println!("cargo:rustc-cfg=tongsuo");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=Tongsuo");
        require_async_engine(
            "DEP_OPENSSL_TONGSUO_VERSION_NUMBER",
            MIN_TONGSUO_VERSION,
            "Tongsuo >= 8.5.0",
        );
        // Tongsuo >= 8.5.0 is OpenSSL 3.5 and exposes BIO_sendmmsg / BIO_recvmmsg.
        println!("cargo:rustc-cfg=dtls_batch");
        true
    } else if env::var("DEP_OPENSSL_BORINGSSL").is_ok() {
        println!("cargo:rustc-cfg=boringssl");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=BoringSSL");
        false
    } else if env::var("DEP_OPENSSL_AWSLC_FIPS").is_ok() {
        println!("cargo:rustc-cfg=awslc");
        println!("cargo:rustc-cfg=awslc_fips");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=AWS-LC-FIPS");
        false
    } else if env::var("DEP_OPENSSL_AWSLC").is_ok() {
        println!("cargo:rustc-cfg=awslc");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=AWS-LC");
        false
    } else {
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=OpenSSL");
        require_async_engine(
            "DEP_OPENSSL_VERSION_NUMBER",
            MIN_OPENSSL_VERSION,
            "OpenSSL >= 3.5.0",
        );
        // OpenSSL >= 3.2 exposes BIO_sendmmsg / BIO_recvmmsg. 3.5 is the floor here.
        println!("cargo:rustc-cfg=dtls_batch");
        true
    };

    if async_engine {
        println!("cargo:rustc-cfg=async_engine");
    }
}
