/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::future::poll_fn;
use std::io;
use std::os::raw::c_int;
use std::pin::Pin;
use std::ptr;
use std::task::{Context, Poll};
use std::time::Duration;

use openssl::error::ErrorStack;
use openssl::foreign_types::ForeignType;
use openssl::ssl::{ErrorCode, Ssl, SslRef};
#[cfg(not(any(boringssl, awslc)))]
use openssl_sys::SSL_ctrl;
use tokio::net::UdpSocket;
use tokio::time::Sleep;

use super::DtlsBatchStats;
use super::bio::DtlsBio;

#[cfg(not(any(boringssl, awslc)))]
const DTLS_CTRL_GET_TIMEOUT: c_int = 73;
#[cfg(not(any(boringssl, awslc)))]
const DTLS_CTRL_HANDLE_TIMEOUT: c_int = 74;
const HANDSHAKE_STEPS: usize = 64;

enum Role {
    Connect,
    Accept,
}

/// Client handshake over [`DtlsStream`].
pub struct DtlsConnector {
    inner: Handshake,
}

/// Server handshake over [`DtlsStream`].
pub struct DtlsAcceptor {
    inner: Handshake,
}

struct Handshake {
    bio: Option<DtlsBio>,
    timer: IoTimer,
    role: Role,
}

struct IoTimer {
    sleep: Option<Pin<Box<Sleep>>>,
}

/// A DTLS session on a UDP socket.
///
/// Application reads and writes are one record at a time. The UDP BIO still
/// accepts a batch whenever OpenSSL calls `BIO_sendmmsg` or `BIO_recvmmsg`.
pub struct DtlsStream {
    bio: DtlsBio,
    timer: IoTimer,
}

impl DtlsConnector {
    /// `ssl` must already be a DTLS client. `SslMode::ASYNC` is rejected.
    pub fn new(ssl: Ssl, socket: UdpSocket) -> io::Result<Self> {
        Ok(DtlsConnector {
            inner: Handshake::new(ssl, socket, Role::Connect)?,
        })
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        self.inner.set_mtu(mtu)
    }

    pub fn poll_connect(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_handshake(cx)
    }

    pub async fn connect(mut self) -> io::Result<DtlsStream> {
        poll_fn(|cx| self.poll_connect(cx)).await?;
        Ok(self.inner.into_stream())
    }
}

impl DtlsAcceptor {
    /// `ssl` must already be a DTLS server. `SslMode::ASYNC` is rejected.
    pub fn new(ssl: Ssl, socket: UdpSocket) -> io::Result<Self> {
        Ok(DtlsAcceptor {
            inner: Handshake::new(ssl, socket, Role::Accept)?,
        })
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        self.inner.set_mtu(mtu)
    }

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_handshake(cx)
    }

    pub async fn accept(mut self) -> io::Result<DtlsStream> {
        poll_fn(|cx| self.poll_accept(cx)).await?;
        Ok(self.inner.into_stream())
    }
}

impl DtlsStream {
    pub fn ssl(&self) -> &SslRef {
        &self.bio.ssl
    }

    pub fn ssl_mut(&mut self) -> &mut SslRef {
        &mut self.bio.ssl
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        self.ssl_mut().set_mtu(mtu)?;
        self.bio.io_mut().set_mtu(mtu);
        Ok(())
    }

    pub fn batch_stats(&self) -> DtlsBatchStats {
        self.bio.io().stats()
    }

    pub fn poll_recv(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.poll_ssl(cx, "read", |ssl| ssl_read(ssl, buf))
    }

    pub fn poll_send(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll_ssl(cx, "write", |ssl| ssl_write(ssl, buf))
    }

    pub async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_recv(cx, buf)).await
    }

    pub async fn send(&mut self, buf: &[u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_send(cx, buf)).await
    }

    fn poll_ssl(
        &mut self,
        cx: &mut Context<'_>,
        action: &'static str,
        mut op: impl FnMut(*mut openssl_sys::SSL) -> Result<usize, ErrorCode>,
    ) -> Poll<io::Result<usize>> {
        for _ in 0..HANDSHAKE_STEPS {
            self.bio.io_mut().set_waker(cx.waker());
            self.bio.io_mut().clear_would_block();
            let ssl = self.bio.ssl.as_ptr();
            if self.timer.consume_due(cx, ssl)? && self.bio.io().would_block() {
                return Poll::Pending;
            }
            self.bio.io_mut().clear_would_block();
            let code = op(self.bio.ssl.as_ptr());
            match code {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(code) if wants_io(code) => {
                    if self.bio.io().would_block() {
                        self.timer.arm(self.bio.ssl.as_ptr());
                        if self.timer.already_due(cx) {
                            continue;
                        }
                        return Poll::Pending;
                    }
                }
                Err(code) => {
                    return Poll::Ready(Err(self.bio.io_mut().take_error().unwrap_or_else(|| {
                        io::Error::other(format!("dtls {action} failed: {code:?}"))
                    })));
                }
            }
        }
        Poll::Ready(Err(io::Error::other("dtls operation did not settle")))
    }
}

