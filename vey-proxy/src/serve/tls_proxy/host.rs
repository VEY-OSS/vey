/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::Context;

use vey_openssl::ExternalKeyProvider;
use vey_types::net::{OpensslServerConfig, OpensslTicketKey, RollingTicketer};

use crate::site::{Site, SiteEgress};

pub(crate) struct TlsProxyHost {
    site: Arc<Site>,
    egress: Arc<SiteEgress>,
    tls_server: OpensslServerConfig,
}

impl TlsProxyHost {
    pub(super) fn try_build(
        site: Arc<Site>,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
        keyless: Option<Arc<dyn ExternalKeyProvider>>,
    ) -> anyhow::Result<Option<Self>> {
        let Some(builder) = site.tls_server_builder() else {
            return Ok(None);
        };
        let tls_server = builder
            .build_with_external_key_provider(None, ticketer, keyless)
            .context("failed to build tls server")?;

        let egress = Arc::new(SiteEgress::new(site.config()));
        Ok(Some(TlsProxyHost {
            site,
            egress,
            tls_server,
        }))
    }

    pub(crate) fn site(&self) -> &Arc<Site> {
        &self.site
    }

    #[inline]
    pub(crate) fn egress(&self) -> &Arc<SiteEgress> {
        &self.egress
    }

    pub(crate) fn tls_server(&self) -> &OpensslServerConfig {
        &self.tls_server
    }
}
