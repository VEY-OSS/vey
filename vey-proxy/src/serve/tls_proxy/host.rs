/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::Context;
use arc_swap::ArcSwapOption;

use vey_types::metrics::{MetricTagMap, NodeName};
use vey_types::net::{OpensslServerConfig, OpensslTicketKey, RollingTicketer};

use crate::site::{Site, SiteContext, SiteEgress};

pub(crate) struct TlsProxyHost {
    site_ctx: SiteContext,
    tls_server: OpensslServerConfig,
}

impl TlsProxyHost {
    pub(super) fn try_build(
        site: Arc<Site>,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
        use_keyless: bool,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> anyhow::Result<Option<Self>> {
        let Some(builder) = site.tls_server_builder() else {
            return Ok(None);
        };
        let tenant = site.tenant_owner();
        let keyless = crate::keyless::site_keyless_provider(
            &site,
            tenant.as_ref().map(|(user, _)| user.as_ref()),
            use_keyless,
        )?;
        let tls_server = builder
            .build_with_external_key_provider(None, ticketer, keyless)
            .context("failed to build tls server")?;

        let egress = Arc::new(SiteEgress::new(site.config()));
        let site_ctx = SiteContext::new(site, egress, server, server_extra_tags, tenant);
        Ok(Some(TlsProxyHost {
            site_ctx,
            tls_server,
        }))
    }

    pub(crate) fn site(&self) -> &Arc<Site> {
        self.site_ctx.site()
    }

    pub(crate) fn site_context(&self) -> SiteContext {
        self.site_ctx.clone()
    }

    pub(crate) fn tls_server(&self) -> &OpensslServerConfig {
        &self.tls_server
    }
}
