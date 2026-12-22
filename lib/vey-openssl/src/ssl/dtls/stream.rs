/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future::poll_fn;
use std::io;
use std::os::raw::c_int;
use std::pin::Pin;
use std::task::ready;
use std::task::{Context, Poll};

use openssl::error::ErrorStack;
use openssl::foreign_types::ForeignTypeRef;
use openssl::ssl::{ErrorCode, Ssl, SslDgram, SslRef};
use tokio::time::Sleep;

#[cfg(async_engine)]
use super::super::{AsyncEnginePoller, NullIo, SslAsyncModeExt};
use super::DtlsBatchStats;
use super::transport::AsyncDatagram;
use super::udp::BatchIo;
#[cfg(async_engine)]
use crate::async_pool::AsyncWorkerHandle;
#[cfg(any(async_engine, boringssl, awslc))]
use crate::private_key::ExternalKeySlot;

const HANDSHAKE_STEPS: usize = 64;

#[derive(Clone, Copy)]
enum Role {
    Connect,
    Accept,
}

#[cfg(async_engine)]
struct AssertSend<T>(T);

// SAFETY: `AsyncWorkerHandle::run` blocks the calling thread until the closure
// returns, so this borrow of the DTLS BIO is not used concurrently and does not
// outlive the call. The transport does not have to be `Send`.
#[cfg(async_engine)]
unsafe impl<T> Send for AssertSend<T> {}

#[cfg(async_engine)]
#[derive(Clone, Copy)]
enum PendingOp {
    Read,
    Write,
    Shutdown,
}

#[derive(Clone, Copy)]
enum SslOp {
    Read,
    Write,
    Shutdown,
}

/// Client handshake over [`DtlsStream`].
///
/// `T` is the datagram transport. [`tokio::net::UdpSocket`] sends and receives
/// in batches; any other [`AsyncDatagram`] moves one datagram at a time.
///
/// `SslMode::ASYNC` is driven the same way as [`crate::SslConnector`]: an
/// engine poller, a worker thread on multi-thread runtimes, and a drain of any
/// paused `ASYNC_JOB` on drop.
pub struct DtlsConnector<T: AsyncDatagram> {
    inner: Handshake<T>,
}

/// Server handshake over [`DtlsStream`].
pub struct DtlsAcceptor<T: AsyncDatagram> {
    inner: Handshake<T>,
}

struct Handshake<T: AsyncDatagram> {
    bio: Option<SslDgram<BatchIo<T>>>,
    timer: IoTimer,
    role: Role,
    #[cfg(async_engine)]
    async_engine: Option<AsyncEnginePoller>,
    #[cfg(async_engine)]
    async_worker: Option<AsyncWorkerHandle>,
    #[cfg(any(async_engine, boringssl, awslc))]
    external_key: ExternalKeySlot,
}

struct IoTimer {
    sleep: Option<Pin<Box<Sleep>>>,
}

/// A DTLS session on a datagram transport.
///
/// Application reads and writes are one record at a time. The BIO still
/// accepts a batch whenever OpenSSL calls `BIO_sendmmsg` or `BIO_recvmmsg`.
///
/// `SslMode::ASYNC` stays on the handshake worker. Drop detaches the SSL and
/// drains a paused `ASYNC_JOB` so the engine thread is not left holding it.
pub struct DtlsStream<T: AsyncDatagram> {
    bio: Option<SslDgram<BatchIo<T>>>,
    timer: IoTimer,
    #[cfg(async_engine)]
    async_engine: Option<AsyncEnginePoller>,
    #[cfg(async_engine)]
    async_worker: Option<AsyncWorkerHandle>,
    #[cfg(async_engine)]
    pending_op: Option<PendingOp>,
}

impl<T: AsyncDatagram> DtlsConnector<T> {
    /// `ssl` must already be a DTLS client.
    pub fn new(ssl: Ssl, transport: T) -> io::Result<Self> {
        Ok(DtlsConnector {
            inner: Handshake::new(ssl, transport, Role::Connect)?,
        })
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        self.inner.set_mtu(mtu)
    }

    pub fn poll_connect(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_handshake(cx)
    }

    pub async fn connect(mut self) -> io::Result<DtlsStream<T>> {
        poll_fn(|cx| self.poll_connect(cx)).await?;
        Ok(self.inner.into_stream())
    }
}

impl<T: AsyncDatagram> DtlsAcceptor<T> {
    /// `ssl` must already be a DTLS server.
    pub fn new(ssl: Ssl, transport: T) -> io::Result<Self> {
        Ok(DtlsAcceptor {
            inner: Handshake::new(ssl, transport, Role::Accept)?,
        })
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        self.inner.set_mtu(mtu)
    }

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_handshake(cx)
    }

    pub async fn accept(mut self) -> io::Result<DtlsStream<T>> {
        poll_fn(|cx| self.poll_accept(cx)).await?;
        Ok(self.inner.into_stream())
    }
}

#[cfg(async_engine)]
impl<T: AsyncDatagram> Drop for DtlsStream<T> {
    fn drop(&mut self) {
        let Some(worker) = self.async_worker.clone() else {
            return;
        };
        let waiting = self
            .bio
            .as_ref()
            .is_some_and(|bio| bio.ssl().waiting_for_async());
        if !waiting {
            return;
        }
        let bio = AssertSend(&mut self.bio);
        let Some(drain_stream) = worker.run(move || {
            let bio = bio;
            detach_dgram(bio.0)
        }) else {
            return;
        };
        if let Some(async_engine) = self.async_engine.take() {
            let op = self.pending_op.unwrap_or(PendingOp::Read);
            worker.spawn_drain(drain_dtls_stream_job(drain_stream, async_engine, op));
        }
    }
}

