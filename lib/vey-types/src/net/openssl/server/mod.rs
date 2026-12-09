/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use openssl::ex_data::Index;
use openssl::ssl::{
    AlpnError, SslAcceptor, SslAcceptorBuilder, SslContext, SslOptions, SslSessionCacheMode,
    SslVerifyMode, TicketKeyStatus,
};
use openssl::stack::Stack;
use openssl::x509::X509;
use openssl::x509::store::X509StoreBuilder;
use smallvec::SmallVec;

#[cfg(feature = "openssl-async-job")]
use vey_openssl::{PrivateKeyProvider, SslContextPrivateKeyExt};

use super::{OpensslCertificatePair, OpensslTlcpCertificatePair};
use crate::net::{AlpnProtocol, RollingTicketer};

mod intercept;
pub use intercept::{OpensslInterceptionServerConfig, OpensslInterceptionServerConfigBuilder};

mod ticket_key;
pub use ticket_key::{OpensslTicketKey, OpensslTicketKeyBuilder};

mod ticketer;

mod session;
pub use session::{OpensslServerSessionCache, OpensslSessionIdContext};

const MINIMAL_ACCEPT_TIMEOUT: Duration = Duration::from_millis(100);
const DEFAULT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(feature = "openssl-async-job")]
type PrivateKeyProviderHandle = Arc<dyn PrivateKeyProvider>;
#[cfg(not(feature = "openssl-async-job"))]
type PrivateKeyProviderHandle = ();

#[derive(Clone)]
pub struct OpensslServerConfig {
    pub ssl_context: SslContext,
    pub accept_timeout: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpensslServerConfigBuilder {
    cert_pairs: Vec<OpensslCertificatePair>,
    tlcp_cert_pairs: Vec<OpensslTlcpCertificatePair>,
    client_auth: bool,
    client_auth_certs: Vec<Vec<u8>>,
    session_id_context: String,
    no_session_ticket: bool,
    no_session_cache: bool,
    accept_timeout: Duration,
}

impl OpensslServerConfigBuilder {
    pub fn empty() -> Self {
        OpensslServerConfigBuilder {
            cert_pairs: Vec::with_capacity(1),
            tlcp_cert_pairs: Vec::with_capacity(1),
            client_auth: false,
            client_auth_certs: Vec::new(),
            session_id_context: String::new(),
            no_session_ticket: false,
            no_session_cache: false,
            accept_timeout: DEFAULT_ACCEPT_TIMEOUT,
        }
    }

    #[cfg(not(tongsuo))]
    pub fn check(&self) -> anyhow::Result<()> {
        if self.cert_pairs.is_empty() {
            return Err(anyhow!("no cert pair is set"));
        }

        Ok(())
    }

    #[cfg(tongsuo)]
    pub fn check(&self) -> anyhow::Result<()> {
        if self.cert_pairs.is_empty() && self.tlcp_cert_pairs.is_empty() {
            return Err(anyhow!("no cert pair is set"));
        }

        Ok(())
    }

    pub fn enable_client_auth(&mut self) {
        self.client_auth = true;
    }

    pub fn set_client_auth_certificates(&mut self, certs: Vec<X509>) -> anyhow::Result<()> {
        for (i, cert) in certs.into_iter().enumerate() {
            let bytes = cert
                .to_der()
                .map_err(|e| anyhow!("failed to encode client chain certificate #{i}: {e}"))?;
            self.client_auth_certs.push(bytes);
        }
        Ok(())
    }

    pub fn set_session_id_context(&mut self, context: String) {
        self.session_id_context = context;
    }

    pub fn set_disable_session_ticket(&mut self, disable: bool) {
        self.no_session_ticket = disable;
    }

    pub fn set_disable_session_cache(&mut self, disable: bool) {
        self.no_session_cache = disable;
    }

    pub fn push_cert_pair(&mut self, cert_pair: OpensslCertificatePair) -> anyhow::Result<()> {
        cert_pair.check()?;
        self.cert_pairs.push(cert_pair);
        Ok(())
    }

