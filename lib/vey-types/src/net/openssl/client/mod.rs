/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::time::Duration;

use anyhow::anyhow;
use log::warn;
#[cfg(any(awslc, boringssl, all(tongsuo, not(tongsuo850))))]
use openssl::ssl::CertCompressionAlgorithm;
#[cfg(not(any(awslc, boringssl, libressl)))]
use openssl::ssl::SslCtValidationMode;
#[cfg(tongsuo)]
use openssl::ssl::SslOptions;
#[cfg(not(any(awslc, boringssl)))]
use openssl::ssl::StatusType;
use openssl::ssl::{
    Ssl, SslConnector, SslConnectorBuilder, SslContext, SslMethod, SslVerifyMode, SslVersion,
};
use openssl::x509::X509;
use openssl::x509::store::X509StoreBuilder;

use super::{OpensslCertificatePair, OpensslProtocol, OpensslTlcpCertificatePair};
use crate::net::tls::AlpnProtocol;
use crate::net::{Host, TlsAlpn, TlsServerName, TlsVersion, UpstreamAddr};

mod intercept;
pub use intercept::{OpensslInterceptionClientConfig, OpensslInterceptionClientConfigBuilder};

mod session;
use session::{OpensslClientSessionCache, OpensslSessionCacheConfig};

const MINIMAL_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(100);
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct OpensslClientConfig {
    disable_sni: bool,
    ssl_context: SslContext,
    pub handshake_timeout: Duration,
    session_cache: Option<OpensslClientSessionCache>,
}

impl OpensslClientConfig {
    pub fn build_ssl(&self, tls_name: &Host, port: u16) -> anyhow::Result<Ssl> {
        self.build_ssl_with_alpn(tls_name, port, &[])
    }

    pub fn build_ssl_with_alpn(
        &self,
        tls_name: &Host,
        port: u16,
        alpn_protocols: &[AlpnProtocol],
    ) -> anyhow::Result<Ssl> {
        let mut ssl =
            Ssl::new(&self.ssl_context).map_err(|e| anyhow!("failed to get new Ssl state: {e}"))?;
        let verify_param = ssl.param_mut();
        match tls_name {
            Host::Domain(domain) => {
                verify_param
                    .set_host(domain.as_str())
                    .map_err(|e| anyhow!("failed to set cert verify domain: {e}"))?;
                if !self.disable_sni {
                    ssl.set_hostname(domain.as_str())
                        .map_err(|e| anyhow!("failed to set sni hostname: {e}"))?;
                }
            }
            Host::Ip(ip) => {
                verify_param
                    .set_ip(*ip)
                    .map_err(|e| anyhow!("failed to set cert verify ip: {e}"))?;
            }
        }
        if let Some(cache) = &self.session_cache {
            cache.find_and_set_cache(&mut ssl, tls_name, port)?;
        }
        if !alpn_protocols.is_empty() {
            ssl.set_alpn_protos(&AlpnProtocol::encode_wired_list(alpn_protocols))
                .map_err(|e| anyhow!("failed to set alpn protocols: {e}"))?;
        }
        Ok(ssl)
    }