impl<T: AsyncDatagram> DtlsStream<T> {
    fn bio(&self) -> &SslDgram<BatchIo<T>> {
        self.bio.as_ref().expect("dtls bio")
    }

    fn bio_mut(&mut self) -> &mut SslDgram<BatchIo<T>> {
        self.bio.as_mut().expect("dtls bio")
    }

    pub fn ssl(&self) -> &SslRef {
        self.bio().ssl()
    }

    pub fn ssl_mut(&mut self) -> &mut SslRef {
        self.bio_mut().ssl_mut()
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        self.ssl_mut().set_mtu(mtu)?;
        self.bio_mut().get_mut().set_mtu(mtu);
        Ok(())
    }

    pub fn batch_stats(&self) -> DtlsBatchStats {
        self.bio().get_ref().stats()
    }

    pub fn poll_recv(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.poll_ssl(
            cx,
            "read",
            true,
            SslOp::Read,
            buf.as_mut_ptr() as usize,
            buf.len(),
        )
    }

    pub fn poll_send(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll_ssl(
            cx,
            "write",
            false,
            SslOp::Write,
            buf.as_ptr() as usize,
            buf.len(),
        )
    }

    pub async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_recv(cx, buf)).await
    }

    pub async fn send(&mut self, buf: &[u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send(cx, buf)).await
    }

    pub fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // `ZERO_RETURN` means the peer already sent `close_notify`.
        self.poll_ssl(cx, "shutdown", true, SslOp::Shutdown, 0, 0)
            .map(|result| result.map(|_| ()))
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        poll_fn(|cx| self.poll_shutdown(cx)).await
    }

    fn poll_ssl(
        &mut self,
        cx: &mut Context<'_>,
        action: &'static str,
        eof_ok: bool,
        op: SslOp,
        ptr: usize,
        len: usize,
    ) -> Poll<io::Result<usize>> {
        if let Err(err) = self.arm_async_engine(cx) {
            return Poll::Ready(Err(err));
        }
        for _ in 0..HANDSHAKE_STEPS {
            self.bio_mut().get_mut().set_waker(cx.waker());
            self.bio_mut().get_mut().clear_would_block();
            if !waiting_for_async(self.bio().ssl()) {
                let due = self
                    .timer
                    .consume_due(cx, self.bio.as_mut().expect("dtls bio"))?;
                if due && self.bio.as_ref().expect("dtls bio").get_ref().would_block() {
                    self.timer.arm(self.bio.as_ref().expect("dtls bio").ssl());
                    if self.timer.already_due(cx) {
                        continue;
                    }
                    return Poll::Pending;
                }
            }
            self.bio_mut().get_mut().clear_would_block();
            let code = match self.invoke_ssl(op, ptr, len) {
                Ok(code) => code,
                Err(err) => return Poll::Ready(Err(err)),
            };
            match code {
                Ok(n) => {
                    self.clear_pending_op();
                    return Poll::Ready(Ok(n));
                }
                Err(ErrorCode::ZERO_RETURN) if eof_ok => {
                    clear_ssl_errors();
                    self.clear_pending_op();
                    return Poll::Ready(Ok(0));
                }
                Err(code) if wants_io(code) => {
                    clear_ssl_errors();
                    if self.bio.as_ref().expect("dtls bio").get_ref().would_block() {
                        self.timer.arm(self.bio.as_ref().expect("dtls bio").ssl());
                        if self.timer.already_due(cx) {
                            continue;
                        }
                        return Poll::Pending;
                    }
                }
                #[cfg(async_engine)]
                Err(ErrorCode::WANT_ASYNC) => {
                    clear_ssl_errors();
                    self.pending_op = Some(pending_op(op));
                    ready!(self.poll_async_engine(cx))?;
                }
                #[cfg(async_engine)]
                Err(ErrorCode::WANT_ASYNC_JOB) => {
                    clear_ssl_errors();
                    if let Some(engine) = &mut self.async_engine {
                        ready!(engine.poll_retry_later(cx));
                        continue;
                    }
                    return Poll::Pending;
                }
                Err(code) => {
                    self.clear_pending_op();
                    let bio_err = self.bio_mut().get_mut().take_error();
                    return Poll::Ready(Err(ssl_failure(action, code, bio_err)));
                }
            }
        }
        Poll::Ready(Err(io::Error::other("dtls operation did not settle")))
    }

    #[cfg(async_engine)]
    fn arm_async_engine(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let Some(engine) = &self.async_engine else {
            return Ok(());
        };
        // The worker thread initializes itself inside `invoke_ssl`. This
        // thread only needs the init when it runs the SSL call directly.
        if self.async_worker.is_none() {
            crate::async_job::async_thread_init_from_env().map_err(io::Error::other)?;
        }
        engine.set_cx(cx);
        Ok(())
    }

    #[cfg(not(async_engine))]
    fn arm_async_engine(&mut self, _cx: &mut Context<'_>) -> io::Result<()> {
        Ok(())
    }

    #[cfg(async_engine)]
    fn clear_pending_op(&mut self) {
        self.pending_op = None;
    }

    #[cfg(not(async_engine))]
    fn clear_pending_op(&mut self) {}

    /// Run one SSL call. With a worker, the call happens on that thread.
    ///
    /// `ptr`/`len` describe the caller's buffer. `AsyncWorkerHandle::run`
    /// blocks until the closure returns, so the buffer stays borrowed for the
    /// whole call. The pointer is passed as `usize` because a raw pointer is
    /// not `Send`.
    #[cfg(async_engine)]
    fn invoke_ssl(
        &mut self,
        op: SslOp,
        ptr: usize,
        len: usize,
    ) -> io::Result<Result<usize, ErrorCode>> {
        let ssl = self.bio().ssl().as_ptr() as usize;
        let invoke = move || -> io::Result<Result<usize, ErrorCode>> {
            crate::async_job::async_thread_init_from_env().map_err(io::Error::other)?;
            Ok(ssl_op(op, ssl as *mut openssl_sys::SSL, ptr, len))
        };
        if let Some(worker) = &self.async_worker {
            worker.run(invoke)
        } else {
            invoke()
        }
    }

    #[cfg(not(async_engine))]
    fn invoke_ssl(
        &mut self,
        op: SslOp,
        ptr: usize,
        len: usize,
    ) -> io::Result<Result<usize, ErrorCode>> {
        Ok(ssl_op(op, self.bio().ssl().as_ptr(), ptr, len))
    }

    #[cfg(async_engine)]
    fn poll_async_engine(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let DtlsStream {
            bio, async_engine, ..
        } = self;
        let Some(engine) = async_engine.as_mut() else {
            return Poll::Ready(Err(io::Error::other("async engine poller is not set")));
        };
        let Some(bio) = bio.as_ref() else {
            return Poll::Ready(Err(io::Error::other("dtls bio")));
        };
        engine.poll_ready(bio.ssl(), cx)
    }
}