    pub fn push_tlcp_cert_pair(
        &mut self,
        cert_pair: OpensslTlcpCertificatePair,
    ) -> anyhow::Result<()> {
        cert_pair.check()?;
        self.tlcp_cert_pairs.push(cert_pair);
        Ok(())
    }

    pub fn set_accept_timeout(&mut self, timeout: Duration) {
        self.accept_timeout = timeout;
    }

    #[cfg(feature = "openssl-async-job")]
    pub fn has_external_private_key(&self) -> bool {
        self.cert_pairs.iter().any(|p| p.is_external_private_key())
    }

    fn apply_private_key_provider(
        &self,
        ssl_builder: &mut SslAcceptorBuilder,
        private_key_provider: Option<PrivateKeyProviderHandle>,
    ) -> anyhow::Result<()> {
        cfg_select! {
            feature = "openssl-async-job" => {
                if let Some(provider) = private_key_provider {
                    ssl_builder
                        .set_private_key_provider(provider)
                        .map_err(|e| anyhow!("failed to set private key provider: {e}"))?;
                } else if self.has_external_private_key() {
                    return Err(anyhow!(
                        "external private key configured without a PrivateKeyProvider"
                    ));
                }
            }
            _ => {
                let _ = (ssl_builder, private_key_provider);
            }
        }
        Ok(())
    }

    #[cfg(not(tongsuo))]
    fn build_tls_acceptor(
        &self,
        id_ctx: &mut OpensslSessionIdContext,
        private_key_provider: Option<PrivateKeyProviderHandle>,
    ) -> anyhow::Result<SslAcceptorBuilder> {
        use openssl::ssl::SslMethod;

        let mut ssl_builder = SslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server())
            .map_err(|e| anyhow!("failed to build ssl context: {e}"))?;
        self.apply_private_key_provider(&mut ssl_builder, private_key_provider)?;

        for (i, pair) in self.cert_pairs.iter().enumerate() {
            pair.add_to_server_ssl_context(&mut ssl_builder, id_ctx)
                .context(format!("failed to add cert pair #{i} to ssl context"))?;
        }

        Ok(ssl_builder)
    }

    #[cfg(tongsuo)]
    fn build_tls_acceptor(
        &self,
        id_ctx: &mut OpensslSessionIdContext,
        private_key_provider: Option<PrivateKeyProviderHandle>,
    ) -> anyhow::Result<SslAcceptorBuilder> {
        let mut ssl_builder =
            SslAcceptor::tongsuo_tls().map_err(|e| anyhow!("failed to build ssl context: {e}"))?;
        self.apply_private_key_provider(&mut ssl_builder, private_key_provider)?;

        for (i, pair) in self.cert_pairs.iter().enumerate() {
            pair.add_to_server_ssl_context(&mut ssl_builder, id_ctx)
                .context(format!("failed to add cert pair #{i} to ssl context"))?;
        }

        Ok(ssl_builder)
    }

    #[cfg(tongsuo)]
    fn build_tlcp_acceptor(
        &self,
        id_ctx: &mut OpensslSessionIdContext,
    ) -> anyhow::Result<SslAcceptorBuilder> {
        let mut ssl_builder =
            SslAcceptor::tongsuo_tlcp().map_err(|e| anyhow!("failed to build ssl context: {e}"))?;
        // NTLS 0x0101 compares as <= TLS 1.0, so Tongsuo inserts an empty
        // fragment unless this is set. TLCP already uses an explicit IV.
        ssl_builder.set_options(SslOptions::DONT_INSERT_EMPTY_FRAGMENTS);

        for (i, pair) in self.tlcp_cert_pairs.iter().enumerate() {
            pair.add_to_server_ssl_context(&mut ssl_builder, id_ctx)
                .context(format!("failed to add cert pair #{i} to ssl context"))?;
        }

        Ok(ssl_builder)
    }

