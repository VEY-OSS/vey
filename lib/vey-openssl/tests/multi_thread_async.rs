/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    AsyncJobPoolConfig, DecryptRequest, PrivateKeyId, PrivateKeyOperation, PrivateKeyProvider,
    RsaDecryptPadding, SignHash, SignRequest, SslAcceptor, SslConnector as VeySslConnector,
    SslContextPrivateKeyExt, async_job_pool_config, is_async_job_pool_initialized,
    set_async_job_pool_config,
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

struct PendingForeverOp;

impl PrivateKeyOperation for PendingForeverOp {
    fn poll_complete(&mut self, _cx: &mut Context<'_>, _out: &mut [u8]) -> Poll<io::Result<usize>> {
        Poll::Pending
    }
}

struct AsyncMockProvider {
    keys: HashMap<PrivateKeyId, PKey<Private>>,
    delay: Duration,
    hang: bool,
    calls: AtomicUsize,
}

impl AsyncMockProvider {
    fn new(keys: Vec<(PrivateKeyId, PKey<Private>)>, delay: Duration) -> Arc<Self> {
        Arc::new(AsyncMockProvider {
            keys: keys.into_iter().collect(),
            delay,
            hang: false,
            calls: AtomicUsize::new(0),
        })
    }

    fn hanging(keys: Vec<(PrivateKeyId, PKey<Private>)>) -> Arc<Self> {
        Arc::new(AsyncMockProvider {
            keys: keys.into_iter().collect(),
            delay: Duration::ZERO,
            hang: true,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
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
    let rsa = key.rsa().map_err(io::Error::other)?;
    let padding = match req.padding {
        RsaDecryptPadding::Pkcs1 => Padding::PKCS1,
        RsaDecryptPadding::None => Padding::NONE,
    };
    let mut out = vec![0u8; rsa.size() as usize];
    let len = rsa
        .private_decrypt(req.ciphertext, &mut out, padding)
        .map_err(io::Error::other)?;
    out.truncate(len);
    Ok(out)
}

impl PrivateKeyProvider for AsyncMockProvider {
    fn start_sign(
        &self,
        key_id: &PrivateKeyId,
        req: SignRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            return Ok(Box::new(PendingForeverOp));
        }
        let key = self
            .keys
            .get(key_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown key id"))?;
        let computed = perform_sign(key, req);
        let delay = self.delay;
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(computed);
        });
        Ok(Box::new(ChannelOp { rx }))
    }

    fn start_decrypt(
        &self,
        key_id: &PrivateKeyId,
        req: DecryptRequest<'_>,
    ) -> io::Result<Box<dyn PrivateKeyOperation>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            return Ok(Box::new(PendingForeverOp));
        }
        let key = self
            .keys
            .get(key_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown key id"))?;
        let computed = perform_decrypt(key, req);
        let delay = self.delay;
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(computed);
        });
        Ok(Box::new(ChannelOp { rx }))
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

async fn run_handshake(
    server_ctx: &openssl::ssl::SslContext,
    tls_version: Option<SslVersion>,
    cipher_list: Option<&str>,
) -> io::Result<()> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let server_ssl = Ssl::new(server_ctx).unwrap();
    let server_acceptor = SslAcceptor::new(server_ssl, server_io, Duration::from_secs(5)).unwrap();

    let mut connector_builder = SslConnector::builder(SslMethod::tls_client()).unwrap();
    connector_builder.set_verify(SslVerifyMode::NONE);
    if let Some(ver) = tls_version {
        connector_builder.set_min_proto_version(Some(ver)).unwrap();
        connector_builder.set_max_proto_version(Some(ver)).unwrap();
    }
    if let Some(ciphers) = cipher_list {
        connector_builder.set_cipher_list(ciphers).unwrap();
    }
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

