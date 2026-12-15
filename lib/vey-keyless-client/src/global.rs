/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Process-wide Cloudflare Keyless client.
//!
//! The configuration is loaded once from the main config file. The request
//! pool is created on first use and is not rebuilt.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, anyhow};
use saphyr::Yaml;
use tokio::runtime::Handle;

use crate::{KeylessClientConfig, KeylessExternalKeyProvider};

static CONFIG: OnceLock<KeylessClientConfig> = OnceLock::new();
static PROVIDER: Mutex<Option<Arc<KeylessExternalKeyProvider>>> = Mutex::new(None);

pub fn load_config(value: &Yaml, lookup_dir: Option<&Path>) -> anyhow::Result<()> {
    let config = KeylessClientConfig::parse_yaml(value, lookup_dir)?;
    CONFIG
        .set(config)
        .map_err(|_| anyhow!("keyless config already set"))
}

pub fn provider_on(rt: &Handle) -> anyhow::Result<Arc<KeylessExternalKeyProvider>> {
    let mut slot = PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(provider) = slot.as_ref() {
        return Ok(Arc::clone(provider));
    }
    let config = CONFIG.get().context("keyless is not configured")?;
    let client = config.build_client_on(rt)?;
    let provider = Arc::new(KeylessExternalKeyProvider::new(client));
    *slot = Some(Arc::clone(&provider));
    Ok(provider)
}