    pub fn build_mimic_ssl(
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpensslClientConfigBuilder {
    protocol: Option<OpensslProtocol>,
    min_tls_version: Option<TlsVersion>,
    max_tls_version: Option<TlsVersion>,
    ciphers: Vec<String>,
    disable_sni: bool,
    ca_certs: Vec<Vec<u8>>,
    no_default_ca_certs: bool,
    client_cert_pair: Option<OpensslCertificatePair>,
    client_tlcp_cert_pair: Option<OpensslTlcpCertificatePair>,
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

impl Default for OpensslClientConfigBuilder {
    fn default() -> Self {
        OpensslClientConfigBuilder {
            protocol: None,
            min_tls_version: None,
            max_tls_version: None,
            ciphers: Vec::new(),
            disable_sni: false,
            ca_certs: Vec::new(),
            no_default_ca_certs: false,
            client_cert_pair: None,
            client_tlcp_cert_pair: None,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            session_cache: OpensslSessionCacheConfig::default(),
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

impl OpensslClientConfigBuilder {
    pub fn with_cache_for_one_site() -> Self {
        OpensslClientConfigBuilder {
            session_cache: OpensslSessionCacheConfig::new_for_one(),
            ..Default::default()
        }
    }

    pub fn with_cache_for_many_sites() -> Self {
        OpensslClientConfigBuilder {
            session_cache: OpensslSessionCacheConfig::new_for_many(),
            ..Default::default()
        }
    }

    pub fn check(&mut self) -> anyhow::Result<()> {
        if let Some(cert_pair) = &mut self.client_cert_pair {
            cert_pair.check()?;
        }

        if let Some(tlcp_cert_pair) = &self.client_tlcp_cert_pair {
            tlcp_cert_pair.check()?;
        }

        if !self.ciphers.is_empty() && self.protocol.is_none() {
            return Err(anyhow!(
                "protocol should be set to a fixed version if you want to specify cipher list / ciphersuites"
            ));
        }

        if self.handshake_timeout < MINIMAL_HANDSHAKE_TIMEOUT {
            self.handshake_timeout = MINIMAL_HANDSHAKE_TIMEOUT;
        }

        Ok(())
    }

    pub fn set_protocol(&mut self, protocol: OpensslProtocol) {
        self.protocol = Some(protocol);
    }

    pub fn set_min_tls_version(&mut self, version: TlsVersion) {
        self.min_tls_version = Some(version);
    }

    pub fn set_max_tls_version(&mut self, version: TlsVersion) {
        self.max_tls_version = Some(version);
    }

    pub fn set_ciphers(&mut self, ciphers: Vec<String>) {
        self.ciphers = ciphers;
    }

    pub fn set_disable_sni(&mut self) {
        self.disable_sni = true;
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

    pub fn set_cert_pair(
        &mut self,
        pair: OpensslCertificatePair,
    ) -> Option<OpensslCertificatePair> {
        self.client_cert_pair.replace(pair)
    }

    pub fn set_tlcp_cert_pair(
        &mut self,
        pair: OpensslTlcpCertificatePair,
    ) -> Option<OpensslTlcpCertificatePair> {
        self.client_tlcp_cert_pair.replace(pair)
    }

    #[inline]
    pub fn set_no_session_cache(&mut self) {
        self.session_cache.set_no_session_cache();
    }

    #[inline]
    pub fn set_use_builtin_session_cache(&mut self) {
        self.session_cache.set_use_builtin_session_cache();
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

    fn set_verify(&self, builder: &mut SslConnectorBuilder) {
        if self.insecure {
            warn!(
                "Tls Insecure Mode: Tls Peer (server) cert vertification is no longer enforced for this Context!"
            );
            builder.set_verify(SslVerifyMode::NONE);
        } else {
            builder.set_verify(SslVerifyMode::PEER);
        }
    }

    #[cfg(tongsuo)]
    fn new_tlcp_builder(&self) -> anyhow::Result<SslConnectorBuilder> {
        let mut ctx_builder = SslConnector::builder(SslMethod::ntls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        ctx_builder.enable_ntls();
        // NTLS 0x0101 compares as <= TLS 1.0, so Tongsuo inserts an empty
        // fragment unless this is set. TLCP already uses an explicit IV.
        ctx_builder.set_options(SslOptions::DONT_INSERT_EMPTY_FRAGMENTS);

        let mut use_dhe = false;
        if let Some(cert_pair) = &self.client_tlcp_cert_pair {
            cert_pair.add_to_client_ssl_context(&mut ctx_builder)?;
            use_dhe = true;
        }

        if !self.ciphers.is_empty() {
            let cipher_list = self.ciphers.join(":");
            ctx_builder
                .set_cipher_list(&cipher_list)
                .map_err(|e| anyhow!("failed to set cipher list: {e}"))?;
        } else if use_dhe {
            ctx_builder
                .set_cipher_list(
                    "ECDHE-SM2-SM4-GCM-SM3:ECC-SM2-SM4-GCM-SM3:ECDHE-SM2-SM4-CBC-SM3:ECC-SM2-SM4-CBC-SM3:\
                     RSA-SM4-GCM-SM3:RSA-SM4-GCM-SHA256:RSA-SM4-CBC-SM3:RSA-SM4-CBC-SHA256",
                )
                .map_err(|e| anyhow!("failed to set cipher list: {e}"))?;
        } else {
            ctx_builder
                .set_cipher_list(
                    "ECC-SM2-SM4-GCM-SM3:ECC-SM2-SM4-CBC-SM3:\
                     RSA-SM4-GCM-SM3:RSA-SM4-GCM-SHA256:RSA-SM4-CBC-SM3:RSA-SM4-CBC-SHA256",
                )
                .map_err(|e| anyhow!("failed to set cipher list: {e}"))?;
        }

        Ok(ctx_builder)
    }

    #[cfg(not(boringssl))]
    fn new_tls13_builder(&self) -> anyhow::Result<SslConnectorBuilder> {
        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        ctx_builder
            .set_min_proto_version(Some(SslVersion::TLS1_3))
            .map_err(|e| anyhow!("failed to set min protocol version: {e}"))?;
        ctx_builder
            .set_max_proto_version(Some(SslVersion::TLS1_3))
            .map_err(|e| anyhow!("failed to set max protocol version: {e}"))?;

        if !self.ciphers.is_empty() {
            let ciphersuites = self.ciphers.join(":");
            ctx_builder
                .set_ciphersuites(&ciphersuites)
                .map_err(|e| anyhow!("failed to set ciphersuites: {e}"))?;
        }

        if let Some(cert_pair) = &self.client_cert_pair {
            cert_pair.add_to_client_ssl_context(&mut ctx_builder)?;
        }

        Ok(ctx_builder)
    }

    #[cfg(boringssl)]
    fn new_tls13_builder(&self) -> anyhow::Result<SslConnectorBuilder> {
        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        ctx_builder
            .set_min_proto_version(Some(SslVersion::TLS1_3))
            .map_err(|e| anyhow!("failed to set min protocol version: {e}"))?;
        ctx_builder
            .set_max_proto_version(Some(SslVersion::TLS1_3))
            .map_err(|e| anyhow!("failed to set max protocol version: {e}"))?;

        if !self.ciphers.is_empty() {
            return Err(anyhow!(
                "boringssl has no support for setting TLS ciphersuites"
            ));
        }

        if let Some(cert_pair) = &self.client_cert_pair {
            cert_pair.add_to_client_ssl_context(&mut ctx_builder)?;
        }

        Ok(ctx_builder)
    }

    fn new_versioned_builder(&self, version: SslVersion) -> anyhow::Result<SslConnectorBuilder> {
        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

        ctx_builder
            .set_min_proto_version(Some(version))
            .map_err(|e| anyhow!("failed to set min protocol version: {e}"))?;
        ctx_builder
            .set_max_proto_version(Some(version))
            .map_err(|e| anyhow!("failed to set max protocol version: {e}"))?;

        if !self.ciphers.is_empty() {
            let cipher_list = self.ciphers.join(":");
            ctx_builder
                .set_cipher_list(&cipher_list)
                .map_err(|e| anyhow!("failed to set cipher list: {e}"))?;
        }

        if let Some(cert_pair) = &self.client_cert_pair {
            cert_pair.add_to_client_ssl_context(&mut ctx_builder)?;
        }

        Ok(ctx_builder)
    }

    fn new_default_builder(&self) -> anyhow::Result<SslConnectorBuilder> {
        let mut ctx_builder = SslConnector::builder(SslMethod::tls_client())
            .map_err(|e| anyhow!("failed to create ssl context builder: {e}"))?;

        self.set_verify(&mut ctx_builder);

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

        if let Some(cert_pair) = &self.client_cert_pair {
            cert_pair.add_to_client_ssl_context(&mut ctx_builder)?;
        }

        Ok(ctx_builder)
    }

    pub fn build_with_alpn_protocols(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
    ) -> anyhow::Result<OpensslClientConfig> {
        let mut ctx_builder = match self.protocol {
            Some(OpensslProtocol::Ssl3) => self.new_versioned_builder(SslVersion::SSL3)?,
            Some(OpensslProtocol::Tls1) => self.new_versioned_builder(SslVersion::TLS1)?,
            Some(OpensslProtocol::Tls11) => self.new_versioned_builder(SslVersion::TLS1_1)?,
            Some(OpensslProtocol::Tls12) => self.new_versioned_builder(SslVersion::TLS1_2)?,
            Some(OpensslProtocol::Tls13) => self.new_tls13_builder()?,
            #[cfg(tongsuo)]
            Some(OpensslProtocol::Tlcp11) => self.new_tlcp_builder()?,
            None => self.new_default_builder()?,
        };

        if !self.key_exchange_groups.is_empty() {
            ctx_builder
                .set_groups_list(&self.key_exchange_groups)
                .map_err(|e| anyhow!("failed to set supported elliptic curve groups: {e}"))?;
        }

        if self.use_ocsp_stapling {
            #[cfg(not(any(awslc, boringssl)))]
            ctx_builder
                .set_status_type(StatusType::OCSP)
                .map_err(|e| anyhow!("failed to enable OCSP status request: {e}"))?;
            #[cfg(any(awslc, boringssl))]
            ctx_builder.enable_ocsp_stapling();
            // TODO check OCSP response
        }

        #[cfg(not(libressl))]
        if self.enable_sct {
            #[cfg(not(any(awslc, boringssl)))]
            ctx_builder
                .enable_ct(SslCtValidationMode::PERMISSIVE)
                .map_err(|e| anyhow!("failed to enable SCT: {e}"))?;
            #[cfg(any(awslc, boringssl))]
            ctx_builder.enable_signed_cert_timestamps();
            // TODO check SCT list for AWS-LC or BoringSSL
        }

        #[cfg(any(awslc, boringssl))]
        if self.enable_grease {
            ctx_builder.set_grease_enabled(true);
        }
        #[cfg(any(awslc, boringssl))]
        if self.permute_extensions {
            ctx_builder.set_permute_extensions(true);
        }

        #[cfg(any(awslc, boringssl, all(tongsuo, not(tongsuo850))))]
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

        let session_cache = self.session_cache.set_for_client(&mut ctx_builder)?;

        if let Some(protocols) = alpn_protocols {
            ctx_builder
                .set_alpn_protos(&AlpnProtocol::encode_wired_list(&protocols))
                .map_err(|e| anyhow!("failed to set alpn protocols: {e}"))?;
        }

        Ok(OpensslClientConfig {
            disable_sni: self.disable_sni,
            ssl_context: ctx_builder.build().into_context(),
            handshake_timeout: self.handshake_timeout,
            session_cache,
        })
    }

    pub fn build(&self) -> anyhow::Result<OpensslClientConfig> {
        self.build_with_alpn_protocols(None)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::str::FromStr;
    use std::thread;

    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::ssl::{Ssl, SslStream};
    use openssl::x509::extension::SubjectAlternativeName;
    use openssl::x509::{X509, X509NameBuilder};

    use super::*;
    use crate::net::openssl::{OpensslCertificatePair, OpensslServerConfigBuilder};

    fn test_cert() -> (OpensslCertificatePair, X509) {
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
        let mut san = SubjectAlternativeName::new();
        san.dns("localhost");
        let san = san.build(&cert.x509v3_context(None, None)).unwrap();
        cert.append_extension(san).unwrap();
        cert.sign(&pkey, MessageDigest::sha256()).unwrap();
        let cert = cert.build();
        let mut pair = OpensslCertificatePair::default();
        pair.set_certificates(vec![cert.clone()]).unwrap();
        pair.set_private_key(pkey).unwrap();
        (pair, cert)
    }

    fn spawn_tls_server(pair: OpensslCertificatePair) -> std::net::SocketAddr {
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

    fn handshake(client: &OpensslClientConfig, addr: std::net::SocketAddr) -> bool {
        let ssl = client
            .build_ssl(&Host::from_str("localhost").unwrap(), addr.port())
            .unwrap();
        let sock = TcpStream::connect(addr).unwrap();
        let mut stream = SslStream::new(ssl, sock).unwrap();
        stream.connect().unwrap();
        let mut buf = [0; 2];
        stream.read_exact(&mut buf).unwrap();
        let reused = stream.ssl().session_reused();
        let _ = stream.shutdown();
        reused
    }

    #[test]
    fn default_client_config_does_not_reuse_session() {
        let (pair, cert) = test_cert();
        let addr = spawn_tls_server(pair);
        let mut builder = OpensslClientConfigBuilder::default();
        builder.set_ca_certificates(vec![cert]).unwrap();
        builder.set_min_tls_version(TlsVersion::TLS1_2);
        builder.set_max_tls_version(TlsVersion::TLS1_2);
        let client = builder.build().unwrap();

        assert!(!handshake(&client, addr));
        assert!(!handshake(&client, addr));
    }

    #[test]
    fn many_sites_client_config_reuses_session() {
        let (pair, cert) = test_cert();
        let addr = spawn_tls_server(pair);
        let mut builder = OpensslClientConfigBuilder::with_cache_for_many_sites();
        builder.set_ca_certificates(vec![cert]).unwrap();
        builder.set_min_tls_version(TlsVersion::TLS1_2);
        builder.set_max_tls_version(TlsVersion::TLS1_2);
        let client = builder.build().unwrap();

        assert!(!handshake(&client, addr));
        assert!(handshake(&client, addr));
    }
}
