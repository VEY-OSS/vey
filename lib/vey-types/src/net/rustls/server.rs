/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
#[cfg(feature = "quinn")]
use quinn::crypto::rustls::QuicServerConfig;
use rustls::server::{ProducesTickets, WebPkiClientVerifier};
use rustls::{RootCertStore, ServerConfig};
use rustls_pki_types::CertificateDer;

use super::{
    MultipleCertResolver, RustlsCertificatePair, RustlsNoSessionTicketer, RustlsServerConfigExt,
};
use crate::net::tls::AlpnProtocol;
#[cfg(feature = "openssl")]
use crate::net::{OpensslTicketKey, RollingTicketer};

#[derive(Clone)]
pub struct RustlsServerConfig {
    pub driver: Arc<ServerConfig>,
    pub accept_timeout: Duration,
}

#[cfg(feature = "quinn")]
#[derive(Clone)]
pub struct RustlsQuicServerConfig {
    pub driver: Arc<QuicServerConfig>,
    pub accept_timeout: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RustlsServerConfigBuilder {
    cert_pairs: Vec<RustlsCertificatePair>,
    client_auth: bool,
    client_auth_certs: Option<Vec<CertificateDer<'static>>>,
    use_session_ticket: bool,
    no_session_cache: bool,
    accept_timeout: Duration,
}

impl RustlsServerConfigBuilder {
    pub fn empty() -> Self {
        RustlsServerConfigBuilder {
            cert_pairs: Vec::with_capacity(1),
            client_auth: false,
            client_auth_certs: None,
            use_session_ticket: true,
            no_session_cache: false,
            accept_timeout: Duration::from_secs(10),
        }
    }

    pub fn check(&self) -> anyhow::Result<()> {
        if self.cert_pairs.is_empty() {
            return Err(anyhow!("no cert pair is set"));
        }

        Ok(())
    }

    pub fn set_use_session_ticket(&mut self, enable: bool) {
        self.use_session_ticket = enable;
    }

    pub fn set_disable_session_ticket(&mut self, disable: bool) {
        self.use_session_ticket = !disable;
    }

    pub fn set_disable_session_cache(&mut self, disable: bool) {
        self.no_session_cache = disable;
    }

    pub fn enable_client_auth(&mut self) {
        self.client_auth = true;
    }

    pub fn set_client_auth_certificates(&mut self, certs: Vec<CertificateDer<'static>>) {
        self.client_auth_certs = Some(certs);
    }

    pub fn push_cert_pair(&mut self, cert_pair: RustlsCertificatePair) {
        self.cert_pairs.push(cert_pair);
    }

    #[inline]
    pub fn set_accept_timeout(&mut self, timeout: Duration) {
        self.accept_timeout = timeout;
    }

    #[inline]
    pub fn accept_timeout(&self) -> Duration {
        self.accept_timeout
    }

    /// Compare every field except [`accept_timeout`](Self::accept_timeout).
    ///
    /// Reload decisions use this together with [`accept_timeout_ne`](Self::accept_timeout_ne)
    /// so the timeout is not compared a second time inside a full `PartialEq`.
    pub fn ne_except_accept_timeout(&self, other: &Self) -> bool {
        self.cert_pairs != other.cert_pairs
            || self.client_auth != other.client_auth
            || self.client_auth_certs != other.client_auth_certs
            || self.use_session_ticket != other.use_session_ticket
            || self.no_session_cache != other.no_session_cache
    }

    #[inline]
    pub fn accept_timeout_ne(&self, other: &Self) -> bool {
        self.accept_timeout != other.accept_timeout
    }

    fn build_server_config<T>(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
        ticketer: Option<Arc<T>>,
    ) -> anyhow::Result<ServerConfig>
    where
        T: ProducesTickets + 'static,
    {
        let provider = vey_rustls_provider::default_provider();
        let config_builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| anyhow!("failed to set rustls protocol versions: {e}"))?;
        let config_builder = if self.client_auth {
            let mut root_store = RootCertStore::empty();
            if let Some(certs) = &self.client_auth_certs {
                for (i, cert) in certs.iter().enumerate() {
                    root_store.add(cert.clone()).map_err(|e| {
                        anyhow!("failed to add cert {i} as root certs for client auth: {e:?}")
                    })?;
                }
            } else {
                let certs = super::load_native_certs_for_rustls()?;
                for (i, cert) in certs.into_iter().enumerate() {
                    root_store.add(cert).map_err(|e| {
                        anyhow!(
                            "failed to add openssl ca cert {i} as root certs for client auth: {e:?}"
                        )
                    })?;
                }
            };
            let client_verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(root_store), provider)
                    .build()
                    .map_err(|e| anyhow!("failed to build client cert verifier: {e}"))?;
            config_builder.with_client_cert_verifier(client_verifier)
        } else {
            config_builder.with_no_client_auth()
        };

