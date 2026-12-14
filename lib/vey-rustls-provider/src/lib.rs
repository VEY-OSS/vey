/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::anyhow;
use rustls::crypto::CryptoProvider;

const PROVIDER_NAME: Option<&str> = option_env!("VEY_RUSTLS_PROVIDER");

pub fn default_provider() -> Arc<CryptoProvider> {
    cfg_select! {
        any(feature = "rustls-aws-lc", feature = "rustls-aws-lc-fips") => {
            Arc::new(rustls::crypto::aws_lc_rs::default_provider())
        }
        feature = "rustls-ring" => {{
            // ring has no post-quantum key exchange, so rustls deprecates this
            // provider. It is still the one selected by the rustls-ring feature.
            #[expect(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            Arc::new(provider)
        }}
        _ => {
            compile_error!("no rustls provider can be used");
        }
    }
}

pub fn install_default() -> anyhow::Result<()> {
    let provider = default_provider().as_ref().clone();
    cfg_select! {
        any(feature = "rustls-aws-lc", feature = "rustls-aws-lc-fips") => {
            provider
                .install_default()
                .map_err(|e| anyhow!("failed to install aws-lc provider: {e:?}"))
        }
        feature = "rustls-ring" => {
            provider
                .install_default()
                .map_err(|e| anyhow!("failed to install ring provider: {e:?}"))
        }
        _ => {
            compile_error!("no rustls provider can be used");
        }
    }
}

pub fn provider_name() -> Option<&'static str> {
    PROVIDER_NAME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_default_succeeds() {
        install_default().expect("default rustls provider should install");
    }

    #[test]
    fn provider_name_matches_enabled_feature() {
        let name = provider_name().expect("build script should set provider name");
        cfg_select! {
            feature = "rustls-aws-lc-fips" => {
                assert_eq!(name, "aws-lc-fips");
            }
            feature = "rustls-aws-lc" => {
                assert_eq!(name, "aws-lc");
            }
            feature = "rustls-ring" => {
                assert_eq!(name, "ring");
            }
            _ => {
                compile_error!("no rustls provider feature enabled for tests");
            }
        }
    }
}