#[cfg(async_engine)]
impl<T: AsyncDatagram> Drop for Handshake<T> {
    fn drop(&mut self) {
        self.abort_paused_external_key(io::Error::new(
            io::ErrorKind::Interrupted,
            "dtls handshake dropped",
        ));
        self.drain_in_flight_hardware_job();
    }
}

impl<T: AsyncDatagram> Handshake<T> {
    #[cfg(async_engine)]
    fn new(mut ssl: Ssl, transport: T, role: Role) -> io::Result<Self> {
        let async_engine = AsyncEnginePoller::new(&mut ssl).map_err(io::Error::other)?;
        let async_worker = AsyncWorkerHandle::for_ssl(&ssl);
        // Leave an MTU the caller already set. Otherwise OpenSSL asks the BIO,
        // which answers with `BatchIo`'s default.
        let bio = SslDgram::new(ssl, BatchIo::new(transport)).map_err(io::Error::other)?;
        Ok(Handshake {
            bio: Some(bio),
            timer: IoTimer::new(),
            role,
            async_engine,
            async_worker,
            external_key: ExternalKeySlot::default(),
        })
    }

    #[cfg(not(async_engine))]
    fn new(ssl: Ssl, transport: T, role: Role) -> io::Result<Self> {
        // Leave an MTU the caller already set. Otherwise OpenSSL asks the BIO,
        // which answers with `BatchIo`'s default.
        let bio = SslDgram::new(ssl, BatchIo::new(transport)).map_err(io::Error::other)?;
        Ok(Handshake {
            bio: Some(bio),
            timer: IoTimer::new(),
            role,
            #[cfg(any(boringssl, awslc))]
            external_key: ExternalKeySlot::default(),
        })
    }

    fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        let bio = self.bio.as_mut().expect("dtls handshake bio");
        bio.ssl_mut().set_mtu(mtu)?;
        bio.get_mut().set_mtu(mtu);
        Ok(())
    }

    #[cfg(async_engine)]
    fn into_stream(mut self) -> DtlsStream<T> {
        DtlsStream {
            bio: Some(self.bio.take().expect("dtls handshake bio")),
            timer: IoTimer::new(),
            async_engine: self.async_engine.take(),
            async_worker: self.async_worker.take(),
            pending_op: None,
        }
    }

    #[cfg(not(async_engine))]
    fn into_stream(mut self) -> DtlsStream<T> {
        DtlsStream {
            bio: Some(self.bio.take().expect("dtls handshake bio")),
            timer: IoTimer::new(),
        }
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(err) = self.prepare_async(cx) {
            return Poll::Ready(Err(err));
        }
        for _ in 0..HANDSHAKE_STEPS {
            {
                let bio = self.bio.as_mut().expect("dtls handshake bio");
                bio.get_mut().set_waker(cx.waker());
                bio.get_mut().clear_would_block();
            }
            ready!(self.poll_external_key(cx));
            let paused = waiting_for_async(self.bio.as_ref().expect("dtls handshake bio").ssl());
            if !paused {
                let due = {
                    let bio = self.bio.as_mut().expect("dtls handshake bio");
                    self.timer.consume_due(cx, bio)?
                };
                if due && self.blocked() {
                    let bio = self.bio.as_ref().expect("dtls handshake bio");
                    self.timer.arm(bio.ssl());
                    if self.timer.already_due(cx) {
                        continue;
                    }
                    return Poll::Pending;
                }
            }
            self.bio
                .as_mut()
                .expect("dtls handshake bio")
                .get_mut()
                .clear_would_block();
            let result = match self.drive_handshake() {
                Ok(result) => result,
                Err(err) => return Poll::Ready(Err(err)),
            };
            match result {
                Ok(()) => return Poll::Ready(Ok(())),
                Err(code) if wants_io(code) => {
                    clear_ssl_errors();
                    if self.blocked() {
                        let bio = self.bio.as_ref().expect("dtls handshake bio");
                        self.timer.arm(bio.ssl());
                        if self.timer.already_due(cx) {
                            continue;
                        }
                        return Poll::Pending;
                    }
                }
                #[cfg(any(boringssl, awslc))]
                Err(ErrorCode::WANT_PRIVATE_KEY_OPERATION) => {
                    clear_ssl_errors();
                    if self.external_key.is_running() {
                        continue;
                    }
                    return Poll::Pending;
                }
                #[cfg(async_engine)]
                Err(ErrorCode::WANT_ASYNC) => {
                    clear_ssl_errors();
                    if self.external_key.is_running() {
                        continue;
                    }
                    ready!(self.poll_async_engine(cx))?;
                }
                #[cfg(async_engine)]
                Err(ErrorCode::WANT_ASYNC_JOB) => {
                    clear_ssl_errors();
                    if let Some(engine) = &mut self.async_engine {
                        ready!(engine.poll_retry_later(cx));
                        continue;
                    }
                    return Poll::Pending;
                }
                Err(code) => {
                    let bio_err = self
                        .bio
                        .as_mut()
                        .expect("dtls handshake bio")
                        .get_mut()
                        .take_error();
                    return Poll::Ready(Err(ssl_failure("handshake", code, bio_err)));
                }
            }
        }
        Poll::Ready(Err(io::Error::other("dtls handshake did not settle")))
    }

    fn handshake_ssl(&self) -> *mut openssl_sys::SSL {
        self.bio
            .as_ref()
            .expect("dtls handshake bio")
            .ssl()
            .as_ptr()
    }

    #[cfg(async_engine)]
    fn drive_handshake(&mut self) -> io::Result<Result<(), ErrorCode>> {
        // The pointer is only used on the worker while this thread is parked.
        let ssl = self.handshake_ssl() as usize;
        let role = self.role;
        let external_key = &mut self.external_key;
        let mut invoke = move || -> Result<Result<(), ErrorCode>, ErrorStack> {
            crate::async_job::async_thread_init_from_env()?;
            let ssl = ssl as *mut openssl_sys::SSL;
            Ok(external_key.enter_scope(move || handshake_call(role, ssl)))
        };
        let outcome = if let Some(worker) = &self.async_worker {
            worker.run(invoke)
        } else {
            invoke()
        };
        outcome.map_err(io::Error::other)
    }

    #[cfg(any(boringssl, awslc))]
    fn drive_handshake(&mut self) -> io::Result<Result<(), ErrorCode>> {
        let ssl = self.handshake_ssl();
        let role = self.role;
        Ok(self.external_key.enter_scope(|| handshake_call(role, ssl)))
    }

    #[cfg(not(any(async_engine, boringssl, awslc)))]
    fn drive_handshake(&mut self) -> io::Result<Result<(), ErrorCode>> {
        Ok(handshake_call(self.role, self.handshake_ssl()))
    }

    fn blocked(&self) -> bool {
        self.bio
            .as_ref()
            .expect("dtls handshake bio")
            .get_ref()
            .would_block()
    }

    #[cfg(not(async_engine))]
    fn prepare_async(&mut self, _cx: &mut Context<'_>) -> io::Result<()> {
        Ok(())
    }

    #[cfg(any(async_engine, boringssl, awslc))]
    fn poll_external_key(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.external_key.is_running() {
            ready!(self.external_key.poll_complete(cx));
        }
        Poll::Ready(())
    }

    #[cfg(not(any(async_engine, boringssl, awslc)))]
    fn poll_external_key(&mut self, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }

    #[cfg(async_engine)]
    fn prepare_async(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.async_worker.is_none() {
            self.external_key.check_same_thread()?;
            if let Some(bio) = self.bio.as_ref()
                && !self.external_key.has_paused_job()
                && !bio.ssl().waiting_for_async()
            {
                self.async_worker = AsyncWorkerHandle::for_ssl(bio.ssl());
            }
        }
        if let Some(engine) = &self.async_engine {
            engine.set_cx(cx);
        }
        Ok(())
    }

    #[cfg(async_engine)]
    fn poll_async_engine(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Handshake {
            bio, async_engine, ..
        } = self;
        let Some(engine) = async_engine.as_mut() else {
            return Poll::Ready(Err(io::Error::other("async engine poller is not set")));
        };
        let Some(bio) = bio.as_ref() else {
            return Poll::Ready(Err(io::Error::other("dtls handshake bio")));
        };
        engine.poll_ready(bio.ssl(), cx)
    }

    #[cfg(async_engine)]
    fn abort_paused_external_key(&mut self, err: io::Error) {
        if !self.external_key.has_paused_job() {
            return;
        }
        let Some(bio) = self.bio.as_mut() else {
            return;
        };
        bio.get_mut().set_waker(std::task::Waker::noop());
        let ssl = bio.ssl().as_ptr() as usize;
        let role = self.role;
        let external_key = &mut self.external_key;
        if let Some(worker) = &self.async_worker {
            worker.run(move || {
                let ssl = ssl as *mut openssl_sys::SSL;
                if external_key.is_on_paused_thread() {
                    external_key.abort_paused(err);
                    let _ = external_key.enter_scope(|| handshake_call(role, ssl));
                }
            });
        } else if external_key.is_on_paused_thread() {
            let ssl = ssl as *mut openssl_sys::SSL;
            external_key.abort_paused(err);
            let _ = external_key.enter_scope(|| handshake_call(role, ssl));
        }
    }

    #[cfg(async_engine)]
    fn drain_in_flight_hardware_job(&mut self) {
        let Some(worker) = self.async_worker.clone() else {
            return;
        };
        let waiting = self
            .bio
            .as_ref()
            .is_some_and(|bio| bio.ssl().waiting_for_async());
        if !waiting {
            return;
        }
        let role = self.role;
        let bio = AssertSend(&mut self.bio);
        let Some(drain_stream) = worker.run(move || {
            let bio = bio;
            detach_dgram(bio.0)
        }) else {
            return;
        };
        if let Some(async_engine) = self.async_engine.take() {
            worker.spawn_drain(drain_dtls_job(drain_stream, async_engine, role));
        }
    }
}

