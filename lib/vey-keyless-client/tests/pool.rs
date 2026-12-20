/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use openssl::ssl::{Ssl, SslAcceptor as OpensslAcceptor, SslMethod};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast, mpsc};

use vey_keyless_client::{
    KeylessClient, KeylessClientConfig, KeylessClientError, KeylessConnector, KeylessPoolConfig,
    KeylessPoolRequest, KeylessPoolStats, MultiplexedConnection, MultiplexedConnectionConfig,
};
use vey_keyless_protocol::{
    KeylessLocalError, KeylessOpCode, KeylessRequestBuilder, KeylessRequestFrame,
    KeylessServerError, READ_BUF_CAPACITY,
};
use vey_openssl::SslAcceptor;
use vey_tls_cert::builder::{RootCertBuilder, TlsServerCertBuilder};
use vey_types::net::{ConnectionPoolConfig, Host, OpensslClientConfigBuilder, UpstreamAddr};

#[derive(Clone, Copy)]
enum ServerBehavior {
    Normal,
    /// Delay based on first payload byte so requests return out-of-order.
    OutOfOrder,
    /// Sleep fixed duration per request, serially on each connection (simplex).
    SlowSerial(Duration),
    /// Drop the connection upon seeing a request once, then serve normally on reconnect.
    CrashFirstConnection,
    /// Never respond to requests.
    Blackhole,
}

async fn serve_stream<S>(
    stream: S,
    behavior: ServerBehavior,
    conn_seq: usize,
    requests_seen: Arc<AtomicUsize>,
    conn_closed: Option<Arc<Notify>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(128);

    let write_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if writer.write_all(&frame).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut read_buf = Vec::with_capacity(READ_BUF_CAPACITY);
    while let Ok(req) = KeylessRequestFrame::read(&mut reader, &mut read_buf).await {
        requests_seen.fetch_add(1, Ordering::Relaxed);
        match behavior {
            ServerBehavior::Blackhole => {
                // Keep socket open without replying.
                continue;
            }
            ServerBehavior::CrashFirstConnection if conn_seq == 0 => {
                // Abruptly close socket mid-flight.
                drop(tx);
                let _ = write_task.await;
                if let Some(notify) = conn_closed {
                    notify.notify_waiters();
                }
                return;
            }
            ServerBehavior::SlowSerial(delay) => {
                tokio::time::sleep(delay).await;
                let frame = handle_request(&req);
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
            ServerBehavior::OutOfOrder => {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let delay_ms = req.payload.first().copied().unwrap_or(0) as u64;
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    let frame = handle_request(&req);
                    let _ = tx.send(frame).await;
                });
            }
            ServerBehavior::Normal | ServerBehavior::CrashFirstConnection => {
                let frame = handle_request(&req);
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        }
    }

    drop(tx);
    let _ = write_task.await;
    if let Some(notify) = conn_closed {
        notify.notify_waiters();
    }
}

fn handle_request(req: &KeylessRequestFrame) -> Vec<u8> {
    if req.opcode == KeylessOpCode::Ping.as_u8() {
        return vey_keyless_protocol::encode_pong_response(req.id, &req.payload).unwrap();
    }
    if req.ski == b"missing-key" {
        return vey_keyless_protocol::encode_error_response(
            req.id,
            KeylessServerError::KeyNotFound.code(),
        );
    }
    let mut out = Vec::with_capacity(4 + req.payload.len());
    out.extend_from_slice(b"sig:");
    out.extend_from_slice(&req.payload);
    vey_keyless_protocol::encode_data_response(req.id, &out).unwrap()
}

async fn spawn_mock_tcp_server(
    behavior: ServerBehavior,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<Notify>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let conn_count = Arc::new(AtomicUsize::new(0));
    let req_count = Arc::new(AtomicUsize::new(0));
    let conn_closed = Arc::new(Notify::new());

    let c_count = conn_count.clone();
    let r_count = req_count.clone();
    let c_closed = conn_closed.clone();

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seq = c_count.fetch_add(1, Ordering::Relaxed);
            let r_count = r_count.clone();
            let c_closed = c_closed.clone();
            tokio::spawn(async move {
                serve_stream(stream, behavior, seq, r_count, Some(c_closed)).await;
            });
        }
    });

    (addr, conn_count, req_count, conn_closed, handle)
}

