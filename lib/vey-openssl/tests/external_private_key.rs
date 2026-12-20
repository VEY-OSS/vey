/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

#![cfg(any(async_engine, boringssl, awslc))]

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use openssl::asn1::Asn1Time;
use openssl::ec::{EcGroup, EcKey};
use openssl::hash::MessageDigest;
use openssl::md::Md;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::pkey_ctx::PkeyCtx;
use openssl::rsa::{Padding, Rsa};
use openssl::sign::{RsaPssSaltlen, Signer};
use openssl::ssl::{
    Ssl, SslAcceptor as OpensslAcceptor, SslConnector, SslMethod, SslVerifyMode, SslVersion,
};
use openssl::x509::{X509, X509NameBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

use vey_openssl::{
    DecryptRequest, ExternalKeyProvider, ExternalPrivateKey, PrivateKeyId, PrivateKeyOperation,
    RsaDecryptPadding, SignHash, SignRequest, SslAcceptor, SslConnector as VeySslConnector,
    SslContextPrivateKeyExt, SslPrivateKeyExt,
};

struct ChannelOp {
    rx: oneshot::Receiver<io::Result<Vec<u8>>>,
}

impl PrivateKeyOperation for ChannelOp {
    fn poll_complete(&mut self, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.rx).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(Ok(bytes))) => {
                if bytes.len() > out.len() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "output buffer too small",
                    )));
                }
                out[..bytes.len()].copy_from_slice(&bytes);
                Poll::Ready(Ok(bytes.len()))
            }
            Poll::Ready(Ok(Err(e))) => Poll::Ready(Err(e)),
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "keyless worker dropped",
            ))),
        }
    }
}

struct ReadyOp {
    result: Option<io::Result<Vec<u8>>>,
}

impl PrivateKeyOperation for ReadyOp {
    fn poll_complete(&mut self, _cx: &mut Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>> {
        match self.result.take() {
            Some(Ok(bytes)) => {
                if bytes.len() > out.len() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "output buffer too small",
                    )));
                }
                out[..bytes.len()].copy_from_slice(&bytes);
                Poll::Ready(Ok(bytes.len()))
            }
            Some(Err(e)) => Poll::Ready(Err(e)),
            None => Poll::Ready(Err(io::Error::other("polled after completion"))),
        }
    }
}

struct PendingForeverOp;

impl PrivateKeyOperation for PendingForeverOp {
    fn poll_complete(&mut self, _cx: &mut Context<'_>, _out: &mut [u8]) -> Poll<io::Result<usize>> {
        Poll::Pending
    }
}

#[derive(Clone, Copy)]
enum ProviderMode {
    AsyncDelay(Duration),
    Immediate,
    AlwaysError,
    HangForever,
}

struct MockKeylessProvider {
    keys: HashMap<PrivateKeyId, PKey<Private>>,
    mode: ProviderMode,
    sign_calls: AtomicUsize,
    decrypt_calls: AtomicUsize,
    used_key_ids: Mutex<Vec<PrivateKeyId>>,
    saw_local_key: AtomicBool,
}

impl MockKeylessProvider {
    fn new(keys: Vec<(PrivateKeyId, PKey<Private>)>, mode: ProviderMode) -> Arc<Self> {
        Arc::new(MockKeylessProvider {
            keys: keys.into_iter().collect(),
            mode,
            sign_calls: AtomicUsize::new(0),
            decrypt_calls: AtomicUsize::new(0),
            used_key_ids: Mutex::new(Vec::new()),
            saw_local_key: AtomicBool::new(false),
        })
    }

    fn saw_local_key(&self) -> bool {
        self.saw_local_key.load(Ordering::SeqCst)
    }

    fn sign_calls(&self) -> usize {
        self.sign_calls.load(Ordering::SeqCst)
    }

    fn decrypt_calls(&self) -> usize {
        self.decrypt_calls.load(Ordering::SeqCst)
    }

    fn used_key_ids(&self) -> Vec<PrivateKeyId> {
        self.used_key_ids.lock().unwrap().clone()
    }
}

fn hash_to_nid(h: SignHash) -> Nid {
    match h {
        SignHash::Md5Sha1 => Nid::MD5_SHA1,
        SignHash::Sha1 => Nid::SHA1,
        SignHash::Sha224 => Nid::SHA224,
        SignHash::Sha256 => Nid::SHA256,
        SignHash::Sha384 => Nid::SHA384,
        SignHash::Sha512 => Nid::SHA512,
    }
}

