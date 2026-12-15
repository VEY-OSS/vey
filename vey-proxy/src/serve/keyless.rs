/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::Context;

use vey_openssl::ExternalKeyProvider;

pub(crate) fn keyless_provider(
    enabled: bool,
) -> anyhow::Result<Option<Arc<dyn ExternalKeyProvider>>> {
    if !enabled {
        return Ok(None);
    }
    let rt = vey_daemon::runtime::main_handle().context("main runtime handle is not set")?;
    let provider = vey_keyless_client::global::provider_on(&rt)?;
    Ok(Some(provider))
}
