/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::time::Duration;

use anyhow::anyhow;
use log::warn;
#[cfg(tongsuo)]
use openssl::ssl::SslOptions;
use openssl::ssl::{Ssl, SslConnector, SslContext, SslContextBuilder, SslMethod, SslVerifyMode};
use openssl::x509::X509;
use openssl::x509::store::X509StoreBuilder;

use super::{
    DEFAULT_HANDSHAKE_TIMEOUT, MINIMAL_HANDSHAKE_TIMEOUT, OpensslClientSessionCache,
    OpensslSessionCacheConfig,
};
use crate::net::{Host, TlsAlpn, TlsServerName, TlsVersion, UpstreamAddr};

#[derive(Clone)]
struct ContextPair {
    ssl_context: SslContext,
    session_cache: Option<OpensslClientSessionCache>,
}

impl ContextPair {
    pub fn build_ssl(
        &self,
        server_name: Option<&TlsServerName>,
        upstream: &UpstreamAddr,
        alpn_ext: Option<&TlsAlpn>,
    ) -> anyhow::Result<Ssl> {
        let mut ssl =
            Ssl::new(&self.ssl_context).map_err(|e| anyhow!("failed to get new Ssl state: {e}"))?;
        if let Some(name) = server_name {
            let verify_param = ssl.param_mut();
            verify_param
                .set_host(name.as_ref())
                .map_err(|e| anyhow!("failed to set cert verify domain: {e}"))?;
            ssl.set_hostname(name.as_ref())
                .map_err(|e| anyhow!("failed to set sni hostname: {e}"))?;
        }
        if let Some(cache) = &self.session_cache {
            if let Some(name) = server_name {
                let cache_name = Host::from(name);
                cache.find_and_set_cache(&mut ssl, &cache_name, upstream.port())?;
            } else {
                cache.find_and_set_cache(&mut ssl, upstream.host(), upstream.port())?;
            }
        }
        if let Some(v) = alpn_ext {
            ssl.set_alpn_protos(v.wired_list_sequence())
                .map_err(|e| anyhow!("failed to set alpn protocols: {e}"))?;
        }
        Ok(ssl)
    }
}

#[derive(Clone)]
pub struct OpensslInterceptionClientConfig {
    ssl_context_pair: ContextPair,
    #[cfg(tongsuo)]
    tlcp_context_pair: ContextPair,
    pub insecure: bool,
    pub handshake_timeout: Duration,
}

impl OpensslInterceptionClientConfig {
    pub fn build_ssl(
        &self,
        server_name: Option<&TlsServerName>,
        upstream: &UpstreamAddr,
        alpn_ext: Option<&TlsAlpn>,
    ) -> anyhow::Result<Ssl> {
        self.ssl_context_pair
            .build_ssl(server_name, upstream, alpn_ext)
    }