fn perform_sign(key: &PKey<Private>, req: SignRequest<'_>) -> io::Result<Vec<u8>> {
    match req {
        SignRequest::RsaPkcs1 { hash, digest } => {
            let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
            ctx.sign_init().map_err(io::Error::other)?;
            ctx.set_signature_md(Md::from_nid(hash_to_nid(hash)).unwrap())
                .map_err(io::Error::other)?;
            ctx.set_rsa_padding(Padding::PKCS1)
                .map_err(io::Error::other)?;
            let mut out = vec![0u8; key.size()];
            let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
            out.truncate(len);
            Ok(out)
        }
        SignRequest::RsaPss { hash, digest } => {
            let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
            ctx.sign_init().map_err(io::Error::other)?;
            ctx.set_signature_md(Md::from_nid(hash_to_nid(hash)).unwrap())
                .map_err(io::Error::other)?;
            ctx.set_rsa_padding(Padding::PKCS1_PSS)
                .map_err(io::Error::other)?;
            ctx.set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                .map_err(io::Error::other)?;
            let mut out = vec![0u8; key.size()];
            let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
            out.truncate(len);
            Ok(out)
        }
        SignRequest::Ecdsa { hash, digest } => {
            let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
            ctx.sign_init().map_err(io::Error::other)?;
            ctx.set_signature_md(Md::from_nid(hash_to_nid(hash)).unwrap())
                .map_err(io::Error::other)?;
            let mut out = vec![0u8; key.size()];
            let len = ctx.sign(digest, Some(&mut out)).map_err(io::Error::other)?;
            out.truncate(len);
            Ok(out)
        }
        SignRequest::Ed25519 { message } => {
            let mut signer = Signer::new_without_digest(key).map_err(io::Error::other)?;
            let mut out = vec![0u8; key.size()];
            let len = signer
                .sign_oneshot(&mut out, message)
                .map_err(io::Error::other)?;
            out.truncate(len);
            Ok(out)
        }
        SignRequest::MlDsa { .. } => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ml-dsa not configured in mock",
        )),
    }
}

fn perform_decrypt(key: &PKey<Private>, req: DecryptRequest<'_>) -> io::Result<Vec<u8>> {
    let mut ctx = PkeyCtx::new(key).map_err(io::Error::other)?;
    ctx.decrypt_init().map_err(io::Error::other)?;
    let pad = match req.padding {
        RsaDecryptPadding::Pkcs1 => Padding::PKCS1,
        RsaDecryptPadding::None => Padding::NONE,
    };
    ctx.set_rsa_padding(pad).map_err(io::Error::other)?;
    let mut out = vec![0u8; key.size()];
    let len = ctx
        .decrypt(req.ciphertext, Some(&mut out))
        .map_err(io::Error::other)?;
    out.truncate(len);
    Ok(out)
}

impl ExternalKeyProvider for MockKeylessProvider {
    fn start_sign(
        &self,
        key: &ExternalPrivateKey,
        req: SignRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        let key_id = key.ski();
        self.sign_calls.fetch_add(1, Ordering::SeqCst);
        self.used_key_ids.lock().unwrap().push(key_id.clone());
        if key.private_key().is_some() {
            self.saw_local_key.store(true, Ordering::SeqCst);
        }

        match self.mode {
            ProviderMode::HangForever => return Ok(Box::new(PendingForeverOp)),
            ProviderMode::AlwaysError => {
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let _ = tx.send(Err(io::Error::other("mock keyless failure")));
                });
                return Ok(Box::new(ChannelOp { rx }));
            }
            _ => {}
        }

        let key = self
            .keys
            .get(key_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "key not found"))?;
        let res = perform_sign(key, req);

        match self.mode {
            ProviderMode::Immediate => Ok(Box::new(ReadyOp { result: Some(res) })),
            ProviderMode::AsyncDelay(delay) => {
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = tx.send(res);
                });
                Ok(Box::new(ChannelOp { rx }))
            }
            _ => unreachable!(),
        }
    }

    fn start_decrypt(
        &self,
        key: &ExternalPrivateKey,
        req: DecryptRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        let key_id = key.ski();
        self.decrypt_calls.fetch_add(1, Ordering::SeqCst);
        self.used_key_ids.lock().unwrap().push(key_id.clone());

        match self.mode {
            ProviderMode::HangForever => return Ok(Box::new(PendingForeverOp)),
            ProviderMode::AlwaysError => {
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let _ = tx.send(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "mock cryptography failure",
                    )));
                });
                return Ok(Box::new(ChannelOp { rx }));
            }
            _ => {}
        }

        let key = self
            .keys
            .get(key_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "key not found"))?;
        let res = perform_decrypt(key, req);

        match self.mode {
            ProviderMode::Immediate => Ok(Box::new(ReadyOp { result: Some(res) })),
            ProviderMode::AsyncDelay(delay) => {
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = tx.send(res);
                });
                Ok(Box::new(ChannelOp { rx }))
            }
            _ => unreachable!(),
        }
    }
}