impl IoTimer {
    fn new() -> Self {
        IoTimer { sleep: None }
    }

    fn arm(&mut self, ssl: &SslRef) {
        self.sleep = ssl
            .dtls_timeout()
            .map(|dur| Box::pin(tokio::time::sleep(dur)));
    }

    fn consume_due<T: AsyncDatagram>(
        &mut self,
        cx: &mut Context<'_>,
        bio: &mut SslDgram<BatchIo<T>>,
    ) -> io::Result<bool> {
        let Some(timer) = self.sleep.as_mut() else {
            return Ok(false);
        };
        if timer.as_mut().poll(cx).is_pending() {
            return Ok(false);
        }
        self.sleep = None;
        // A previous failure must not be blamed on this retransmit.
        let _ = bio.get_mut().take_error();
        let timeout = bio.ssl_mut().dtls_handle_timeout();
        match timeout {
            // OpenSSL can report the timeout handled even when the BIO write
            // failed. The socket error is the one the caller should see.
            Ok(fired) => match bio.get_mut().take_error() {
                Some(err) => {
                    clear_ssl_errors();
                    Err(err)
                }
                None => Ok(fired),
            },
            // The flight is still queued. A blocked write is `WANT_WRITE`, not
            // a failed handshake; the caller re-arms the timer and waits.
            Err(err) if wants_io(err.code()) => {
                clear_ssl_errors();
                Ok(true)
            }
            Err(err) => {
                clear_ssl_errors();
                // A BIO failure leaves the socket error here. An empty OpenSSL
                // queue would otherwise surface as "unexpected EOF".
                Err(bio
                    .get_mut()
                    .take_error()
                    .unwrap_or_else(|| io::Error::other(err)))
            }
        }
    }

    fn already_due(&mut self, cx: &mut Context<'_>) -> bool {
        match self.sleep.as_mut() {
            Some(timer) => timer.as_mut().poll(cx).is_ready(),
            None => false,
        }
    }
}

#[cfg(async_engine)]
fn pending_op(op: SslOp) -> PendingOp {
    match op {
        SslOp::Read => PendingOp::Read,
        SslOp::Write => PendingOp::Write,
        SslOp::Shutdown => PendingOp::Shutdown,
    }
}

fn ssl_op(
    op: SslOp,
    ssl: *mut openssl_sys::SSL,
    ptr: usize,
    len: usize,
) -> Result<usize, ErrorCode> {
    match op {
        SslOp::Read => {
            let buf = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, len) };
            ssl_read(ssl, buf)
        }
        SslOp::Write => {
            let buf = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
            ssl_write(ssl, buf)
        }
        SslOp::Shutdown => ssl_shutdown(ssl),
    }
}

fn wants_io(code: ErrorCode) -> bool {
    code == ErrorCode::WANT_READ || code == ErrorCode::WANT_WRITE
}

#[cfg(async_engine)]
fn waiting_for_async(ssl: &SslRef) -> bool {
    ssl.waiting_for_async()
}

#[cfg(not(async_engine))]
fn waiting_for_async(_ssl: &SslRef) -> bool {
    false
}

fn handshake_call(role: Role, ssl: *mut openssl_sys::SSL) -> Result<(), ErrorCode> {
    match role {
        Role::Connect => ssl_status(unsafe { openssl_sys::SSL_connect(ssl) }, ssl),
        Role::Accept => ssl_status(unsafe { openssl_sys::SSL_accept(ssl) }, ssl),
    }
}

#[cfg(async_engine)]
fn detach_dgram<T: AsyncDatagram>(
    bio: &mut Option<SslDgram<BatchIo<T>>>,
) -> Option<openssl::ssl::SslStream<NullIo>> {
    use openssl::foreign_types::ForeignType;

    let dgram = bio.take()?;
    let ssl_ptr = dgram.ssl().as_ptr();
    if unsafe { crate::ffi::SSL_up_ref(ssl_ptr) } != 1 {
        return None;
    }
    let owned = unsafe { Ssl::from_ptr(ssl_ptr) };
    let drain = openssl::ssl::SslStream::new(owned, NullIo).ok()?;
    drop(dgram);
    Some(drain)
}

