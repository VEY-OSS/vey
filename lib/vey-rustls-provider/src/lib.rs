/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::anyhow;
use cfg_if::cfg_if;
use rustls::crypto::CryptoProvider;

const PROVIDER_NAME: Option<&str> = option_env!("VEY_RUSTLS_PROVIDER");

#[cfg(feature = "rustls-ring")]
#[expect(deprecated)]
fn ring_default_provider() -> CryptoProvider {
    // ring has no post-quantum key exchange, so rustls deprecates this
    // provider. It is still the one selected by the rustls-ring feature.
    rustls::crypto::ring::default_provider()
}

pub fn default_provider() -> Arc<CryptoProvider> {
    cfg_if! {
        if #[cfg(any(feature = "rustls-aws-lc", feature = "rustls-aws-lc-fips"))] {
            Arc::new(rustls::crypto::aws_lc_rs::default_provider())
        } else if #[cfg(feature = "rustls-ring")] {
            Arc::new(ring_default_provider())
        } else {
            compile_error!("no rustls provider can be used")
        }
    }
}

pub fn install_default() -> anyhow::Result<()> {
    // TODO use cfg_select

    cfg_if! {
        if #[cfg(any(feature = "rustls-aws-lc", feature = "rustls-aws-lc-fips"))] {
            default_provider()
                .as_ref()
                .clone()
                .install_default()
                .map_err(|e| anyhow!("failed to install aws-lc provider: {e:?}"))
        } else if #[cfg(feature = "rustls-ring")] {
            default_provider()
                .as_ref()
                .clone()
                .install_default()
                .map_err(|e| anyhow!("failed to install ring provider: {e:?}"))
        } else {
            compile_error!("no rustls provider can be used")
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
        cfg_if! {
            if #[cfg(feature = "rustls-aws-lc-fips")] {
                assert_eq!(name, "aws-lc-fips");
            } else if #[cfg(feature = "rustls-aws-lc")] {
                assert_eq!(name, "aws-lc");
            } else if #[cfg(feature = "rustls-ring")] {
                assert_eq!(name, "ring");
            } else {
                compile_error!("no rustls provider feature enabled for tests");
            }
        }
    }
}