impl Handshake {
    fn new(mut ssl: Ssl, socket: UdpSocket, role: Role) -> io::Result<Self> {
        reject_async_mode(&ssl)?;
        ssl.set_mtu(1200).map_err(io::Error::other)?;
        let bio = DtlsBio::new(ssl, socket).map_err(io::Error::other)?;
        Ok(Handshake {
            bio: Some(bio),
            timer: IoTimer::new(),
            role,
        })
    }

    fn set_mtu(&mut self, mtu: u32) -> Result<(), ErrorStack> {
        let bio = self.bio.as_mut().expect("dtls handshake bio");
        bio.ssl.set_mtu(mtu)?;
        bio.io_mut().set_mtu(mtu);
        Ok(())
    }

    fn into_stream(mut self) -> DtlsStream {
        DtlsStream {
            bio: self.bio.take().expect("dtls handshake bio"),
            timer: IoTimer::new(),
        }
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        for _ in 0..HANDSHAKE_STEPS {
            {
                let bio = self.bio.as_mut().expect("dtls handshake bio");
                bio.io_mut().set_waker(cx.waker());
                bio.io_mut().clear_would_block();
            }
            let ssl = self.bio.as_ref().expect("dtls handshake bio").ssl.as_ptr();
            if self.timer.consume_due(cx, ssl)? && self.blocked() {
                return Poll::Pending;
            }
            self.bio
                .as_mut()
                .expect("dtls handshake bio")
                .io_mut()
                .clear_would_block();
            let ssl = self.bio.as_ref().expect("dtls handshake bio").ssl.as_ptr();
            let result = match self.role {
                Role::Connect => ssl_status(unsafe { openssl_sys::SSL_connect(ssl) }, ssl),
                Role::Accept => ssl_status(unsafe { openssl_sys::SSL_accept(ssl) }, ssl),
            };
            match result {
                Ok(()) => return Poll::Ready(Ok(())),
                Err(code) if wants_io(code) => {
                    if self.blocked() {
                        let ssl = self.bio.as_ref().expect("dtls handshake bio").ssl.as_ptr();
                        self.timer.arm(ssl);
                        if self.timer.already_due(cx) {
                            continue;
                        }
                        return Poll::Pending;
                    }
                }
                Err(code) => {
                    let err = self
                        .bio
                        .as_mut()
                        .expect("dtls handshake bio")
                        .io_mut()
                        .take_error()
                        .unwrap_or_else(|| {
                            io::Error::other(format!("dtls handshake failed: {code:?}"))
                        });
                    return Poll::Ready(Err(err));
                }
            }
        }
        Poll::Ready(Err(io::Error::other("dtls handshake did not settle")))
    }

    fn blocked(&self) -> bool {
        self.bio
            .as_ref()
            .expect("dtls handshake bio")
            .io()
            .would_block()
    }
}

impl IoTimer {
    fn new() -> Self {
        IoTimer { sleep: None }
    }

    fn arm(&mut self, ssl: *mut openssl_sys::SSL) {
        self.sleep = dtls_remaining(ssl).map(|dur| Box::pin(tokio::time::sleep(dur)));
    }

    fn consume_due(
        &mut self,
        cx: &mut Context<'_>,
        ssl: *mut openssl_sys::SSL,
    ) -> io::Result<bool> {
        let Some(timer) = self.sleep.as_mut() else {
            return Ok(false);
        };
        if timer.as_mut().poll(cx).is_pending() {
            return Ok(false);
        }
        self.sleep = None;
        dtls_handle_timeout(ssl)
    }

    fn already_due(&mut self, cx: &mut Context<'_>) -> bool {
        match self.sleep.as_mut() {
            Some(timer) => timer.as_mut().poll(cx).is_ready(),
            None => false,
        }
    }
}

