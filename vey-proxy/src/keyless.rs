/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::{Context, anyhow};

use vey_openssl::ExternalKeyProvider;

use crate::auth::User;
use crate::site::Site;

pub(crate) fn keyless_provider(
    enabled: bool,
) -> anyhow::Result<Option<Arc<dyn ExternalKeyProvider>>> {
    if !enabled {
        return Ok(None);
    }
    let rt = vey_daemon::runtime::main_handle().context("main runtime handle is not set")?;
    let provider = vey_keyless_client::global::provider_on(rt)?;
    Ok(Some(provider))
}

pub(crate) fn site_keyless_provider(
    site: &Site,
    tenant: Option<&User>,
    use_keyless: bool,
) -> anyhow::Result<Option<Arc<dyn ExternalKeyProvider>>> {
    let Some(builder) = site.tls_server_builder() else {
        return Ok(None);
    };

    if site.use_tenant_keyless()
        && let Some(user) = tenant
        && let Some(provider) = user.keyless_provider()?
    {
        return Ok(Some(provider));
    }
    if use_keyless {
        return keyless_provider(true);
    }
    if builder.has_external_private_key() {
        return Err(anyhow!("external private key requires use_keyless"));
    }
    Ok(None)
}
