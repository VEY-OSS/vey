/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::Context;
use arc_swap::ArcSwapOption;

use vey_types::metrics::{MetricTagMap, NodeName};
use vey_types::net::{AlpnProtocol, OpensslServerConfig, OpensslTicketKey, RollingTicketer};

use crate::site::{Site, SiteContext, SiteEgress};

pub(crate) struct HttpGuardHost {
    site_ctx: SiteContext,
    tls_server: Option<OpensslServerConfig>,
}

impl HttpGuardHost {
    pub(super) fn try_build(
        site: Arc<Site>,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
        use_keyless: bool,
        server: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> anyhow::Result<Self> {
        let tenant = site.tenant_owner();
        let tls_server = if let Some(builder) = site.tls_server_builder() {
            let keyless = crate::keyless::site_keyless_provider(
                &site,
                tenant.as_ref().map(|(user, _)| user.as_ref()),
                use_keyless,
            )?;
            let server = builder
                .build_with_external_key_provider(
                    Some(vec![
                        AlpnProtocol::Http2,
                        AlpnProtocol::Http11,
                        AlpnProtocol::Http10,
                    ]),
                    ticketer,
                    keyless,
                )
                .context("failed to build tls server")?;
            Some(server)
        } else {
            None
        };

        let egress = Arc::new(SiteEgress::new(site.config()));
        let site_ctx = SiteContext::new(site, egress, server, server_extra_tags, tenant);
        Ok(HttpGuardHost {
            site_ctx,
            tls_server,
        })
    }

    pub(crate) fn site(&self) -> &Arc<Site> {
        self.site_ctx.site()
    }

    pub(crate) fn site_context(&self) -> SiteContext {
        self.site_ctx.clone()
    }

    pub(crate) fn tls_server(&self) -> Option<&OpensslServerConfig> {
        self.tls_server.as_ref()
    }
}