#[test]
fn current_thread_zero_overhead_and_multi_thread_pool_lifecycle() {
    let (rsa_cert, rsa_key, rsa_id) = gen_rsa_cert();
    let (ec_cert, ec_key, ec_id) = gen_ecdsa_cert();

    let provider = AsyncMockProvider::new(
        vec![(rsa_id.clone(), rsa_key.clone()), (ec_id.clone(), ec_key)],
        Duration::from_millis(10),
    );

    let mut rsa_builder =
        OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    rsa_builder
        .set_cipher_list("AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256")
        .unwrap();
    rsa_builder
        .set_private_key_provider(provider.clone())
        .unwrap();
    rsa_builder
        .set_external_certificate(&rsa_cert, rsa_id.clone())
        .unwrap();
    let rsa_ctx = Arc::new(rsa_builder.build().into_context());

    let mut ec_builder = OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    ec_builder
        .set_private_key_provider(provider.clone())
        .unwrap();
    ec_builder
        .set_external_certificate(&ec_cert, ec_id)
        .unwrap();
    let ec_ctx = Arc::new(ec_builder.build().into_context());

    // Phase 1: Running on a current_thread runtime must NOT initialize the pool.
    assert!(!is_async_job_pool_initialized());
    let current_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    current_rt.block_on(async {
        run_handshake(&rsa_ctx, Some(SslVersion::TLS1_3), None)
            .await
            .unwrap();
    });
    assert!(
        !is_async_job_pool_initialized(),
        "current_thread runtime should run inline without starting the async-job pool"
    );

    // Phase 2: Configure the global pool before first multi-thread use.
    let mut cfg = AsyncJobPoolConfig::new();
    cfg.set_thread_number(NonZeroUsize::new(2).unwrap());
    cfg.set_thread_name_prefix("vey-mt-test");
    cfg.set_async_job_max_size(64);
    cfg.set_async_job_init_size(2);
    set_async_job_pool_config(cfg.clone()).unwrap();
    assert_eq!(async_job_pool_config(), cfg);

    // Phase 3: Run concurrent handshakes across a 4-thread work-stealing runtime.
    let multi_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    multi_rt.block_on(async {
        let mut handles = Vec::new();
        for i in 0..24usize {
            let ctx = if i % 3 == 0 {
                ec_ctx.clone()
            } else {
                rsa_ctx.clone()
            };
            let (ver, cipher) = match i % 3 {
                0 => (Some(SslVersion::TLS1_3), None),
                1 => (Some(SslVersion::TLS1_3), None),
                _ => (Some(SslVersion::TLS1_2), Some("AES128-GCM-SHA256")),
            };
            handles.push(tokio::spawn(async move {
                run_handshake(&ctx, ver, cipher).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    });
    assert_eq!(provider.calls(), 25);

    #[cfg(not(any(libressl, boringssl, awslc)))]
    {
        assert!(is_async_job_pool_initialized());
        let extra_cfg = AsyncJobPoolConfig::new();
        assert!(
            set_async_job_pool_config(extra_cfg).is_err(),
            "reconfiguring after pool initialization must return Err"
        );
    }

    #[cfg(any(libressl, boringssl, awslc))]
    {
        assert!(
            !is_async_job_pool_initialized(),
            "BoringSSL/AWS-LC does not need the OpenSSL async-job thread pool"
        );
    }

    // Phase 4: Verify timeout & cross-thread Drop cancellation on multi-thread runtime.
    let hang_provider = AsyncMockProvider::hanging(vec![(rsa_id.clone(), rsa_key)]);
    let mut hang_builder =
        OpensslAcceptor::mozilla_intermediate_v6(SslMethod::tls_server()).unwrap();
    hang_builder
        .set_private_key_provider(hang_provider)
        .unwrap();
    hang_builder
        .set_external_certificate(&rsa_cert, rsa_id)
        .unwrap();
    let hang_ctx = Arc::new(hang_builder.build().into_context());

    multi_rt.block_on(async {
        // Built-in timeout on multi-thread runtime
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_ssl = Ssl::new(&hang_ctx).unwrap();
        let acceptor = SslAcceptor::new(server_ssl, server_io, Duration::from_millis(50)).unwrap();

        let mut connector_builder = SslConnector::builder(SslMethod::tls_client()).unwrap();
        connector_builder.set_verify(SslVerifyMode::NONE);
        let client_ssl = connector_builder
            .build()
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let client = VeySslConnector::new(client_ssl, client_io).unwrap();

        let client_task = tokio::spawn(async move {
            let _ = client.connect().await;
        });
        let err = acceptor.accept().await.err().expect("expected timeout");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let _ = client_task.await;

        // Early cancellation / Drop via tokio::select! on multi-thread runtime
        let (client_io2, server_io2) = tokio::io::duplex(64 * 1024);
        let server_ssl2 = Ssl::new(&hang_ctx).unwrap();
        let acceptor2 = SslAcceptor::new(server_ssl2, server_io2, Duration::from_secs(5)).unwrap();

        let mut connector_builder2 = SslConnector::builder(SslMethod::tls_client()).unwrap();
        connector_builder2.set_verify(SslVerifyMode::NONE);
        let client_ssl2 = connector_builder2
            .build()
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let client2 = VeySslConnector::new(client_ssl2, client_io2).unwrap();

        let client_task2 = tokio::spawn(async move {
            let _ = client2.connect().await;
        });
        tokio::select! {
            _ = acceptor2.accept() => panic!("hanging handshake should not finish"),
            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
        }
        let _ = client_task2.await;

        // Pool remains healthy for subsequent handshakes.
        run_handshake(&rsa_ctx, Some(SslVersion::TLS1_3), None)
            .await
            .unwrap();
    });

    // Phase 5: Verify OpensslAsyncTask (including simulated QAT ASYNC_pause_job +
    // async callback wakeup and timeout cleanup) works on a multi-thread runtime.
    #[cfg(all(feature = "async-job", not(any(libressl, boringssl, awslc))))]
    {
        use libc::{c_int, c_void};
        use vey_openssl::async_job::{OpensslAsyncOutput, SyncOperation, TokioAsyncOperation};

        type AsyncCallbackFn = Option<unsafe extern "C" fn(arg: *mut c_void) -> c_int>;
        const ASYNC_STATUS_OK: c_int = 2;

        unsafe extern "C" {
            fn ASYNC_get_current_job() -> *mut c_void;
            fn ASYNC_get_wait_ctx(job: *mut c_void) -> *mut c_void;
            fn ASYNC_WAIT_CTX_get_callback(
                ctx: *mut c_void,
                callback: *mut AsyncCallbackFn,
                callback_arg: *mut *mut c_void,
            ) -> c_int;
            fn ASYNC_WAIT_CTX_set_status(ctx: *mut c_void, status: c_int) -> c_int;
            fn ASYNC_pause_job() -> c_int;
        }

        struct SimulatedHardwareOp {
            val: usize,
            delay: Duration,
        }

        impl SyncOperation for SimulatedHardwareOp {
            type Output = usize;
            fn run(&mut self) -> anyhow::Result<Self::Output> {
                let job = unsafe { ASYNC_get_current_job() };
                assert!(!job.is_null(), "expected to execute inside an ASYNC_JOB");
                let wctx = unsafe { ASYNC_get_wait_ctx(job) };
                assert!(!wctx.is_null());

                let mut cb: AsyncCallbackFn = None;
                let mut cb_arg: *mut c_void = std::ptr::null_mut();
                let rc = unsafe { ASYNC_WAIT_CTX_get_callback(wctx, &mut cb, &mut cb_arg) };
                assert_eq!(rc, 1);
                let cb = cb.expect("async callback should be registered");
                let arg_addr = cb_arg as usize;
                let delay = self.delay;

                let rc = unsafe { ASYNC_WAIT_CTX_set_status(wctx, ASYNC_STATUS_OK) };
                assert_eq!(rc, 1);

                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    unsafe {
                        cb(arg_addr as *mut c_void);
                    }
                });

                let paused = unsafe { ASYNC_pause_job() };
                assert_eq!(paused, 1);
                Ok(self.val * 2)
            }
        }

        multi_rt.block_on(async {
            // 1. Concurrent paused hardware-style jobs completing across worker threads.
            let mut handles = Vec::new();
            for i in 0..8usize {
                handles.push(tokio::spawn(async move {
                    let task = TokioAsyncOperation::build_async_task(
                        SimulatedHardwareOp {
                            val: i,
                            delay: Duration::from_millis(15),
                        },
                        Duration::from_secs(5),
                    )
                    .unwrap();
                    match task.await {
                        OpensslAsyncOutput::Finished(Ok(v)) => assert_eq!(v, i * 2),
                        _ => panic!("expected Finished(Ok)"),
                    }
                }));
            }
            for h in handles {
                h.await.unwrap();
            }

            // 2. Timeout followed by draining OpensslAsyncCleanup on another spawned task.
            let slow_task = TokioAsyncOperation::build_async_task(
                SimulatedHardwareOp {
                    val: 99,
                    delay: Duration::from_millis(80),
                },
                Duration::from_millis(20),
            )
            .unwrap();
            match slow_task.await {
                OpensslAsyncOutput::TimedOut { cleanup } => {
                    let cleanup = cleanup.expect("in-flight ASYNC_JOB should return cleanup");
                    tokio::spawn(async move {
                        cleanup.await.unwrap();
                    })
                    .await
                    .unwrap();
                }
                OpensslAsyncOutput::Finished(_) => panic!("expected TimedOut"),
            }
        });
    }
}