        let mut config = match self.cert_pairs.len() {
            0 => return Err(anyhow!("no cert pair set")),
            1 => {
                let cert_pair = &self.cert_pairs[0];
                config_builder
                    .with_single_cert(cert_pair.certs_owned(), cert_pair.key_owned())
                    .map_err(|e| anyhow!("failed to set server cert pair: {e:?}"))?
            }
            n => {
                let mut cert_resolver = MultipleCertResolver::with_capacity(n);
                for (i, pair) in self.cert_pairs.iter().enumerate() {
                    cert_resolver
                        .push_cert_pair(pair)
                        .context(format!("failed to set server cert pair #{i}"))?;
                }
                config_builder.with_cert_resolver(Arc::new(cert_resolver))
            }
        };

        config.set_session_cache(self.no_session_cache);
        config.set_session_ticketer(self.use_session_ticket, ticketer)?;

        if let Some(protocols) = alpn_protocols {
            for proto in protocols {
                config
                    .alpn_protocols
                    .push(proto.to_identification_sequence());
            }
        }

        Ok(config)
    }

    pub fn build_with_alpn_protocols<T>(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
        ticketer: Option<Arc<T>>,
    ) -> anyhow::Result<RustlsServerConfig>
    where
        T: ProducesTickets + 'static,
    {
        let config = self.build_server_config(alpn_protocols, ticketer)?;
        Ok(RustlsServerConfig {
            driver: Arc::new(config),
            accept_timeout: self.accept_timeout,
        })
    }

    #[cfg(feature = "openssl")]
    pub fn build_with_ticketer(
        &self,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
    ) -> anyhow::Result<RustlsServerConfig> {
        self.build_with_alpn_protocols(None, ticketer)
    }

    pub fn build(&self) -> anyhow::Result<RustlsServerConfig> {
        self.build_with_alpn_protocols::<RustlsNoSessionTicketer>(None, None)
    }

    #[cfg(feature = "quinn")]
    pub fn build_quic_with_alpn_protocols<T>(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
        ticketer: Option<Arc<T>>,
    ) -> anyhow::Result<RustlsQuicServerConfig>
    where
        T: ProducesTickets + 'static,
    {
        let config = self.build_server_config(alpn_protocols, ticketer)?;
        let quic_config = QuicServerConfig::try_from(config)
            .map_err(|e| anyhow!("invalid quic tls config: {e}"))?;
        Ok(RustlsQuicServerConfig {
            driver: Arc::new(quic_config),
            accept_timeout: self.accept_timeout,
        })
    }

    #[cfg(all(feature = "quinn", feature = "openssl"))]
    pub fn build_quic_with_ticketer(
        &self,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
    ) -> anyhow::Result<RustlsQuicServerConfig> {
        self.build_quic_with_alpn_protocols(None, ticketer)
    }

    #[cfg(feature = "quinn")]
    pub fn build_quic(&self) -> anyhow::Result<RustlsQuicServerConfig> {
        self.build_quic_with_alpn_protocols::<RustlsNoSessionTicketer>(None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts_match_eq(left: &RustlsServerConfigBuilder, right: &RustlsServerConfigBuilder) {
        let rest = left.ne_except_accept_timeout(right);
        let timeout = left.accept_timeout_ne(right);
        assert_eq!(left != right, rest || timeout);
        assert_eq!(timeout, left.accept_timeout() != right.accept_timeout());
    }

    #[test]
    fn diff_parts_cover_partial_eq() {
        let base = RustlsServerConfigBuilder::empty();
        parts_match_eq(&base, &base);

        let mut timeout = base.clone();
        timeout.set_accept_timeout(Duration::from_secs(3));
        parts_match_eq(&base, &timeout);
        assert!(base.accept_timeout_ne(&timeout));
        assert!(!base.ne_except_accept_timeout(&timeout));

        let mut cache = base.clone();
        cache.set_disable_session_cache(true);
        parts_match_eq(&base, &cache);
        assert!(base.ne_except_accept_timeout(&cache));
        assert!(!base.accept_timeout_ne(&cache));

        let mut both = timeout.clone();
        both.set_use_session_ticket(false);
        parts_match_eq(&base, &both);
        assert!(base.ne_except_accept_timeout(&both));
        assert!(base.accept_timeout_ne(&both));
    }
}