    #[cfg(tongsuo)]
    fn build_acceptor(
        &self,
        id_ctx: &mut OpensslSessionIdContext,
        private_key_provider: Option<PrivateKeyProviderHandle>,
    ) -> anyhow::Result<SslAcceptorBuilder> {
        if self.tlcp_cert_pairs.is_empty() {
            return self.build_tls_acceptor(id_ctx, private_key_provider);
        }

        if self.cert_pairs.is_empty() {
            return self.build_tlcp_acceptor(id_ctx);
        }

        let mut ssl_builder =
            SslAcceptor::tongsuo_auto().map_err(|e| anyhow!("failed to build ssl context: {e}"))?;
        // The same context can negotiate NTLS. TLS 1.0/1.1 are already disabled.
        ssl_builder.set_options(SslOptions::DONT_INSERT_EMPTY_FRAGMENTS);
        self.apply_private_key_provider(&mut ssl_builder, private_key_provider)?;

        for (i, pair) in self.tlcp_cert_pairs.iter().enumerate() {
            pair.add_to_server_ssl_context(&mut ssl_builder, id_ctx)
                .context(format!("failed to add cert pair #{i} to ssl context"))?;
        }
        for (i, pair) in self.cert_pairs.iter().enumerate() {
            pair.add_to_server_ssl_context(&mut ssl_builder, id_ctx)
                .context(format!("failed to add cert pair #{i} to ssl context"))?;
        }

        Ok(ssl_builder)
    }

    #[cfg(not(tongsuo))]
    fn build_acceptor(
        &self,
        id_ctx: &mut OpensslSessionIdContext,
        private_key_provider: Option<PrivateKeyProviderHandle>,
    ) -> anyhow::Result<SslAcceptorBuilder> {
        self.build_tls_acceptor(id_ctx, private_key_provider)
    }

    fn build_server(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
        private_key_provider: Option<PrivateKeyProviderHandle>,
    ) -> anyhow::Result<OpensslServerConfig> {
        let mut id_ctx = OpensslSessionIdContext::new()
            .map_err(|e| anyhow!("failed to create session id context builder: {e}"))?;
        if !self.session_id_context.is_empty() {
            id_ctx
                .add_text(&self.session_id_context)
                .map_err(|e| anyhow!("failed to add session id context text: {e}"))?;
        }

        let mut ssl_builder = self.build_acceptor(&mut id_ctx, private_key_provider)?;

        if self.no_session_cache {
            ssl_builder.set_session_cache_mode(SslSessionCacheMode::OFF);
        } else {
            ssl_builder.set_session_cache_mode(SslSessionCacheMode::SERVER);
        }
        if self.no_session_ticket {
            ssl_builder.set_options(SslOptions::NO_TICKET);
        } else if let Some(ticketer) = ticketer {
            let ticket_key_index = SslContext::new_ex_index()
                .map_err(|e| anyhow!("failed to create ex index: {e}"))?;
            ssl_builder.set_ex_data(ticket_key_index, ticketer);
            set_ticket_key_callback(&mut ssl_builder, ticket_key_index)?;
        }

        if self.client_auth {
            ssl_builder.set_verify(SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT);

            let mut store_builder = X509StoreBuilder::new()
                .map_err(|e| anyhow!("failed to create ca cert store builder: {e}"))?;
            let mut subject_stack =
                Stack::new().map_err(|e| anyhow!("failed to get new ca name stack: {e}"))?;

            if self.client_auth_certs.is_empty() {
                store_builder
                    .set_default_paths()
                    .map_err(|e| anyhow!("failed to load default ca certs: {e}"))?;
            } else {
                for (i, cert) in self.client_auth_certs.iter().enumerate() {
                    let ca_cert = X509::from_der(cert.as_slice()).unwrap();
                    let subject = ca_cert
                        .subject_name()
                        .to_owned()
                        .map_err(|e| anyhow!("[#{i}] failed to get ca subject name: {e}"))?;
                    id_ctx
                        .add_ca_subject(&subject)
                        .map_err(|e| anyhow!("[#{i}] failed to add to session id context: {e}"))?;
                    store_builder
                        .add_cert(ca_cert)
                        .map_err(|e| anyhow!("[#{i}] failed to add ca certificate: {e}"))?;
                    subject_stack
                        .push(subject)
                        .map_err(|e| anyhow!("[#{i}] failed to push to ca name stack: {e}"))?;
                }
            }
            cfg_select! {
                libressl => {
                    ssl_builder.set_cert_store(store_builder.build());
                }
                _ => {
                    ssl_builder
                        .set_verify_cert_store(store_builder.build())
                        .map_err(|e| anyhow!("failed to set verify ca certs: {e}"))?;
                }
            }
            if !subject_stack.is_empty() {
                ssl_builder.set_client_ca_list(subject_stack);
            }
        } else {
            ssl_builder.set_verify(SslVerifyMode::NONE);
        }

        id_ctx
            .build_set(&mut ssl_builder)
            .map_err(|e| anyhow!("failed to set session id context: {e}"))?;

        // ssl_builder.set_mode() // TODO do we need it?
        // ssl_builder.set_options() // TODO do we need it?

        if let Some(protocols) = alpn_protocols
            && !protocols.is_empty()
        {
            ssl_builder
                .set_alpn_select_callback(move |_ssl, client| select_alpn(&protocols, client));
        }

        let ssl_acceptor = ssl_builder.build();

        Ok(OpensslServerConfig {
            ssl_context: ssl_acceptor.into_context(),
            accept_timeout: self.accept_timeout,
        })
    }