    #[cfg(tongsuo)]
    pub fn build_tlcp(
        &self,
        server_name: Option<&TlsServerName>,
        upstream: &UpstreamAddr,
        alpn_ext: Option<&TlsAlpn>,
    ) -> anyhow::Result<Ssl> {
        self.tlcp_context_pair
            .build_ssl(server_name, upstream, alpn_ext)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpensslInterceptionClientConfigBuilder {
    min_tls_version: Option<TlsVersion>,
    max_tls_version: Option<TlsVersion>,
    ca_certs: Vec<Vec<u8>>,
    no_default_ca_certs: bool,
    handshake_timeout: Duration,
    session_cache: OpensslSessionCacheConfig,
    key_exchange_groups: String,
    use_ocsp_stapling: bool,
    #[cfg(not(libressl))]
    enable_sct: bool,
    #[cfg(any(awslc, boringssl))]
    enable_grease: bool,
    #[cfg(any(awslc, boringssl))]
    permute_extensions: bool,
    insecure: bool,
}

impl Default for OpensslInterceptionClientConfigBuilder {
    fn default() -> Self {
        OpensslInterceptionClientConfigBuilder {
            min_tls_version: None,
            max_tls_version: None,
            ca_certs: Vec::new(),
            no_default_ca_certs: false,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            session_cache: OpensslSessionCacheConfig::new_for_many(),
            key_exchange_groups: String::default(),
            use_ocsp_stapling: false,
            #[cfg(not(libressl))]
            enable_sct: false,
            #[cfg(any(awslc, boringssl))]
            enable_grease: false,
            #[cfg(any(awslc, boringssl))]
            permute_extensions: false,
            insecure: false,
        }
    }
}

impl OpensslInterceptionClientConfigBuilder {
    pub fn check(&mut self) -> anyhow::Result<()> {
        if self.handshake_timeout < MINIMAL_HANDSHAKE_TIMEOUT {
            self.handshake_timeout = MINIMAL_HANDSHAKE_TIMEOUT;
        }

        Ok(())
    }

    pub fn set_min_tls_version(&mut self, version: TlsVersion) {
        self.min_tls_version = Some(version);
    }

    pub fn set_max_tls_version(&mut self, version: TlsVersion) {
        self.max_tls_version = Some(version);
    }

    pub fn set_ca_certificates(&mut self, certs: Vec<X509>) -> anyhow::Result<()> {
        let mut all_der = Vec::with_capacity(certs.len());
        for (i, cert) in certs.into_iter().enumerate() {
            let bytes = cert
                .to_der()
                .map_err(|e| anyhow!("failed to encode ca certificate #{i}: {e}"))?;
            all_der.push(bytes);
        }
        self.ca_certs = all_der;
        Ok(())
    }

    pub fn set_no_default_ca_certificates(&mut self) {
        self.no_default_ca_certs = true;
    }

    pub fn set_handshake_timeout(&mut self, timeout: Duration) {
        self.handshake_timeout = timeout;
    }

    #[inline]
    pub fn set_no_session_cache(&mut self) {
        self.session_cache.set_no_session_cache();
    }

    #[inline]
    pub fn set_session_cache_sites_count(&mut self, max: usize) {
        self.session_cache.set_sites_count(max);
    }

    #[inline]
    pub fn set_session_cache_each_capacity(&mut self, cap: usize) {
        self.session_cache.set_each_capacity(cap);
    }

    #[inline]
    pub fn set_key_exchange_groups(&mut self, groups: String) {
        self.key_exchange_groups = groups;
    }

    #[inline]
    pub fn set_use_ocsp_stapling(&mut self, enable: bool) {
        self.use_ocsp_stapling = enable;
    }

    #[inline]
    #[cfg(not(libressl))]
    pub fn set_enable_sct(&mut self, enable: bool) {
        self.enable_sct = enable;
    }

    #[inline]
    #[cfg(libressl)]
    pub fn set_enable_sct(&mut self, _enable: bool) {
        warn!("SCT can not be enabled for LibreSSL");
    }

    #[inline]
    #[cfg(any(awslc, boringssl))]
    pub fn set_enable_grease(&mut self, enable: bool) {
        self.enable_grease = enable;
    }

    #[cfg(not(any(awslc, boringssl)))]
    pub fn set_enable_grease(&mut self, _enable: bool) {
        warn!("grease can only be set for BoringSSL variants");
    }

    #[cfg(any(awslc, boringssl))]
    pub fn set_permute_extensions(&mut self, enable: bool) {
        self.permute_extensions = enable;
    }

    #[cfg(not(any(awslc, boringssl)))]
    pub fn set_permute_extensions(&mut self, _enable: bool) {
        warn!("permute extensions can only be set for BoringSSL variants");
    }

    pub fn set_insecure(&mut self, enable: bool) {
        self.insecure = enable;
    }

    fn set_verify(&self, builder: &mut SslContextBuilder) {
        if self.insecure {
            warn!(
                "Tls Insecure Mode: Tls Peer (server) cert vertification is no longer enforced for this Context!"
            );
            builder.set_verify(SslVerifyMode::NONE);
        } else {
            builder.set_verify(SslVerifyMode::PEER);
        }
    }

    fn build_set_tls_version(&self, ctx_builder: &mut SslContextBuilder) -> anyhow::Result<()> {
        if let Some(version) = self.min_tls_version {
            ctx_builder
                .set_min_proto_version(Some(version.into()))
                .map_err(|e| anyhow!("failed to set min ssl version to {version}: {e}"))?;
        }
        if let Some(version) = self.max_tls_version {
            ctx_builder
                .set_max_proto_version(Some(version.into()))
                .map_err(|e| anyhow!("failed to set max ssl version to {version}: {e}"))?;
        }
        Ok(())
    }

    fn build_set_verify_cert_store(
        &self,
        ctx_builder: &mut SslContextBuilder,
    ) -> anyhow::Result<()> {
        let mut store_builder = X509StoreBuilder::new()
            .map_err(|e| anyhow!("failed to create ca cert store builder: {e}"))?;
        if !self.no_default_ca_certs {
            store_builder
                .set_default_paths()
                .map_err(|e| anyhow!("failed to load default ca certs: {e}"))?;
        }
        for (i, cert) in self.ca_certs.iter().enumerate() {
            let ca_cert = X509::from_der(cert.as_slice()).unwrap();
            store_builder
                .add_cert(ca_cert)
                .map_err(|e| anyhow!("failed to add ca certificate #{i}: {e}"))?;
        }
        #[cfg(not(libressl))]
        ctx_builder
            .set_verify_cert_store(store_builder.build())
            .map_err(|e| anyhow!("failed to set verify ca certs: {e}"))?;
        #[cfg(libressl)]
        ctx_builder.set_cert_store(store_builder.build());
        Ok(())
    }

    #[cfg(any(awslc, boringssl, all(tongsuo, not(tongsuo850))))]
    fn build_set_cert_compression(
        &self,
        ctx_builder: &mut SslContextBuilder,
    ) -> anyhow::Result<()> {
        use openssl::ssl::CertCompressionAlgorithm;

        ctx_builder
            .add_cert_decompression_alg(CertCompressionAlgorithm::BROTLI, |in_buf, out_buf| {
                use std::io::Read;

                let mut decompressor = brotli_decompressor::Decompressor::new(in_buf, 4096);
                if decompressor.read_exact(out_buf).is_err() {
                    return 0;
                }

                let mut extra = [0u8; 1];
                match decompressor.read(&mut extra) {
                    Ok(0) => out_buf.len(),
                    _ => 0,
                }
            })
            .map_err(|e| anyhow!("failed to add brotli cert decompression algorithm: {e}"))?;
        // zlib and zstd is not used in chromium by default

        Ok(())
    }

    #[cfg(any(awslc, boringssl))]
    fn build_ssl_context(&self) -> anyhow::Result<ContextPair> {
        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        self.build_set_tls_version(&mut ctx_builder)?;

        if !self.key_exchange_groups.is_empty() {
            ctx_builder
                .set_groups_list(&self.key_exchange_groups)
                .map_err(|e| anyhow!("failed to set supported elliptic curve groups: {e}"))?;
        }

        if self.use_ocsp_stapling {
            ctx_builder.enable_ocsp_stapling();
            // TODO check OCSP response
        }

        if self.enable_sct {
            ctx_builder.enable_signed_cert_timestamps();
            // TODO check SCT list for AWS-LC or BoringSSL
        }

        if self.enable_grease {
            ctx_builder.set_grease_enabled(true);
        }
        if self.permute_extensions {
            ctx_builder.set_permute_extensions(true);
        }

        self.build_set_cert_compression(&mut ctx_builder)?;

        self.build_set_verify_cert_store(&mut ctx_builder)?;

        let session_cache = self.session_cache.set_for_client(&mut ctx_builder)?;

        Ok(ContextPair {
            ssl_context: ctx_builder.build().into_context(),
            session_cache,
        })
    }

    #[cfg(libressl)]
    fn build_ssl_context(&self) -> anyhow::Result<ContextPair> {
        use openssl::ssl::StatusType;

        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        self.build_set_tls_version(&mut ctx_builder)?;

        if !self.key_exchange_groups.is_empty() {
            ctx_builder
                .set_groups_list(&self.key_exchange_groups)
                .map_err(|e| anyhow!("failed to set supported elliptic curve groups: {e}"))?;
        }

        if self.use_ocsp_stapling {
            ctx_builder
                .set_status_type(StatusType::OCSP)
                .map_err(|e| anyhow!("failed to enable OCSP status request: {e}"))?;
            // TODO check OCSP response
        }

        self.build_set_verify_cert_store(&mut ctx_builder)?;

        let session_cache = self.session_cache.set_for_client(&mut ctx_builder)?;

        Ok(ContextPair {
            ssl_context: ctx_builder.build().into_context(),
            session_cache,
        })
    }

    #[cfg(not(any(awslc, boringssl, libressl)))]
    fn build_ssl_context(&self) -> anyhow::Result<ContextPair> {
        use openssl::ssl::{SslCtValidationMode, StatusType};

        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        self.build_set_tls_version(&mut ctx_builder)?;

        if !self.key_exchange_groups.is_empty() {
            ctx_builder
                .set_groups_list(&self.key_exchange_groups)
                .map_err(|e| anyhow!("failed to set supported elliptic curve groups: {e}"))?;
        }

        if self.use_ocsp_stapling {
            ctx_builder
                .set_status_type(StatusType::OCSP)
                .map_err(|e| anyhow!("failed to enable OCSP status request: {e}"))?;
            // TODO check OCSP response
        }

        if self.enable_sct {
            ctx_builder
                .enable_ct(SslCtValidationMode::PERMISSIVE)
                .map_err(|e| anyhow!("failed to enable SCT: {e}"))?;
        }

        #[cfg(all(tongsuo, not(tongsuo850)))]
        self.build_set_cert_compression(&mut ctx_builder)?;

        self.build_set_verify_cert_store(&mut ctx_builder)?;

        let session_cache = self.session_cache.set_for_client(&mut ctx_builder)?;

        Ok(ContextPair {
            ssl_context: ctx_builder.build().into_context(),
            session_cache,
        })
    }

    #[cfg(tongsuo)]
    fn build_tlcp_context(&self) -> anyhow::Result<ContextPair> {
        use openssl::ssl::{SslCtValidationMode, StatusType};

        let mut ctx_builder = SslConnector::builder(SslMethod::ntls_client())
            .map_err(|e| anyhow!("failed to create tlcp context builder: {e}"))?;
        // NTLS 0x0101 compares as <= TLS 1.0, so Tongsuo inserts an empty
        // fragment unless this is set. TLCP already uses an explicit IV.
        ctx_builder.set_options(SslOptions::DONT_INSERT_EMPTY_FRAGMENTS);

        self.set_verify(&mut ctx_builder);

        if !self.key_exchange_groups.is_empty() {
            ctx_builder
                .set_groups_list(&self.key_exchange_groups)
                .map_err(|e| anyhow!("failed to set supported elliptic curve groups: {e}"))?;
        }

        if self.use_ocsp_stapling {
            ctx_builder
                .set_status_type(StatusType::OCSP)
                .map_err(|e| anyhow!("failed to enable OCSP status request: {e}"))?;
            // TODO check OCSP response
        }

        if self.enable_sct {
            ctx_builder
                .enable_ct(SslCtValidationMode::PERMISSIVE)
                .map_err(|e| anyhow!("failed to enable SCT: {e}"))?;
        }

        #[cfg(not(tongsuo850))]
        self.build_set_cert_compression(&mut ctx_builder)?;

        self.build_set_verify_cert_store(&mut ctx_builder)?;

        let session_cache = self.session_cache.set_for_client(&mut ctx_builder)?;

        Ok(ContextPair {
            ssl_context: ctx_builder.build().into_context(),
            session_cache,
        })
    }

    pub fn build(&self) -> anyhow::Result<OpensslInterceptionClientConfig> {
        Ok(OpensslInterceptionClientConfig {
            ssl_context_pair: self.build_ssl_context()?,
            #[cfg(tongsuo)]
            tlcp_context_pair: self.build_tlcp_context()?,
            insecure: self.insecure,
            handshake_timeout: self.handshake_timeout,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::thread;

    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::ssl::{Ssl, SslStream};
    use openssl::x509::{X509, X509NameBuilder};

    use super::*;
    use crate::net::openssl::{OpensslCertificatePair, OpensslServerConfigBuilder};
    use crate::net::{Host, TlsVersion, UpstreamAddr};

    fn sni(name: &str) -> TlsServerName {
        let name = name.as_bytes();
        let mut data = Vec::with_capacity(5 + name.len());
        let list_len = (1 + 2 + name.len()) as u16;
        data.extend_from_slice(&list_len.to_be_bytes());
        data.push(0);
        data.extend_from_slice(&(name.len() as u16).to_be_bytes());
        data.extend_from_slice(name);
        TlsServerName::from_extension_value(&data).unwrap()
    }

    fn test_cert_pair() -> (OpensslCertificatePair, X509) {
        let pkey = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "localhost").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&pkey).unwrap();
        cert.set_not_before(Asn1Time::days_from_now(0).unwrap().as_ref())
            .unwrap();
        cert.set_not_after(Asn1Time::days_from_now(1).unwrap().as_ref())
            .unwrap();
        cert.sign(&pkey, MessageDigest::sha256()).unwrap();
        let cert = cert.build();
        let mut pair = OpensslCertificatePair::default();
        pair.set_certificates(vec![cert.clone()]).unwrap();
        pair.set_private_key(pkey).unwrap();
        (pair, cert)
    }

    fn spawn_tls_server() -> SocketAddr {
        let (pair, _) = test_cert_pair();
        let mut builder = OpensslServerConfigBuilder::empty();
        builder.push_cert_pair(pair).unwrap();
        builder.set_disable_session_ticket(true);
        let server = builder.build().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(sock) = sock else {
                    break;
                };
                let ctx = server.ssl_context.clone();
                thread::spawn(move || {
                    let ssl = Ssl::new(&ctx).unwrap();
                    let mut stream = SslStream::new(ssl, sock).unwrap();
                    if stream.accept().is_ok() {
                        let _ = stream.write_all(b"ok");
                        let _ = stream.shutdown();
                    }
                });
            }
        });
        addr
    }