fn config_for(addr: SocketAddr) -> KeylessClientConfig {
    let mut config = KeylessClientConfig::new(UpstreamAddr::from(addr));
    config.set_connect_timeout(Duration::from_secs(2));
    config.set_request_timeout(Duration::from_secs(2));
    config.set_response_timeout(Duration::from_secs(2));
    config.set_graceful_close_wait(Duration::from_millis(20));
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn basic_request_and_ping_on_demand() {
    let (addr, conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    // min_idle_count = 0 (default): opens a connection on the first request.
    let client = KeylessClient::new(config_for(addr)).unwrap();
    assert_eq!(client.alive_connections(), 0);

    let req = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::EcdsaSignSha256)
        .build(b"digest-01")
        .unwrap();
    let rsp = client.request(req).await.unwrap();
    assert_eq!(rsp, b"sig:digest-01");

    let pong = client.ping(b"heartbeat").await.unwrap();
    assert_eq!(pong, b"heartbeat");

    assert_eq!(conn_count.load(Ordering::Relaxed), 1);
    assert_eq!(client.stats().response_ok(), 2);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiplexed_out_of_order_and_server_error_keeps_connection_alive() {
    let (addr, conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::OutOfOrder).await;

    let mut config = config_for(addr);
    config.set_connection_pool(ConnectionPoolConfig::new(4, 1));
    let client = KeylessClient::new(config).unwrap();

    // Wait briefly for the min_idle connection to come up.
    for _ in 0..50 {
        if client.ready_channels() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(client.ready_channels(), 1);

    let mut handles = Vec::new();
    for i in 0u8..24 {
        let c = client.clone();
        handles.push(tokio::spawn(async move {
            if i % 5 == 0 {
                let req =
                    KeylessRequestBuilder::with_ski(b"missing-key", KeylessOpCode::EcdsaSignSha256)
                        .build(&[20 - (i % 20), i])
                        .unwrap();
                let err = c.request(req).await.unwrap_err();
                assert!(
                    matches!(
                        err,
                        KeylessClientError::ServerError(KeylessServerError::KeyNotFound)
                    ),
                    "unexpected error: {err:?}"
                );
            } else {
                let payload = [40 - i, i, 0xAB];
                let req =
                    KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::EcdsaSignSha256)
                        .build(&payload)
                        .unwrap();
                let rsp = c.request(req).await.unwrap();
                let mut expected = b"sig:".to_vec();
                expected.extend_from_slice(&payload);
                assert_eq!(rsp, expected);
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    // All 24 concurrent requests (including 5 KeyNotFound errors) used the single connection.
    assert_eq!(conn_count.load(Ordering::Relaxed), 1);
    assert_eq!(client.stats().response_server_error(), 5);
    assert_eq!(client.stats().response_ok(), 19);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_new_channel_false_fast_fails_when_cold() {
    let (addr, _conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    let mut config = config_for(addr);
    config.set_wait_new_channel(false);
    let client = KeylessClient::new(config).unwrap();

    let req = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::Ed25519Sign)
        .build(b"msg")
        .unwrap();
    let err = client.request(req.clone()).await.unwrap_err();
    assert!(matches!(err, KeylessClientError::NoAvailableConnection));

    // That call triggered a background connection; once ready, the next call succeeds.
    for _ in 0..50 {
        if client.ready_channels() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rsp = client.request(req).await.unwrap();
    assert_eq!(rsp, b"sig:msg");

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_request_count_rotates_connections_seamlessly() {
    let (addr, conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    let mut config = config_for(addr);
    config.set_connection_max_request_count(5);
    config.set_connection_pool(ConnectionPoolConfig::new(4, 0));
    let client = KeylessClient::new(config).unwrap();

    let mut handles = Vec::new();
    for i in 0u8..25 {
        let c = client.clone();
        handles.push(tokio::spawn(async move {
            let req = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::Ed25519Sign)
                .build(&[i])
                .unwrap();
            let rsp = c.request(req).await.unwrap();
            assert_eq!(rsp, vec![b's', b'i', b'g', b':', i]);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    assert!(
        conn_count.load(Ordering::Relaxed) >= 5,
        "expected >= 5 rotated connections, got {}",
        conn_count.load(Ordering::Relaxed)
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_concurrent_requests_scales_out_for_simplex_server() {
    let (addr, conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::SlowSerial(Duration::from_millis(80))).await;

    let mut config = config_for(addr);
    config.set_max_concurrent_requests(1);
    config.set_connection_pool(ConnectionPoolConfig::new(4, 1));
    let client = KeylessClient::new(config).unwrap();

    for _ in 0..50 {
        if client.ready_channels() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let started = Instant::now();
    let mut handles = Vec::new();
    for i in 0u8..4 {
        let c = client.clone();
        handles.push(tokio::spawn(async move {
            let req = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::Ed25519Sign)
                .build(&[i])
                .unwrap();
            let rsp = c.request(req).await.unwrap();
            assert_eq!(rsp, vec![b's', b'i', b'g', b':', i]);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let elapsed = started.elapsed();

    assert!(
        conn_count.load(Ordering::Relaxed) >= 2,
        "pool should have scaled beyond 1 connection, got {}",
        conn_count.load(Ordering::Relaxed)
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "expected parallel execution across scaled connections, took {elapsed:?}"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_timeout_on_unresponsive_server() {
    let (addr, _conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Blackhole).await;

    let mut config = config_for(addr);
    config.set_request_timeout(Duration::from_millis(120));
    config.set_response_timeout(Duration::from_millis(200));
    let client = KeylessClient::new(config).unwrap();

    let req = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::Ed25519Sign)
        .build(b"stuck")
        .unwrap();
    let err = client.request(req).await.unwrap_err();
    assert!(matches!(err, KeylessClientError::RequestTimeout));
    assert_eq!(client.stats().request_timeout(), 1);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_disconnect_fails_inflight_and_recovers() {
    let (addr, conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::CrashFirstConnection).await;

    let mut config = config_for(addr);
    config.set_connection_pool(ConnectionPoolConfig::new(4, 1));
    let client = KeylessClient::new(config).unwrap();

    for _ in 0..50 {
        if client.ready_channels() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let req = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::Ed25519Sign)
        .build(b"first")
        .unwrap();
    let err = client.request(req).await.unwrap_err();
    assert!(matches!(err, KeylessClientError::ConnectionClosed));

    // Pool automatically replaces the closed connection; next request succeeds.
    let req2 = KeylessRequestBuilder::with_ski(b"valid-ski", KeylessOpCode::Ed25519Sign)
        .build(b"second")
        .unwrap();
    let rsp = client.request(req2).await.unwrap();
    assert_eq!(rsp, b"sig:second");
    assert!(conn_count.load(Ordering::Relaxed) >= 2);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_timeout_closes_excess_connections_when_min_idle_is_zero() {
    let (addr, _conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    let mut pool = ConnectionPoolConfig::new(4, 0);
    pool.set_idle_timeout(Duration::from_millis(120));
    pool.set_check_interval(Duration::from_secs(10));

    let mut config = config_for(addr);
    config.set_connection_pool(pool);
    let client = KeylessClient::new(config).unwrap();

    let pong = client.ping(b"hi").await.unwrap();
    assert_eq!(pong, b"hi");
    assert_eq!(client.alive_connections(), 1);

    for _ in 0..40 {
        if client.alive_connections() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(client.alive_connections(), 0);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_peers_and_drop_closes_connections() {
    let (addr, conn_count, _req_count, conn_closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    let mut config = config_for(addr);
    config.set_connection_pool(ConnectionPoolConfig::new(4, 1));
    config.set_graceful_close_wait(Duration::from_millis(30));
    let client = KeylessClient::new(config).unwrap();

    assert_eq!(client.ping(b"before").await.unwrap(), b"before");
    let before_conns = conn_count.load(Ordering::Relaxed);

    client.update_peers().await;
    for _ in 0..50 {
        if conn_count.load(Ordering::Relaxed) > before_conns {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(conn_count.load(Ordering::Relaxed) > before_conns);
    assert_eq!(client.ping(b"after").await.unwrap(), b"after");

    let closed_wait = conn_closed.notified();
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), closed_wait)
        .await
        .expect("server should observe client close on drop");

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_end_to_end() {
    let root_builder = RootCertBuilder::new_ec256().unwrap();
    let ca_cert = root_builder.build(None).unwrap();

    let tls_host = Host::Domain("keyless.test.local".parse().unwrap());
    let mut srv_builder = TlsServerCertBuilder::new_ec256().unwrap();
    srv_builder.refresh_datetime().unwrap();
    let srv_cert = srv_builder
        .build_fake(&tls_host, &ca_cert, root_builder.pkey(), None)
        .unwrap();

    let mut ctx_builder =
        OpensslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
    ctx_builder.set_certificate(&srv_cert).unwrap();
    ctx_builder.set_private_key(srv_builder.pkey()).unwrap();
    let ssl_ctx = ctx_builder.build().into_context();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let req_count = Arc::new(AtomicUsize::new(0));
    let r_count = req_count.clone();

    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let ssl_ctx = ssl_ctx.clone();
            let r_count = r_count.clone();
            tokio::spawn(async move {
                let ssl = Ssl::new(&ssl_ctx).unwrap();
                let acceptor = SslAcceptor::new(ssl, stream, Duration::from_secs(5)).unwrap();
                if let Ok(tls_stream) = acceptor.accept().await {
                    serve_stream(tls_stream, ServerBehavior::Normal, 0, r_count, None).await;
                }
            });
        }
    });

    let mut tls_client = OpensslClientConfigBuilder::with_cache_for_one_site();
    tls_client.set_no_default_ca_certificates();
    tls_client.set_ca_certificates(vec![ca_cert]).unwrap();

    let mut config = config_for(addr);
    config.set_tls_client(tls_client);
    config.set_tls_name(tls_host);

    let client = KeylessClient::new(config).unwrap();
    let req = KeylessRequestBuilder::with_ski(b"tls-ski", KeylessOpCode::RsaPssSignSha256)
        .build(b"tls-digest")
        .unwrap();
    let rsp = client.request(req).await.unwrap();
    assert_eq!(rsp, b"sig:tls-digest");
    assert_eq!(req_count.load(Ordering::Relaxed), 1);

    client.close_graceful().await;
    server.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_socket_end_to_end() {
    use tokio::net::UnixListener;

    let path = std::env::temp_dir().join(format!(
        "vey-keyless-client-test-{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    let listener = UnixListener::bind(&path).unwrap();
    let req_count = Arc::new(AtomicUsize::new(0));
    let r_count = req_count.clone();

    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let r_count = r_count.clone();
            tokio::spawn(async move {
                serve_stream(stream, ServerBehavior::Normal, 0, r_count, None).await;
            });
        }
    });

    let mut config = KeylessClientConfig::with_unix_socket(path.clone());
    config.set_connect_timeout(Duration::from_secs(2));
    config.set_request_timeout(Duration::from_secs(2));
    config.set_response_timeout(Duration::from_secs(2));

    let client = KeylessClient::new(config).unwrap();
    let req = KeylessRequestBuilder::with_ski(b"unix-ski", KeylessOpCode::Ed25519Sign)
        .build(b"unix-msg")
        .unwrap();
    let rsp = client.request(req).await.unwrap();
    assert_eq!(rsp, b"sig:unix-msg");
    assert_eq!(req_count.load(Ordering::Relaxed), 1);

    drop(client);
    server.abort();
    let _ = std::fs::remove_file(&path);
}

struct FlushFailWriter;

impl AsyncWrite for FlushFailWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "flush failed",
        )))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct PendingReader;

impl AsyncRead for PendingReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

struct FlushFailConnector {
    multiplex_config: MultiplexedConnectionConfig,
}

#[async_trait::async_trait]
impl KeylessConnector for FlushFailConnector {
    type Connection = MultiplexedConnection<PendingReader, FlushFailWriter>;

    async fn new_connection(
        &self,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        quit_notifier: broadcast::Receiver<()>,
        pool_stats: Arc<KeylessPoolStats>,
    ) -> anyhow::Result<Self::Connection> {
        Ok(MultiplexedConnection::new(
            self.multiplex_config,
            pool_stats,
            PendingReader,
            FlushFailWriter,
            req_receiver,
            req_sender,
            quit_notifier,
        ))
    }
}

#[tokio::test]
async fn flush_failure_fails_batched_requests_immediately() {
    let multiplex_config = MultiplexedConnectionConfig {
        response_timeout: Duration::from_secs(10),
        ..Default::default()
    };

    let pool_config = KeylessPoolConfig {
        connection_pool: ConnectionPoolConfig::new(1, 0),
        request_timeout: Duration::from_secs(5),
        graceful_close_wait: Duration::from_millis(10),
        ..Default::default()
    };

    let connector = Arc::new(FlushFailConnector { multiplex_config });
    let client = KeylessClient::with_connector(pool_config, connector).unwrap();

    let start = Instant::now();
    let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
        .build(b"msg")
        .unwrap();
    let err = client.request(req).await.unwrap_err();
    assert!(
        matches!(
            err,
            KeylessClientError::ProtocolError(KeylessLocalError::WriteFailed(_))
        ),
        "expected WriteFailed, got {err:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "flush failure should fail immediately without waiting for response_timeout"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reader_close_with_full_request_buffer_does_not_deadlock_or_livelock() {
    let (addr, _conn_count, _req_count, _closed, handle) =
        spawn_mock_tcp_server(ServerBehavior::CrashFirstConnection).await;

    let mut config = config_for(addr);
    // Keep max_idle_count = 1, max_concurrent_requests = 1, and request_buffer_size = 1 so
    // the request channel fills up while the first connection's reader closes on request #1.
    config.set_connection_pool(ConnectionPoolConfig::new(1, 1));
    config.set_max_concurrent_requests(1);
    config.set_request_buffer_size(1);
    config.set_request_timeout(Duration::from_secs(2));
    config.set_response_timeout(Duration::from_secs(2));

    let client = KeylessClient::new(config).unwrap();
    // Wait until the initial min_idle connection is ready.
    for _ in 0..50 {
        if client.ready_channels() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut tasks = Vec::new();
    for i in 0..8u8 {
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
                .build(&[i])
                .unwrap();
            c.request(req).await
        }));
    }

    let results = tokio::time::timeout(Duration::from_secs(3), async {
        let mut out = Vec::new();
        for t in tasks {
            out.push(t.await.unwrap());
        }
        out
    })
    .await
    .expect("requests must finish without deadlock or livelock");

    assert!(results.iter().any(|r| r.is_ok()));

    // Subsequent requests after reconnect must succeed cleanly.
    let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
        .build(b"after-reconnect")
        .unwrap();
    assert_eq!(client.request(req).await.unwrap(), b"sig:after-reconnect");

    handle.abort();
}

struct FlakyDialConnector {
    addr: SocketAddr,
    fail_times: AtomicUsize,
    attempts: AtomicUsize,
    multiplex_config: MultiplexedConnectionConfig,
}

#[async_trait::async_trait]
impl KeylessConnector for FlakyDialConnector {
    type Connection =
        MultiplexedConnection<tokio::net::tcp::OwnedReadHalf, tokio::net::tcp::OwnedWriteHalf>;

    async fn new_connection(
        &self,
        req_receiver: kanal::AsyncReceiver<KeylessPoolRequest>,
        req_sender: kanal::AsyncSender<KeylessPoolRequest>,
        quit_notifier: broadcast::Receiver<()>,
        pool_stats: Arc<KeylessPoolStats>,
    ) -> anyhow::Result<Self::Connection> {
        let n = self.attempts.fetch_add(1, Ordering::Relaxed);
        if n < self.fail_times.load(Ordering::Relaxed) {
            return Err(anyhow::anyhow!("transient dial failure #{n}"));
        }
        let stream = tokio::net::TcpStream::connect(self.addr).await?;
        let (r, w) = stream.into_split();
        Ok(MultiplexedConnection::new(
            self.multiplex_config,
            pool_stats,
            r,
            w,
            req_receiver,
            req_sender,
            quit_notifier,
        ))
    }
}

#[tokio::test]
async fn dial_failure_retries_even_when_check_interval_is_zero() {
    let (addr, _conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    let mut pool_cfg = ConnectionPoolConfig::new(2, 1);
    pool_cfg.set_check_interval(Duration::ZERO);
    let pool_config = KeylessPoolConfig {
        connection_pool: pool_cfg,
        request_timeout: Duration::from_secs(2),
        graceful_close_wait: Duration::from_millis(10),
        ..Default::default()
    };

    let connector = Arc::new(FlakyDialConnector {
        addr,
        fail_times: AtomicUsize::new(2),
        attempts: AtomicUsize::new(0),
        multiplex_config: MultiplexedConnectionConfig::default(),
    });
    let client = KeylessClient::with_connector(pool_config, connector.clone()).unwrap();

    let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
        .build(b"after-retry")
        .unwrap();
    let rsp = client.request(req).await.unwrap();
    assert_eq!(rsp, b"sig:after-retry");
    assert!(connector.attempts.load(Ordering::Relaxed) >= 3);

    server.abort();
}

#[tokio::test]
async fn close_graceful_waits_for_graceful_close_wait() {
    let (addr, _conn_count, _req_count, closed, server) =
        spawn_mock_tcp_server(ServerBehavior::Normal).await;

    let mut config = config_for(addr);
    config.set_graceful_close_wait(Duration::from_millis(80));
    let client = KeylessClient::new(config).unwrap();

    let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
        .build(b"hello")
        .unwrap();
    assert_eq!(client.request(req).await.unwrap(), b"sig:hello");

    let start = Instant::now();
    client.close_graceful().await;
    assert!(
        start.elapsed() >= Duration::from_millis(70),
        "close_graceful should wait for graceful_close_wait before returning"
    );

    tokio::time::timeout(Duration::from_secs(1), closed.notified())
        .await
        .expect("server connection should close after close_graceful");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staggered_requests_scale_out_when_max_concurrent_requests_saturated() {
    let (addr, conn_count, _req_count, _closed, server) =
        spawn_mock_tcp_server(ServerBehavior::SlowSerial(Duration::from_millis(160))).await;

    let mut config = config_for(addr);
    config.set_connection_pool(ConnectionPoolConfig::new(4, 1));
    config.set_max_concurrent_requests(1);
    config.set_request_timeout(Duration::from_secs(2));
    config.set_response_timeout(Duration::from_secs(2));

    let client = KeylessClient::new(config).unwrap();
    for _ in 0..50 {
        if client.ready_channels() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let start = Instant::now();
    let c1 = client.clone();
    let t1 = tokio::spawn(async move {
        let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
            .build(b"req-a")
            .unwrap();
        c1.request(req).await.unwrap()
    });

    // Wait long enough for conn #1 to send req-a and block in recv_with_permit.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let c2 = client.clone();
    let t2 = tokio::spawn(async move {
        let req = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
            .build(b"req-b")
            .unwrap();
        c2.request(req).await.unwrap()
    });

    assert_eq!(t1.await.unwrap(), b"sig:req-a");
    assert_eq!(t2.await.unwrap(), b"sig:req-b");
    let elapsed = start.elapsed();
    assert!(
        conn_count.load(Ordering::Relaxed) >= 2,
        "pool should open a second connection for staggered request while conn #1 is saturated"
    );
    assert!(
        elapsed < Duration::from_millis(280),
        "staggered request should run in parallel on a new connection, elapsed={elapsed:?}"
    );

    server.abort();
}

#[tokio::test]
async fn timed_out_request_releases_concurrency_permit_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::with_capacity(READ_BUF_CAPACITY);
        let mut idx = 0usize;
        while let Ok(req) = KeylessRequestFrame::read(&mut stream, &mut buf).await {
            idx += 1;
            if idx == 1 {
                // Drop the first request silently to force caller-side request_timeout.
                continue;
            }
            let rsp = handle_request(&req);
            if stream.write_all(&rsp).await.is_err() {
                break;
            }
        }
    });

    let mut config = config_for(addr);
    config.set_connection_pool(ConnectionPoolConfig::new(1, 1));
    config.set_max_concurrent_requests(1);
    config.set_request_timeout(Duration::from_millis(80));
    config.set_response_timeout(Duration::from_secs(5));

    let client = KeylessClient::new(config).unwrap();

    let req1 = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
        .build(b"lost")
        .unwrap();
    let err = client.request(req1).await.unwrap_err();
    assert!(matches!(err, KeylessClientError::RequestTimeout));

    let start = Instant::now();
    let req2 = KeylessRequestBuilder::with_ski(b"ski", KeylessOpCode::Ed25519Sign)
        .build(b"recovered")
        .unwrap();
    let rsp = client
        .request_with_timeout(req2, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(rsp, b"sig:recovered");
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "permit from timed-out request should be pruned promptly without waiting response_timeout"
    );

    server.abort();
}