    #[cfg(feature = "openssl-async-job")]
    #[inline]
    pub fn build_with_private_key_provider(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
        private_key_provider: Option<Arc<dyn PrivateKeyProvider>>,
    ) -> anyhow::Result<OpensslServerConfig> {
        self.build_server(alpn_protocols, ticketer, private_key_provider)
    }

    #[inline]
    pub fn build_with_alpn_protocols(
        &self,
        alpn_protocols: Option<Vec<AlpnProtocol>>,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
    ) -> anyhow::Result<OpensslServerConfig> {
        self.build_server(alpn_protocols, ticketer, None)
    }

    #[inline]
    pub fn build_with_ticketer(
        &self,
        ticketer: Option<Arc<RollingTicketer<OpensslTicketKey>>>,
    ) -> anyhow::Result<OpensslServerConfig> {
        self.build_with_alpn_protocols(None, ticketer)
    }

    #[inline]
    pub fn build(&self) -> anyhow::Result<OpensslServerConfig> {
        self.build_with_alpn_protocols(None, None)
    }
}

/// Parse the client's length-prefixed ALPN list into `AlpnProtocol`s and pick
/// the first server protocol that the client also offered. The returned slice
/// is a subslice of `client`.
fn select_alpn<'a>(server: &[AlpnProtocol], client: &'a [u8]) -> Result<&'a [u8], AlpnError> {
    let mut offered: SmallVec<[_; 4]> = SmallVec::new();
    let mut off = 0;
    while off < client.len() {
        let len = client[off] as usize;
        if len == 0 {
            return Err(AlpnError::ALERT_FATAL);
        }
        let end = match off.checked_add(1 + len) {
            Some(end) if end <= client.len() => end,
            _ => return Err(AlpnError::ALERT_FATAL),
        };
        let name = &client[off + 1..end];
        if let Some(proto) = AlpnProtocol::from_selected(name) {
            offered.push((proto, name));
        }
        off = end;
    }

    for want in server {
        if let Some((_, name)) = offered.iter().find(|(got, _)| got == want) {
            return Ok(*name);
        }
    }
    Err(AlpnError::NOACK)
}

