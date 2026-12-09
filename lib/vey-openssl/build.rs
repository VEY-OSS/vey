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

fn main() {
    println!("cargo:rustc-check-cfg=cfg(libressl)");
    println!("cargo:rustc-check-cfg=cfg(tongsuo)");
    println!("cargo:rustc-check-cfg=cfg(boringssl)");
    println!("cargo:rustc-check-cfg=cfg(awslc)");
    println!("cargo:rustc-check-cfg=cfg(awslc_fips)");
    // OpenSSL/Tongsuo ASYNC_JOB engine. The `async-job` feature itself is
    // backend-agnostic and always exports the external private-key API.
    println!("cargo:rustc-check-cfg=cfg(async_engine)");

    if env::var("DEP_OPENSSL_LIBRESSL").is_ok() {
        println!("cargo:rustc-cfg=libressl");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=LibreSSL");
    } else if env::var("DEP_OPENSSL_TONGSUO").is_ok() {
        if let Ok(version) = env::var("DEP_OPENSSL_TONGSUO_VERSION_NUMBER") {
            let version = u64::from_str_radix(&version, 16).unwrap();
            assert!(
                version >= MIN_TONGSUO_VERSION,
                "vey-openssl requires Tongsuo >= 8.5.0 (found version 0x{version:x})"
            );
        }
        println!("cargo:rustc-cfg=tongsuo");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=Tongsuo");
    } else if env::var("DEP_OPENSSL_BORINGSSL").is_ok() {
        println!("cargo:rustc-cfg=boringssl");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=BoringSSL");
    } else if env::var("DEP_OPENSSL_AWSLC_FIPS").is_ok() {
        println!("cargo:rustc-cfg=awslc");
        println!("cargo:rustc-cfg=awslc_fips");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=AWS-LC-FIPS");
    } else if env::var("DEP_OPENSSL_AWSLC").is_ok() {
        println!("cargo:rustc-cfg=awslc");
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=AWS-LC");
    } else {
        if let Ok(version) = env::var("DEP_OPENSSL_VERSION_NUMBER") {
            let version = u64::from_str_radix(&version, 16).unwrap();
            assert!(
                version >= MIN_OPENSSL_VERSION,
                "vey-openssl requires OpenSSL >= 3.5.0 (found version 0x{version:x})"
            );
        }
        println!("cargo:rustc-env=VEY_OPENSSL_VARIANT=OpenSSL");
    }

    let async_job = env::var("CARGO_FEATURE_ASYNC_JOB").is_ok();
    let other_backend = env::var("DEP_OPENSSL_LIBRESSL").is_ok()
        || env::var("DEP_OPENSSL_BORINGSSL").is_ok()
        || env::var("DEP_OPENSSL_AWSLC").is_ok()
        || env::var("DEP_OPENSSL_AWSLC_FIPS").is_ok();
    if async_job && !other_backend {
        println!("cargo:rustc-cfg=async_engine");
    }
}