fn make_cert(subject_key: &PKey<Private>, issuer_key: &PKey<Private>) -> (X509, PrivateKeyId) {
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();

    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(subject_key).unwrap();
    cert.set_not_before(Asn1Time::days_from_now(0).unwrap().as_ref())
        .unwrap();
    cert.set_not_after(Asn1Time::days_from_now(1).unwrap().as_ref())
        .unwrap();
    cert.sign(issuer_key, MessageDigest::sha256()).unwrap();
    let cert = cert.build();
    let key_id = PrivateKeyId::from_x509(&cert).unwrap();
    (cert, key_id)
}

fn gen_rsa_cert() -> (X509, PKey<Private>, PrivateKeyId) {
    let pkey = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let (cert, id) = make_cert(&pkey, &pkey);
    (cert, pkey, id)
}

fn gen_ecdsa_cert() -> (X509, PKey<Private>, PrivateKeyId) {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let ec_key = EcKey::generate(&group).unwrap();
    let pkey = PKey::from_ec_key(ec_key).unwrap();
    let (cert, id) = make_cert(&pkey, &pkey);
    (cert, pkey, id)
}

fn gen_ed25519_cert() -> (X509, PKey<Private>, PrivateKeyId) {
    let pkey = PKey::generate_ed25519().unwrap();
    let issuer = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let (cert, id) = make_cert(&pkey, &issuer);
    (cert, pkey, id)
}

async fn run_handshake(
    server_ctx: &openssl::ssl::SslContext,
    client_cfg: impl FnOnce(&mut openssl::ssl::SslConnectorBuilder),
) -> io::Result<()> {
    run_handshake_with_ssl(server_ctx, |_| {}, client_cfg).await
}