fn set_ticket_key_callback(
    builder: &mut SslAcceptorBuilder,
    ticket_key_index: Index<SslContext, Arc<RollingTicketer<OpensslTicketKey>>>,
) -> anyhow::Result<()> {
    builder
        .set_ticket_key_callback(move |ssl, name, iv, cipher_ctx, hmac_ctx, is_enc| {
            match ssl.ssl_context().ex_data(ticket_key_index) {
                Some(ticketer) => {
                    if is_enc {
                        ticketer.encrypt_init(name, iv, cipher_ctx, hmac_ctx)
                    } else {
                        ticketer.decrypt_init(name, iv, cipher_ctx, hmac_ctx)
                    }
                }
                None => Ok(TicketKeyStatus::FAILED),
            }
        })
        .map_err(|e| anyhow!("failed to set ticket key callback: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::openssl::OpensslCertificatePair;
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::ssl::{Ssl, SslConnector, SslMethod, SslStream, SslVerifyMode};
    use openssl::x509::{X509, X509NameBuilder};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    fn test_cert_pair() -> OpensslCertificatePair {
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
        let mut pair = OpensslCertificatePair::default();
        pair.set_certificates(vec![cert.build()]).unwrap();
        pair.set_private_key(pkey).unwrap();
        pair
    }

    fn handshake_alpn(server_alpn: Option<Vec<AlpnProtocol>>) -> Option<Vec<u8>> {
        let mut builder = OpensslServerConfigBuilder::empty();
        builder.push_cert_pair(test_cert_pair()).unwrap();
        let server = builder
            .build_with_alpn_protocols(server_alpn, None)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let ssl = Ssl::new(&server.ssl_context).unwrap();
            let mut stream = SslStream::new(ssl, sock).unwrap();
            stream.accept().unwrap();
            let selected = stream.ssl().selected_alpn_protocol().map(|p| p.to_vec());
            let _ = stream.write_all(b"ok");
            tx.send(selected).unwrap();
        });

        let mut connector = SslConnector::builder(SslMethod::tls()).unwrap();
        connector.set_verify(SslVerifyMode::NONE);
        connector
            .set_alpn_protos(AlpnProtocol::Http2.wired_identification_sequence())
            .unwrap();
        let stream = TcpStream::connect(addr).unwrap();
        let mut stream = connector.build().connect("localhost", stream).unwrap();
        let mut buf = [0; 2];
        let _ = stream.read(&mut buf);
        rx.recv().unwrap()
    }

    #[test]
    fn select_alpn_prefers_server_order() {
        let server = [AlpnProtocol::Http2, AlpnProtocol::Http11];
        let client = AlpnProtocol::encode_wired_list(&[AlpnProtocol::Http11, AlpnProtocol::Http2]);
        assert_eq!(select_alpn(&server, &client).unwrap(), b"h2");
    }

    #[test]
    fn select_alpn_falls_back_to_http11() {
        let server = [AlpnProtocol::Http2, AlpnProtocol::Http11];
        let client = AlpnProtocol::encode_wired_list(&[AlpnProtocol::Http11]);
        assert_eq!(select_alpn(&server, &client).unwrap(), b"http/1.1");
        assert!(select_alpn(&server, b"").is_err());
        assert!(select_alpn(&server, &[0]).is_err());
        assert!(select_alpn(&server, &[3, b'h', b'2']).is_err());
    }

    #[test]
    fn openssl_server_alpn_selects_h2_when_client_offers_h2() {
        let selected = handshake_alpn(Some(vec![AlpnProtocol::Http2, AlpnProtocol::Http11]));
        assert_eq!(selected.as_deref(), Some(&b"h2"[..]));
    }

    #[cfg(feature = "openssl-async-job")]
    #[test]
    fn external_private_key_without_provider_returns_error() {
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

        let mut pair = OpensslCertificatePair::default();
        pair.set_certificates(vec![cert.build()]).unwrap();
        pair.enable_external_private_key().unwrap();

        let mut builder = OpensslServerConfigBuilder::empty();
        builder.push_cert_pair(pair).unwrap();
        assert!(builder.has_external_private_key());
        assert!(builder.build().is_err());
    }

    #[cfg(feature = "openssl-async-job")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn external_private_key_provider_completes_tls_handshake_with_alpn() {
        use std::io;
        use std::task::{Context, Poll};

        use openssl::md::Md;
        use openssl::nid::Nid;
        use openssl::pkey::Private;
        use openssl::pkey_ctx::PkeyCtx;
        use openssl::rsa::Padding;
        use openssl::sign::RsaPssSaltlen;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use vey_openssl::{
            DecryptRequest, PrivateKeyId, PrivateKeyOperation, SignHash, SignRequest,
            SslAcceptor as VeySslAcceptor, SslConnector as VeySslConnector,
        };

        struct SingleReadyOp(Option<Vec<u8>>);

        impl PrivateKeyOperation for SingleReadyOp {
            fn poll_complete(
                &mut self,
                _cx: &mut Context<'_>,
                out: &mut [u8],
            ) -> Poll<io::Result<usize>> {
                let bytes = self.0.take().unwrap();
                out[..bytes.len()].copy_from_slice(&bytes);
                Poll::Ready(Ok(bytes.len()))
            }
        }

        struct LocalProvider {
            expected_id: PrivateKeyId,
            key: PKey<Private>,
        }

        impl PrivateKeyProvider for LocalProvider {
            fn start_sign(
                &self,
                key_id: &PrivateKeyId,
                req: SignRequest<'_>,
            ) -> io::Result<Box<dyn PrivateKeyOperation>> {
                assert_eq!(key_id, &self.expected_id);
                let (hash, digest, padding) = match req {
                    SignRequest::RsaPss { hash, digest } => (hash, digest, Padding::PKCS1_PSS),
                    SignRequest::RsaPkcs1 { hash, digest } => (hash, digest, Padding::PKCS1),
                    _ => return Err(io::Error::new(io::ErrorKind::Unsupported, "unexpected")),
                };
                let nid = match hash {
                    SignHash::Sha256 => Nid::SHA256,
                    SignHash::Sha384 => Nid::SHA384,
                    SignHash::Sha512 => Nid::SHA512,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "unexpected hash",
                        ));
                    }
                };
                let mut ctx = PkeyCtx::new(&self.key).map_err(io::Error::other)?;
                ctx.sign_init().map_err(io::Error::other)?;
                ctx.set_signature_md(Md::from_nid(nid).unwrap())
                    .map_err(io::Error::other)?;
                ctx.set_rsa_padding(padding).map_err(io::Error::other)?;
                if padding == Padding::PKCS1_PSS {
                    ctx.set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                        .map_err(io::Error::other)?;
                }
                let mut out = vec![0u8; self.key.size()];
                let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
                out.truncate(len);
                Ok(Box::new(SingleReadyOp(Some(out))))
            }

            fn start_decrypt(
                &self,
                _key_id: &PrivateKeyId,
                _req: DecryptRequest<'_>,
            ) -> io::Result<Box<dyn PrivateKeyOperation>> {
                Err(io::Error::new(io::ErrorKind::Unsupported, "not expected"))
            }
        }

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

        let mut pair = OpensslCertificatePair::default();
        pair.set_certificates(vec![cert.build()]).unwrap();
        let key_id = pair.enable_external_private_key().unwrap();

        let mut builder = OpensslServerConfigBuilder::empty();
        builder.push_cert_pair(pair).unwrap();
        let provider: Arc<dyn PrivateKeyProvider> = Arc::new(LocalProvider {
            expected_id: key_id,
            key: pkey,
        });
        let server = builder
            .build_with_private_key_provider(
                Some(vec![AlpnProtocol::Http2, AlpnProtocol::Http11]),
                None,
                Some(provider),
            )
            .unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_ssl = Ssl::new(&server.ssl_context).unwrap();
        let server_acceptor =
            VeySslAcceptor::new(server_ssl, server_io, server.accept_timeout).unwrap();

        let mut connector = SslConnector::builder(SslMethod::tls_client()).unwrap();
        connector.set_verify(SslVerifyMode::NONE);
        connector
            .set_alpn_protos(AlpnProtocol::Http2.wired_identification_sequence())
            .unwrap();
        let client_ssl = connector
            .build()
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let client_connector = VeySslConnector::new(client_ssl, client_io).unwrap();

        let server_fut = async move {
            let mut s = server_acceptor.accept().await.unwrap();
            assert_eq!(s.ssl().selected_alpn_protocol(), Some(&b"h2"[..]));
            s.write_all(b"ok").await.unwrap();
            s.flush().await.unwrap();
        };
        let client_fut = async move {
            let mut c = client_connector.connect().await.unwrap();
            let mut buf = [0u8; 2];
            c.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ok");
        };
        tokio::join!(server_fut, client_fut);
    }
}