#[cfg(async_engine)]
async fn drain_dtls_stream_job(
    mut stream: openssl::ssl::SslStream<NullIo>,
    mut async_engine: AsyncEnginePoller,
    op: PendingOp,
) {
    let mut scratch = [0u8; 1];
    let _ = poll_fn(|cx| -> Poll<io::Result<()>> {
        async_engine.set_cx(cx);
        loop {
            if !stream.ssl().waiting_for_async() {
                return Poll::Ready(Ok(()));
            }
            let err = match op {
                PendingOp::Read => match stream.ssl_read(&mut scratch) {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(err) => err,
                },
                PendingOp::Write => match stream.ssl_write(&scratch) {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(err) => err,
                },
                PendingOp::Shutdown => match stream.shutdown() {
                    Ok(_) => return Poll::Ready(Ok(())),
                    Err(err) => err,
                },
            };
            match err.code() {
                ErrorCode::WANT_ASYNC => {
                    ready!(async_engine.poll_ready(stream.ssl(), cx))?;
                }
                ErrorCode::WANT_ASYNC_JOB => {
                    ready!(async_engine.poll_retry_later(cx));
                }
                _ => return Poll::Ready(Ok(())),
            }
        }
    })
    .await;
}

#[cfg(async_engine)]
async fn drain_dtls_job(
    mut stream: openssl::ssl::SslStream<NullIo>,
    mut async_engine: AsyncEnginePoller,
    role: Role,
) {
    let _ = poll_fn(|cx| -> Poll<io::Result<()>> {
        async_engine.set_cx(cx);
        loop {
            if !stream.ssl().waiting_for_async() {
                return Poll::Ready(Ok(()));
            }
            let resumed = match role {
                Role::Connect => stream.connect(),
                Role::Accept => stream.accept(),
            };
            match resumed {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(err) => match err.code() {
                    ErrorCode::WANT_ASYNC => {
                        ready!(async_engine.poll_ready(stream.ssl(), cx))?;
                    }
                    ErrorCode::WANT_ASYNC_JOB => {
                        ready!(async_engine.poll_retry_later(cx));
                    }
                    _ => return Poll::Ready(Ok(())),
                },
            }
        }
    })
    .await;
}

fn ssl_status(ret: c_int, ssl: *mut openssl_sys::SSL) -> Result<(), ErrorCode> {
    if ret > 0 {
        Ok(())
    } else {
        Err(ErrorCode::from_raw(unsafe {
            openssl_sys::SSL_get_error(ssl, ret)
        }))
    }
}

fn ssl_shutdown(ssl: *mut openssl_sys::SSL) -> Result<usize, ErrorCode> {
    // `0` is close_notify sent. `1` is the peer's close_notify received too.
    match unsafe { openssl_sys::SSL_shutdown(ssl) } {
        0 | 1 => Ok(0),
        ret => Err(ErrorCode::from_raw(unsafe {
            openssl_sys::SSL_get_error(ssl, ret)
        })),
    }
}

fn clear_ssl_errors() {
    let _ = ErrorStack::get();
}

fn ssl_failure(action: &str, code: ErrorCode, bio_err: Option<io::Error>) -> io::Error {
    let stack = ErrorStack::get();
    if let Some(err) = bio_err {
        return err;
    }
    if stack.errors().is_empty() {
        io::Error::other(format!("dtls {action} failed: {code:?}"))
    } else {
        io::Error::other(stack)
    }
}

fn ssl_io_count(ret: c_int, n: usize, ssl: *mut openssl_sys::SSL) -> Result<usize, ErrorCode> {
    if ret > 0 {
        Ok(n)
    } else {
        Err(ErrorCode::from_raw(unsafe {
            openssl_sys::SSL_get_error(ssl, ret)
        }))
    }
}

// BoringSSL never grew `SSL_read_ex` or `SSL_write_ex`. AWS-LC and OpenSSL have them.
#[cfg(boringssl)]
fn ssl_read(ssl: *mut openssl_sys::SSL, buf: &mut [u8]) -> Result<usize, ErrorCode> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = c_int::try_from(buf.len()).unwrap_or(c_int::MAX);
    let ret = unsafe { openssl_sys::SSL_read(ssl, buf.as_mut_ptr().cast(), len) };
    ssl_io_count(ret, ret as usize, ssl)
}

#[cfg(not(boringssl))]
fn ssl_read(ssl: *mut openssl_sys::SSL, buf: &mut [u8]) -> Result<usize, ErrorCode> {
    if buf.is_empty() {
        return Ok(0);
    }
    let mut read = 0usize;
    let ret =
        unsafe { openssl_sys::SSL_read_ex(ssl, buf.as_mut_ptr().cast(), buf.len(), &mut read) };
    ssl_io_count(ret, read, ssl)
}

#[cfg(boringssl)]
fn ssl_write(ssl: *mut openssl_sys::SSL, buf: &[u8]) -> Result<usize, ErrorCode> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = c_int::try_from(buf.len()).unwrap_or(c_int::MAX);
    let ret = unsafe { openssl_sys::SSL_write(ssl, buf.as_ptr().cast(), len) };
    ssl_io_count(ret, ret as usize, ssl)
}