    fn handshake_intercept(
        client: &OpensslInterceptionClientConfig,
        addr: SocketAddr,
        server_name: Option<&TlsServerName>,
        upstream_host: Host,
    ) -> bool {
        let upstream = UpstreamAddr::new(upstream_host, addr.port());
        let ssl = client.build_ssl(server_name, &upstream, None).unwrap();
        let sock = TcpStream::connect(addr).unwrap();
        let mut stream = SslStream::new(ssl, sock).unwrap();
        stream.connect().unwrap();
        let mut buf = [0; 2];
        stream.read_exact(&mut buf).unwrap();
        let reused = stream.ssl().session_reused();
        let _ = stream.shutdown();
        reused
    }

    fn default_intercept_client() -> OpensslInterceptionClientConfig {
        let mut builder = OpensslInterceptionClientConfigBuilder::default();
        builder.set_insecure(true);
        builder.set_min_tls_version(TlsVersion::TLS1_2);
        builder.set_max_tls_version(TlsVersion::TLS1_2);
        builder.build().unwrap()
    }

    #[test]
    fn default_interception_client_reuses_session_for_same_sni() {
        let addr = spawn_tls_server();
        let client = default_intercept_client();
        let name = sni("a.example");
        let dest = Host::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST));

        assert!(!handshake_intercept(
            &client,
            addr,
            Some(&name),
            dest.clone()
        ));
        assert!(handshake_intercept(&client, addr, Some(&name), dest));
    }

    #[test]
    fn default_interception_client_does_not_reuse_session_across_sni() {
        let addr = spawn_tls_server();
        let client = default_intercept_client();
        let dest = Host::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let first = sni("a.example");
        let second = sni("b.example");

        assert!(!handshake_intercept(
            &client,
            addr,
            Some(&first),
            dest.clone()
        ));
        assert!(!handshake_intercept(&client, addr, Some(&second), dest));
    }
}