fn wants_io(code: ErrorCode) -> bool {
    code == ErrorCode::WANT_READ || code == ErrorCode::WANT_WRITE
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

fn ssl_read(ssl: *mut openssl_sys::SSL, buf: &mut [u8]) -> Result<usize, ErrorCode> {
    if buf.is_empty() {
        return Ok(0);
    }
    // BoringSSL never grew `SSL_read_ex`. AWS-LC and OpenSSL have it.
    #[cfg(boringssl)]
    let ret = {
        let len = c_int::try_from(buf.len()).unwrap_or(c_int::MAX);
        unsafe { openssl_sys::SSL_read(ssl, buf.as_mut_ptr().cast(), len) }
    };
    #[cfg(not(boringssl))]
    let (ret, read) = {
        let mut read = 0usize;
        let ret =
            unsafe { openssl_sys::SSL_read_ex(ssl, buf.as_mut_ptr().cast(), buf.len(), &mut read) };
        (ret, read)
    };
    if ret > 0 {
        #[cfg(boringssl)]
        {
            Ok(ret as usize)
        }
        #[cfg(not(boringssl))]
        {
            Ok(read)
        }
    } else {
        Err(ErrorCode::from_raw(unsafe {
            openssl_sys::SSL_get_error(ssl, ret)
        }))
    }
}

fn ssl_write(ssl: *mut openssl_sys::SSL, buf: &[u8]) -> Result<usize, ErrorCode> {
    #[cfg(boringssl)]
    let ret = {
        let len = c_int::try_from(buf.len()).unwrap_or(c_int::MAX);
        unsafe { openssl_sys::SSL_write(ssl, buf.as_ptr().cast(), len) }
    };
    #[cfg(not(boringssl))]
    let (ret, written) = {
        let mut written = 0usize;
        let ret =
            unsafe { openssl_sys::SSL_write_ex(ssl, buf.as_ptr().cast(), buf.len(), &mut written) };
        (ret, written)
    };
    if ret > 0 {
        #[cfg(boringssl)]
        {
            Ok(ret as usize)
        }
        #[cfg(not(boringssl))]
        {
            Ok(written)
        }
    } else {
        Err(ErrorCode::from_raw(unsafe {
            openssl_sys::SSL_get_error(ssl, ret)
        }))
    }
}

fn dtls_remaining(ssl: *mut openssl_sys::SSL) -> Option<Duration> {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // BoringSSL and AWS-LC export the timeout helpers directly. `SSL_ctrl`
    // is not in those libraries.
    #[cfg(any(boringssl, awslc))]
    let rc = unsafe { openssl_sys::DTLSv1_get_timeout(ssl, ptr::from_mut(&mut tv).cast()) };
    #[cfg(not(any(boringssl, awslc)))]
    let rc = unsafe { SSL_ctrl(ssl, DTLS_CTRL_GET_TIMEOUT, 0, ptr::from_mut(&mut tv).cast()) };
    if rc != 1 {
        return None;
    }
    Some(Duration::new(tv.tv_sec as u64, (tv.tv_usec as u32) * 1_000))
}

fn dtls_handle_timeout(ssl: *mut openssl_sys::SSL) -> io::Result<bool> {
    #[cfg(any(boringssl, awslc))]
    let rc = unsafe { openssl_sys::DTLSv1_handle_timeout(ssl) };
    #[cfg(not(any(boringssl, awslc)))]
    let rc = unsafe { SSL_ctrl(ssl, DTLS_CTRL_HANDLE_TIMEOUT, 0, ptr::null_mut()) };
    if rc < 0 {
        Err(io::Error::other(ErrorStack::get()))
    } else {
        Ok(rc == 1)
    }
}

#[cfg(async_engine)]
fn reject_async_mode(ssl: &Ssl) -> io::Result<()> {
    use openssl::ssl::SslMode;
    if ssl.mode().contains(SslMode::ASYNC) {
        Err(io::Error::other(
            "dtls udp bio does not support SslMode::ASYNC",
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(async_engine))]
fn reject_async_mode(_ssl: &Ssl) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use openssl::asn1::Asn1Time;
    use openssl::bn::BigNum;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::pkey::PKey;
    use openssl::ssl::{SslContext, SslMethod, SslVerifyMode, SslVersion};
    use openssl::x509::{X509, X509NameBuilder};
    use tokio::net::UdpSocket;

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

    #[tokio::test]
    async fn handshake_and_one_record_use_the_datagram_bio() {
        let (client_ctx, server_ctx) = dtls_pair();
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

        let mut client = DtlsConnector::new(Ssl::new(&client_ctx).unwrap(), client_sock).unwrap();
        let mut server = DtlsAcceptor::new(Ssl::new(&server_ctx).unwrap(), server_sock).unwrap();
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

        client.send(b"ping").await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("dtls recv timed out")
            .unwrap();
        assert_eq!(&buf[..n], b"ping");
    }
}