#[cfg(not(boringssl))]
fn ssl_write(ssl: *mut openssl_sys::SSL, buf: &[u8]) -> Result<usize, ErrorCode> {
    if buf.is_empty() {
        return Ok(0);
    }
    let mut written = 0usize;
    let ret =
        unsafe { openssl_sys::SSL_write_ex(ssl, buf.as_ptr().cast(), buf.len(), &mut written) };
    ssl_io_count(ret, written, ssl)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    #[cfg(unix)]
    use std::os::fd::{AsRawFd, RawFd};
    #[cfg(windows)]
    use std::os::windows::io::AsRawSocket;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[cfg(windows)]
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    #[cfg(windows)]
    use windows_sys::Win32::Networking::WinSock::{SD_SEND, SOCKET, closesocket, shutdown};
    #[cfg(windows)]
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    use atomic_waker::AtomicWaker;

    use openssl::asn1::Asn1Time;
    use openssl::bn::BigNum;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::pkey::PKey;
    use openssl::ssl::{SslContext, SslMethod, SslVerifyMode, SslVersion};
    use openssl::x509::{X509, X509NameBuilder};
    use tokio::net::UdpSocket;

    use super::super::AsyncDatagram;
    use super::*;

    fn cert_and_key() -> (X509, PKey<openssl::pkey::Private>) {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "dtls.vey").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        let serial = BigNum::from_u32(1).unwrap();
        let serial = openssl::asn1::Asn1Integer::from_bn(&serial).unwrap();
        cert.set_serial_number(&serial).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(Asn1Time::days_from_now(0).unwrap().as_ref())
            .unwrap();
        cert.set_not_after(Asn1Time::days_from_now(1).unwrap().as_ref())
            .unwrap();
        cert.sign(&key, MessageDigest::sha256()).unwrap();
        (cert.build(), key)
    }

    fn dtls_pair() -> (SslContext, SslContext) {
        let (cert, key) = cert_and_key();
        let mut server = SslContext::builder(SslMethod::dtls_server()).unwrap();
        server.set_certificate(&cert).unwrap();
        server.set_private_key(&key).unwrap();
        server.check_private_key().unwrap();
        server
            .set_min_proto_version(Some(SslVersion::DTLS1_2))
            .unwrap();
        server
            .set_max_proto_version(Some(SslVersion::DTLS1_2))
            .unwrap();

        let mut client = SslContext::builder(SslMethod::dtls_client()).unwrap();
        client.set_verify(SslVerifyMode::NONE);
        client
            .set_min_proto_version(Some(SslVersion::DTLS1_2))
            .unwrap();
        client
            .set_max_proto_version(Some(SslVersion::DTLS1_2))
            .unwrap();
        (client.build(), server.build())
    }

    #[cfg(async_engine)]
    fn set_async_mode(ssl: &mut Ssl, async_mode: bool) {
        if async_mode {
            use openssl::ssl::SslMode;
            ssl.set_mode(SslMode::ASYNC);
        }
    }

    #[cfg(not(async_engine))]
    fn set_async_mode(_ssl: &mut Ssl, _async_mode: bool) {}

    async fn handshake_and_ping<T: AsyncDatagram>(async_mode: bool, client_io: T, server_io: T) {
        let (client_ctx, server_ctx) = dtls_pair();
        let mut client_ssl = Ssl::new(&client_ctx).unwrap();
        let mut server_ssl = Ssl::new(&server_ctx).unwrap();
        set_async_mode(&mut client_ssl, async_mode);
        set_async_mode(&mut server_ssl, async_mode);

        let mut client = DtlsConnector::new(client_ssl, client_io).unwrap();
        let mut server = DtlsAcceptor::new(server_ssl, server_io).unwrap();
        client.set_mtu(300).unwrap();
        server.set_mtu(300).unwrap();

        let joined = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client.connect(), server.accept())
        })
        .await
        .expect("dtls handshake timed out");
        let mut client = joined.0.unwrap();
        let mut server = joined.1.unwrap();

        for stats in [client.batch_stats(), server.batch_stats()] {
            assert!(stats.write_calls + stats.sendmmsg_calls > 0);
            assert!(stats.read_calls + stats.recvmmsg_calls > 0);
        }

        assert_eq!(client.send(b"").await.unwrap(), 0);
        client.send(b"ping").await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("dtls recv timed out")
            .unwrap();
        assert_eq!(&buf[..n], b"ping");

        tokio::time::timeout(Duration::from_secs(5), client.shutdown())
            .await
            .expect("dtls shutdown timed out")
            .unwrap();
        let n = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("dtls close_notify timed out")
            .unwrap();
        assert_eq!(n, 0);
        tokio::time::timeout(Duration::from_secs(5), server.shutdown())
            .await
            .expect("dtls shutdown timed out")
            .unwrap();
    }

    #[tokio::test]
    async fn retransmit_reports_the_socket_error() {
        let (client_ctx, _) = dtls_pair();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client_sock
            .connect(server_sock.local_addr().unwrap())
            .await
            .unwrap();

        let client_ssl = Ssl::new(&client_ctx).unwrap();
        let write_side = duplicate_for_shutdown(&client_sock);
        let client = DtlsConnector::new(client_ssl, client_sock).unwrap();
        let mut connect = std::pin::pin!(client.connect());

        let mut buf = [0u8; 1500];
        let first = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                result = &mut connect => {
                    if let Err(err) = result {
                        panic!("handshake failed before the write side was shut down: {err}");
                    }
                    panic!("handshake finished before the write side was shut down");
                }
                received = server_sock.recv(&mut buf) => received.unwrap(),
            }
        })
        .await
        .expect("client hello timed out");
        assert!(first > 0);
        shutdown_write(write_side);

        let err = match tokio::time::timeout(Duration::from_secs(5), connect)
            .await
            .expect("retransmit timed out")
        {
            Ok(_) => panic!("handshake finished after the write side was shut down"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    fn duplicate_for_shutdown(socket: &UdpSocket) -> RawFd {
        let fd = unsafe { libc::dup(socket.as_raw_fd()) };
        assert!(fd >= 0);
        fd
    }

    #[cfg(unix)]
    fn shutdown_write(fd: RawFd) {
        assert_eq!(unsafe { libc::shutdown(fd, libc::SHUT_WR) }, 0);
        unsafe { libc::close(fd) };
    }

    #[cfg(windows)]
    fn duplicate_for_shutdown(socket: &UdpSocket) -> HANDLE {
        let mut duplicated: HANDLE = std::ptr::null_mut();
        let copied = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                socket.as_raw_socket() as usize as HANDLE,
                GetCurrentProcess(),
                &mut duplicated,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        assert_ne!(copied, 0);
        duplicated
    }

    #[cfg(windows)]
    fn shutdown_write(handle: HANDLE) {
        let socket = handle as usize as SOCKET;
        assert_eq!(unsafe { shutdown(socket, SD_SEND) }, 0);
        assert_eq!(unsafe { closesocket(socket) }, 0);
    }

    async fn connected_udp_pair() -> (UdpSocket, UdpSocket) {
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client_sock
            .connect(server_sock.local_addr().unwrap())
            .await
            .unwrap();
        server_sock
            .connect(client_sock.local_addr().unwrap())
            .await
            .unwrap();
        (client_sock, server_sock)
    }

    /// In-memory datagram pair. This is not a socket: each side queues packets
    /// for the other and wakes its receive side.
    struct Pipe {
        inbound: Arc<Mutex<VecDeque<Vec<u8>>>>,
        outbound: Arc<Mutex<VecDeque<Vec<u8>>>>,
        recv_waker: Arc<AtomicWaker>,
        peer_waker: Arc<AtomicWaker>,
    }

    fn pipe_pair() -> (Pipe, Pipe) {
        let left_to_right = Arc::new(Mutex::new(VecDeque::new()));
        let right_to_left = Arc::new(Mutex::new(VecDeque::new()));
        let left_waker = Arc::new(AtomicWaker::new());
        let right_waker = Arc::new(AtomicWaker::new());
        let left = Pipe {
            inbound: Arc::clone(&right_to_left),
            outbound: Arc::clone(&left_to_right),
            recv_waker: Arc::clone(&left_waker),
            peer_waker: Arc::clone(&right_waker),
        };
        let right = Pipe {
            inbound: left_to_right,
            outbound: right_to_left,
            recv_waker: right_waker,
            peer_waker: left_waker,
        };
        (left, right)
    }

    impl Pipe {
        fn take_packet(
            &self,
            buf: &mut [u8],
        ) -> Option<io::Result<(usize, Option<std::net::SocketAddr>)>> {
            let mut queue = self.inbound.lock().unwrap();
            let len = queue.front()?.len();
            if len > buf.len() {
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "dtls datagram exceeds the receive buffer",
                )));
            }
            let packet = queue.pop_front().expect("datagram");
            buf[..packet.len()].copy_from_slice(&packet);
            Some(Ok((packet.len(), None)))
        }
    }

    impl AsyncDatagram for Pipe {
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            data: &[u8],
            _peer: Option<std::net::SocketAddr>,
        ) -> Poll<io::Result<usize>> {
            self.outbound.lock().unwrap().push_back(data.to_vec());
            self.peer_waker.wake();
            Poll::Ready(Ok(data.len()))
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<(usize, Option<std::net::SocketAddr>)>> {
            if let Some(result) = self.take_packet(buf) {
                return Poll::Ready(result);
            }
            self.recv_waker.register(cx.waker());
            if let Some(result) = self.take_packet(buf) {
                return Poll::Ready(result);
            }
            Poll::Pending
        }

        fn is_connected(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn handshake_and_one_record_use_the_datagram_bio() {
        let (client_sock, server_sock) = connected_udp_pair().await;
        handshake_and_ping(false, client_sock, server_sock).await;
    }

    #[tokio::test]
    async fn handshake_over_a_memory_pipe() {
        let (client_io, server_io) = pipe_pair();
        handshake_and_ping(false, client_io, server_io).await;
    }

    #[cfg(async_engine)]
    #[tokio::test]
    async fn async_mode_handshake_and_one_record() {
        let (client_sock, server_sock) = connected_udp_pair().await;
        handshake_and_ping(true, client_sock, server_sock).await;
    }

    #[cfg(async_engine)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn async_mode_handshake_runs_on_a_worker_thread() {
        let (client_sock, server_sock) = connected_udp_pair().await;
        handshake_and_ping(true, client_sock, server_sock).await;
    }
}
