/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use anyhow::anyhow;
use openssl::ec::{EcGroup, EcKey};
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;

pub fn new_ec224() -> anyhow::Result<PKey<Private>> {
    let group = EcGroup::from_curve_name(Nid::SECP224R1)
        .map_err(|e| anyhow!("failed to get P-224 ec group: {e}"))?;
    new_ec(&group)
}

pub fn new_ec256() -> anyhow::Result<PKey<Private>> {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)
        .map_err(|e| anyhow!("failed to get P-256 ec group: {e}"))?;
    new_ec(&group)
}

pub fn new_ec384() -> anyhow::Result<PKey<Private>> {
    let group = EcGroup::from_curve_name(Nid::SECP384R1)
        .map_err(|e| anyhow!("failed to get P-384 ec group: {e}"))?;
    new_ec(&group)
}

pub fn new_ec521() -> anyhow::Result<PKey<Private>> {
    let group = EcGroup::from_curve_name(Nid::SECP521R1)
        .map_err(|e| anyhow!("failed to get P-521 ec group: {e}"))?;
    new_ec(&group)
}

#[cfg(not(osslconf = "OPENSSL_NO_SM2"))]
pub fn new_sm2() -> anyhow::Result<PKey<Private>> {
    let group = EcGroup::from_curve_name(Nid::SM2)
        .map_err(|e| anyhow!("failed to get SM2 ec group: {e}"))?;
    new_ec(&group)
}

fn new_ec(group: &EcGroup) -> anyhow::Result<PKey<Private>> {
    let ec_key = EcKey::generate(group).map_err(|e| anyhow!("failed to generate ec key: {e}"))?;
    PKey::from_ec_key(ec_key).map_err(|e| anyhow!("failed to convert ec key to pkey: {e}"))
}

pub fn new_ed25519() -> anyhow::Result<PKey<Private>> {
    PKey::generate_ed25519().map_err(|e| anyhow!("failed to generate ed25519 pkey: {e}"))
}

#[cfg(not(any(libressl, boringssl, awslc)))]
pub fn new_ed448() -> anyhow::Result<PKey<Private>> {
    PKey::generate_ed448().map_err(|e| anyhow!("failed to generate ed448 pkey: {e}"))
}

#[cfg(libressl)]
pub fn new_ed448() -> anyhow::Result<PKey<Private>> {
    Err(anyhow!("Curve448 is not supported by LibreSSL"))
}

#[cfg(boringssl)]
pub fn new_ed448() -> anyhow::Result<PKey<Private>> {
    Err(anyhow!("Curve448 is not supported by BoringSSL"))
}

#[cfg(awslc)]
pub fn new_ed448() -> anyhow::Result<PKey<Private>> {
    Err(anyhow!("Curve448 is not supported by AWS-LC"))
}

pub fn new_x25519() -> anyhow::Result<PKey<Private>> {
    PKey::generate_x25519().map_err(|e| anyhow!("failed to generate x25519 pkey: {e}"))
}

#[cfg(not(any(libressl, boringssl, awslc)))]
pub fn new_x448() -> anyhow::Result<PKey<Private>> {
    PKey::generate_x448().map_err(|e| anyhow!("failed to generate x448 pkey: {e}"))
}

#[cfg(libressl)]
pub fn new_x448() -> anyhow::Result<PKey<Private>> {
    Err(anyhow!("Curve448 is not supported by LibreSSL"))
}

#[cfg(boringssl)]
pub fn new_x448() -> anyhow::Result<PKey<Private>> {
    Err(anyhow!("Curve448 is not supported by BoringSSL"))
}

#[cfg(awslc)]
pub fn new_x448() -> anyhow::Result<PKey<Private>> {
    Err(anyhow!("Curve448 is not supported by AWS-LC"))
}

#[cfg(any(ossl350, boringssl, awslc))]
pub fn new_ml_dsa(param: openssl::pkey::MlDsaParam) -> anyhow::Result<PKey<Private>> {
    let mut seed = [0u8; openssl::pkey::MlDsaParam::SEED_LEN];
    openssl::rand::rand_bytes(&mut seed)
        .map_err(|e| anyhow!("failed to generate ML-DSA seed: {e}"))?;
    PKey::ml_dsa_from_seed(param, &seed)
        .map_err(|e| anyhow!("failed to generate {param:?} key: {e}"))
}

macro_rules! impl_new_ml_dsa {
    ($f:ident, $param:ident, $name:literal) => {
        pub fn $f() -> anyhow::Result<PKey<Private>> {
            #[cfg(any(ossl350, boringssl, awslc))]
            {
                new_ml_dsa(openssl::pkey::MlDsaParam::$param)
            }
            #[cfg(not(any(ossl350, boringssl, awslc)))]
            {
                Err(anyhow!(concat!($name, " is not supported")))
            }
        }
    };
}

impl_new_ml_dsa!(new_ml_dsa_44, MlDsa44, "ML-DSA-44");
impl_new_ml_dsa!(new_ml_dsa_65, MlDsa65, "ML-DSA-65");
impl_new_ml_dsa!(new_ml_dsa_87, MlDsa87, "ML-DSA-87");

pub fn new_rsa(bits: u32) -> anyhow::Result<PKey<Private>> {
    let rsa_key =
        Rsa::generate(bits).map_err(|e| anyhow!("failed to generate rsa {bits} keypair: {e}"))?;
    PKey::from_rsa(rsa_key).map_err(|e| anyhow!("failed to convert rsa key to pkey: {e}"))
}