async fn run_handshake_with_ssl(
    server_ctx: &openssl::ssl::SslContext,
    prepare: impl FnOnce(&mut Ssl),
    client_cfg: impl FnOnce(&mut openssl::ssl::SslConnectorBuilder),
) -> io::Result<()> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let mut server_ssl = Ssl::new(server_ctx).unwrap();
    prepare(&mut server_ssl);
    let server_acceptor = SslAcceptor::new(server_ssl, server_io, Duration::from_secs(5)).unwrap();

    let mut connector_builder = SslConnector::builder(SslMethod::tls_client()).unwrap();
    connector_builder.set_verify(SslVerifyMode::NONE);
    client_cfg(&mut connector_builder);
    let connector = connector_builder.build();
    let client_ssl = connector
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap();
    let client_connector = VeySslConnector::new(client_ssl, client_io).unwrap();

    let server_fut = async move {
        let mut s = server_acceptor.accept().await?;
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"ping");
        s.write_all(b"pong").await?;
        s.flush().await?;
        Ok::<(), io::Error>(())
    };

    let client_fut = async move {
        let mut c = client_connector.connect().await?;
        c.write_all(b"ping").await?;
        c.flush().await?;
        let mut buf = [0u8; 4];
        c.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"pong");
        Ok::<(), io::Error>(())
    };

    let (sr, cr) = tokio::join!(server_fut, client_fut);
    sr?;
    cr?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn rsa_tls13_async_sign() {
    let (cert, pkey, key_id) = gen_rsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(key_id.clone(), pkey)],
        ProviderMode::AsyncDelay(Duration::from_millis(20)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_3)).unwrap();
    })
    .await
    .unwrap();

    assert_eq!(provider.sign_calls(), 1);
    assert_eq!(provider.used_key_ids(), vec![key_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn per_ssl_leaf_keeps_local_key_and_signs_remotely() {
    let (cert, pkey, key_id) = gen_ecdsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(key_id.clone(), pkey.clone())],
        ProviderMode::AsyncDelay(Duration::from_millis(15)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    let ctx = builder.build().into_context();

    run_handshake_with_ssl(
        &ctx,
        |ssl| {
            ssl.set_certificate_with_external_key(&cert, Some(pkey))
                .unwrap();
        },
        |c| {
            c.set_min_proto_version(Some(SslVersion::TLS1_3)).unwrap();
            c.set_max_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        },
    )
    .await
    .unwrap();

    assert_eq!(provider.sign_calls(), 1);
    assert!(provider.saw_local_key());
    assert_eq!(provider.used_key_ids(), vec![key_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn rsa_tls12_ecdhe_async_sign() {
    let (cert, pkey, key_id) = gen_rsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(key_id.clone(), pkey)],
        ProviderMode::AsyncDelay(Duration::from_millis(15)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_cipher_list("ECDHE-RSA-AES128-GCM-SHA256").unwrap();
    })
    .await
    .unwrap();

    assert_eq!(provider.sign_calls(), 1);
    assert_eq!(provider.used_key_ids(), vec![key_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn rsa_tls12_static_rsa_async_decrypt() {
    let (cert, pkey, key_id) = gen_rsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(key_id.clone(), pkey)],
        ProviderMode::AsyncDelay(Duration::from_millis(15)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_cipher_list("AES128-GCM-SHA256").unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_cipher_list("AES128-GCM-SHA256").unwrap();
    })
    .await
    .unwrap();

    assert_eq!(provider.decrypt_calls(), 1);
    assert_eq!(provider.used_key_ids(), vec![key_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn rsa_tls12_static_rsa_crypto_failure_uses_random_pms_fallback() {
    let (cert, pkey, key_id) = gen_rsa_cert();
    let provider = MockKeylessProvider::new(vec![(key_id, pkey)], ProviderMode::AlwaysError);

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_cipher_list("AES128-GCM-SHA256").unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    // With InvalidData, OpenSSL substitutes a random PMS (RFC 5246 §7.4.7.1)
    // instead of aborting decrypt immediately. The handshake still fails later
    // because the Premaster Secret does not match, but decrypt was accepted.
    let res = run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_cipher_list("AES128-GCM-SHA256").unwrap();
    })
    .await;
    assert!(res.is_err());
    assert_eq!(provider.decrypt_calls(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn ecdsa_p256_tls13_and_tls12_async_sign() {
    let (cert, pkey, key_id) = gen_ecdsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(key_id, pkey)],
        ProviderMode::AsyncDelay(Duration::from_millis(15)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_3)).unwrap();
    })
    .await
    .unwrap();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_cipher_list("ECDHE-ECDSA-AES128-GCM-SHA256").unwrap();
    })
    .await
    .unwrap();

    assert_eq!(provider.sign_calls(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn ed25519_tls13_async_sign() {
    let (cert, pkey, key_id) = gen_ed25519_cert();
    let provider = MockKeylessProvider::new(
        vec![(key_id.clone(), pkey)],
        ProviderMode::AsyncDelay(Duration::from_millis(15)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        #[cfg(any(boringssl, awslc))]
        {
            unsafe extern "C" {
                fn SSL_CTX_set_verify_algorithm_prefs(
                    ctx: *mut openssl_sys::SSL_CTX,
                    prefs: *const u16,
                    num_prefs: libc::size_t,
                ) -> libc::c_int;
            }
            // AWS-LC omits SSL_SIGN_ED25519 (0x0807) from default client verify sigalgs.
            let prefs: [u16; 2] = [0x0807, 0x0804];
            let rc = unsafe {
                SSL_CTX_set_verify_algorithm_prefs(c.as_ptr(), prefs.as_ptr(), prefs.len())
            };
            assert_eq!(rc, 1);
        }
    })
    .await
    .unwrap();

    assert_eq!(provider.sign_calls(), 1);
    assert_eq!(provider.used_key_ids(), vec![key_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn immediate_ready_operation_works() {
    let (cert, pkey, key_id) = gen_ecdsa_cert();
    let provider = MockKeylessProvider::new(vec![(key_id, pkey)], ProviderMode::Immediate);

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |_| {}).await.unwrap();
    assert_eq!(provider.sign_calls(), 1);
}

#[cfg(async_engine)]
#[tokio::test(flavor = "current_thread")]
async fn dual_cert_rsa_and_ecdsa_routes_to_matching_key_id() {
    let (rsa_cert, rsa_key, rsa_id) = gen_rsa_cert();
    let (ec_cert, ec_key, ec_id) = gen_ecdsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(rsa_id.clone(), rsa_key), (ec_id.clone(), ec_key)],
        ProviderMode::AsyncDelay(Duration::from_millis(10)),
    );

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&rsa_cert, None)
        .unwrap();
    builder
        .set_certificate_with_external_key(&ec_cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_cipher_list("ECDHE-RSA-AES128-GCM-SHA256").unwrap();
    })
    .await
    .unwrap();

    run_handshake(&ctx, |c| {
        c.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        c.set_cipher_list("ECDHE-ECDSA-AES128-GCM-SHA256").unwrap();
    })
    .await
    .unwrap();

    assert_eq!(provider.used_key_ids(), vec![rsa_id, ec_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn shared_provider_across_contexts_routes_by_key_id() {
    let (rsa_cert, rsa_key, rsa_id) = gen_rsa_cert();
    let (ec_cert, ec_key, ec_id) = gen_ecdsa_cert();
    let provider = MockKeylessProvider::new(
        vec![(rsa_id.clone(), rsa_key), (ec_id.clone(), ec_key)],
        ProviderMode::AsyncDelay(Duration::from_millis(10)),
    );

    let mut rsa_builder =
        OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    rsa_builder
        .set_external_key_provider(provider.clone())
        .unwrap();
    rsa_builder
        .set_certificate_with_external_key(&rsa_cert, None)
        .unwrap();
    let rsa_ctx = rsa_builder.build().into_context();

    let mut ec_builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    ec_builder
        .set_external_key_provider(provider.clone())
        .unwrap();
    ec_builder
        .set_certificate_with_external_key(&ec_cert, None)
        .unwrap();
    let ec_ctx = ec_builder.build().into_context();

    run_handshake(&rsa_ctx, |_| {}).await.unwrap();
    run_handshake(&ec_ctx, |_| {}).await.unwrap();

    assert_eq!(provider.used_key_ids(), vec![rsa_id, ec_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_error_fails_handshake_cleanly() {
    let (cert, pkey, key_id) = gen_rsa_cert();
    let provider = MockKeylessProvider::new(vec![(key_id, pkey)], ProviderMode::AlwaysError);

    let mut builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    builder.set_external_key_provider(provider.clone()).unwrap();
    builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ctx = builder.build().into_context();

    let res = run_handshake(&ctx, |_| {}).await;
    assert!(res.is_err());
    assert_eq!(provider.sign_calls(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn timeout_and_drop_cleanup_paused_job_cleanly() {
    let (cert, pkey, key_id) = gen_rsa_cert();
    let hang_provider = MockKeylessProvider::new(
        vec![(key_id.clone(), pkey.clone())],
        ProviderMode::HangForever,
    );

    let mut hang_builder =
        OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    hang_builder
        .set_external_key_provider(hang_provider.clone())
        .unwrap();
    hang_builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let hang_ctx = hang_builder.build().into_context();

    // 1. Timeout path cleans up paused ASYNC_JOB.
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_ssl = Ssl::new(&hang_ctx).unwrap();
    let server_acceptor =
        SslAcceptor::new(server_ssl, server_io, Duration::from_millis(50)).unwrap();

    let mut connector_builder = SslConnector::builder(SslMethod::tls_client()).unwrap();
    connector_builder.set_verify(SslVerifyMode::NONE);
    let client_ssl = connector_builder
        .build()
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap();
    let client_connector = VeySslConnector::new(client_ssl, client_io).unwrap();

    let (sr, _cr) = tokio::join!(server_acceptor.accept(), client_connector.connect());
    let err = sr.err().expect("timeout must fail");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    // 2. Drop/cancel while paused cleans up paused ASYNC_JOB.
    let (client_io2, server_io2) = tokio::io::duplex(64 * 1024);
    let server_ssl2 = Ssl::new(&hang_ctx).unwrap();
    let server_acceptor2 =
        SslAcceptor::new(server_ssl2, server_io2, Duration::from_secs(5)).unwrap();

    let mut connector_builder2 = SslConnector::builder(SslMethod::tls_client()).unwrap();
    connector_builder2.set_verify(SslVerifyMode::NONE);
    let client_ssl2 = connector_builder2
        .build()
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap();
    let client_connector2 = VeySslConnector::new(client_ssl2, client_io2).unwrap();

    let client_task = tokio::spawn(client_connector2.connect());
    let cancelled =
        tokio::time::timeout(Duration::from_millis(50), server_acceptor2.accept()).await;
    assert!(cancelled.is_err());
    client_task.abort();

    // 3. Subsequent normal handshake on the same thread succeeds cleanly.
    let ok_provider = MockKeylessProvider::new(
        vec![(key_id, pkey)],
        ProviderMode::AsyncDelay(Duration::from_millis(10)),
    );
    let mut ok_builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    ok_builder
        .set_external_key_provider(ok_provider.clone())
        .unwrap();
    ok_builder
        .set_certificate_with_external_key(&cert, None)
        .unwrap();
    let ok_ctx = ok_builder.build().into_context();

    run_handshake(&ok_ctx, |_| {}).await.unwrap();
    assert_eq!(ok_provider.sign_calls(), 1);
}
