/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Datagram BIO whose batch entry points are `BIO_sendmmsg` / `BIO_recvmmsg`.
//!
//! OpenSSL calls those from the DTLS listener demux and from a record layer
//! that has a peer address. A connected socket without that address still
//! uses `BIO_read` / `BIO_write`, one datagram each. Each batch callback is
//! one `sendmmsg` or `recvmmsg`.

use std::io;
use std::mem::ManuallyDrop;
#[cfg(dtls_batch)]
use std::net::SocketAddr;
use std::os::raw::{c_char, c_int, c_long, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::slice;
use std::task::Context;

use openssl::error::ErrorStack;
use openssl::foreign_types::ForeignType;
use openssl::ssl::Ssl;
use openssl_sys::{
    BIO, BIO_clear_retry_flags, BIO_get_data, BIO_meth_free, BIO_meth_new, BIO_meth_set_create,
    BIO_meth_set_ctrl, BIO_meth_set_destroy, BIO_meth_set_puts, BIO_meth_set_read,
    BIO_meth_set_write, BIO_new, BIO_set_data, BIO_set_init, BIO_set_retry_read,
    BIO_set_retry_write, SSL_set_bio,
};

#[cfg(dtls_batch)]
use super::udp::DTLS_BIO_MAX_MSGS;
use super::udp::{BatchIo, InSlot, OutSlot};

const BIO_TYPE_SOURCE_SINK: c_int = 0x0400;
const BIO_TYPE_DESCRIPTOR: c_int = 0x0100;
const BIO_TYPE_DGRAM: c_int = 21 | BIO_TYPE_SOURCE_SINK | BIO_TYPE_DESCRIPTOR;

const BIO_CTRL_EOF: c_int = 2;
const BIO_CTRL_PENDING: c_int = 10;
const BIO_CTRL_FLUSH: c_int = 11;
const BIO_CTRL_WPENDING: c_int = 13;
const BIO_CTRL_DGRAM_QUERY_MTU: c_int = 40;
const BIO_CTRL_DGRAM_GET_MTU: c_int = 41;
const BIO_CTRL_DGRAM_SET_MTU: c_int = 42;
const BIO_CTRL_DGRAM_MTU_EXCEEDED: c_int = 43;
const BIO_CTRL_DGRAM_SET_NEXT_TIMEOUT: c_int = 45;
const BIO_CTRL_DGRAM_GET_FALLBACK_MTU: c_int = 47;
const BIO_CTRL_DGRAM_GET_MTU_OVERHEAD: c_int = 49;
const BIO_CTRL_DGRAM_SET_PEEK_MODE: c_int = 71;
const BIO_CTRL_DGRAM_GET_EFFECTIVE_CAPS: c_int = 85;
const BIO_CTRL_DGRAM_GET_CAPS: c_int = 86;
const BIO_CTRL_GET_RPOLL_DESCRIPTOR: c_int = 91;
const BIO_CTRL_GET_WPOLL_DESCRIPTOR: c_int = 92;

const BIO_DGRAM_CAP_HANDLES_DST_ADDR: c_long = 1 << 1;
const BIO_DGRAM_CAP_PROVIDES_SRC_ADDR: c_long = 1 << 2;
const BIO_POLL_DESCRIPTOR_TYPE_SOCK_FD: u32 = 1;
const BIO_MTU_OVERHEAD: c_long = 48;

#[cfg(dtls_batch)]
use openssl_sys::{BIO_MSG, BIO_meth_set_recvmmsg, BIO_meth_set_sendmmsg};

#[cfg(dtls_batch)]
unsafe extern "C" {
    fn BIO_ADDR_rawmake(
        ap: *mut openssl_sys::BIO_ADDR,
        family: c_int,
        where_: *const c_void,
        wherelen: usize,
        port: u16,
    ) -> c_int;
    fn BIO_ADDR_family(ap: *const openssl_sys::BIO_ADDR) -> c_int;
    fn BIO_ADDR_rawaddress(
        ap: *const openssl_sys::BIO_ADDR,
        p: *mut c_void,
        l: *mut usize,
    ) -> c_int;
    fn BIO_ADDR_rawport(ap: *const openssl_sys::BIO_ADDR) -> u16;
    fn BIO_ADDR_clear(ap: *mut openssl_sys::BIO_ADDR);
}

pub(super) struct OwnedBioMethod(*mut openssl_sys::BIO_METHOD);

// Moved with the DTLS task. The method is not shared between tasks.
unsafe impl Send for OwnedBioMethod {}

impl Drop for OwnedBioMethod {
    fn drop(&mut self) {
        unsafe { BIO_meth_free(self.0) };
    }
}

#[repr(C)]
struct BioPollDescriptor {
    type_: u32,
    value: BioPollValue,
}

#[repr(C)]
union BioPollValue {
    fd: c_int,
    _custom: *mut c_void,
}

pub(super) struct DtlsBio {
    pub(super) ssl: ManuallyDrop<Ssl>,
    pub(super) method: ManuallyDrop<OwnedBioMethod>,
}

impl Drop for DtlsBio {
    fn drop(&mut self) {
        // The SSL object owns the BIO, and the BIO destructor frees `BatchIo`.
        // The method has to outlive that.
        unsafe {
            ManuallyDrop::drop(&mut self.ssl);
            ManuallyDrop::drop(&mut self.method);
        }
    }
}

impl DtlsBio {
    pub(super) fn new(ssl: Ssl, socket: tokio::net::UdpSocket) -> Result<Self, ErrorStack> {
        let method = new_method()?;
        let bio = unsafe { BIO_new(method.0) };
        if bio.is_null() {
            return Err(ErrorStack::get());
        }
        let state = Box::new(BatchIo::new(socket));
        unsafe {
            BIO_set_data(bio, Box::into_raw(state).cast());
            BIO_set_init(bio, 1);
            SSL_set_bio(ssl.as_ptr(), bio, bio);
        }
        Ok(DtlsBio {
            ssl: ManuallyDrop::new(ssl),
            method: ManuallyDrop::new(method),
        })
    }

    pub(super) fn io(&self) -> &BatchIo {
        unsafe { &*bio_state(openssl_sys::SSL_get_rbio(self.ssl.as_ptr())) }
    }

    pub(super) fn io_mut(&mut self) -> &mut BatchIo {
        unsafe { &mut *bio_state(openssl_sys::SSL_get_rbio(self.ssl.as_ptr())) }
    }
}

fn new_method() -> Result<OwnedBioMethod, ErrorStack> {
    unsafe {
        let ptr = BIO_meth_new(BIO_TYPE_DGRAM, c"vey-dtls".as_ptr());
        if ptr.is_null() {
            return Err(ErrorStack::get());
        }
        let method = OwnedBioMethod(ptr);
        cvt(BIO_meth_set_write(ptr, Some(bwrite)))?;
        cvt(BIO_meth_set_read(ptr, Some(bread)))?;
        cvt(BIO_meth_set_puts(ptr, Some(bputs)))?;
        cvt(BIO_meth_set_ctrl(ptr, Some(ctrl)))?;
        cvt(BIO_meth_set_create(ptr, Some(bcreate)))?;
        cvt(BIO_meth_set_destroy(ptr, Some(bdestroy)))?;
        #[cfg(dtls_batch)]
        {
            cvt(BIO_meth_set_sendmmsg(ptr, Some(bsendmmsg)))?;
            cvt(BIO_meth_set_recvmmsg(ptr, Some(brecvmmsg)))?;
        }
        Ok(method)
    }
}

fn cvt(rc: c_int) -> Result<(), ErrorStack> {
    if rc == 1 {
        Ok(())
    } else {
        Err(ErrorStack::get())
    }
}

unsafe fn bio_state(bio: *mut BIO) -> *mut BatchIo {
    unsafe { BIO_get_data(bio).cast() }
}

unsafe extern "C" fn bcreate(bio: *mut BIO) -> c_int {
    unsafe {
        BIO_set_init(bio, 0);
        BIO_set_data(bio, ptr::null_mut());
    }
    1
}

unsafe extern "C" fn bdestroy(bio: *mut BIO) -> c_int {
    unsafe {
        let data = BIO_get_data(bio);
        if !data.is_null() {
            drop(Box::<BatchIo>::from_raw(data.cast()));
            BIO_set_data(bio, ptr::null_mut());
        }
    }
    1
}

unsafe extern "C" fn bwrite(bio: *mut BIO, buf: *const c_char, len: c_int) -> c_int {
    catch_bio(-1, || unsafe {
        BIO_clear_retry_flags(bio);
        if buf.is_null() || len < 0 {
            return -1;
        }
        if len == 0 {
            return 0;
        }
        let data = slice::from_raw_parts(buf.cast::<u8>(), len as usize);
        let mut slots = [OutSlot { data, peer: None }];
        match drive(bio, false, |io, cx| io.poll_send(cx, &mut slots, false)) {
            // `poll_send` counts datagrams. OpenSSL counts bytes, and one
            // datagram write is all-or-nothing.
            Drive::Ready(n) if n >= 1 => len,
            Drive::Ready(_) => {
                mark_retry(bio, false);
                -1
            }
            Drive::PendingRead => {
                mark_retry(bio, true);
                -1
            }
            Drive::PendingWrite => {
                mark_retry(bio, false);
                -1
            }
            Drive::Failed => -1,
        }
    })
}

unsafe extern "C" fn bread(bio: *mut BIO, buf: *mut c_char, len: c_int) -> c_int {
    catch_bio(-1, || unsafe {
        BIO_clear_retry_flags(bio);
        if buf.is_null() || len <= 0 {
            return -1;
        }
        let bytes = slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize);
        let mut slots = [InSlot {
            buf: bytes,
            len: 0,
            peer: None,
        }];
        match drive(bio, true, |io, cx| io.poll_recv(cx, &mut slots, false)) {
            Drive::Ready(0) => 0,
            Drive::Ready(_) => slots[0].len as c_int,
            Drive::PendingRead => {
                mark_retry(bio, true);
                -1
            }
            Drive::PendingWrite => {
                mark_retry(bio, false);
                -1
            }
            Drive::Failed => -1,
        }
    })
}

unsafe extern "C" fn bputs(bio: *mut BIO, s: *const c_char) -> c_int {
    if s.is_null() {
        return -1;
    }
    let len = unsafe { libc::strlen(s) };
    if len > c_int::MAX as usize {
        return -1;
    }
    unsafe { bwrite(bio, s, len as c_int) }
}

unsafe extern "C" fn ctrl(bio: *mut BIO, cmd: c_int, num: c_long, ptr: *mut c_void) -> c_long {
    catch_bio(0, || unsafe {
        let io = &mut *bio_state(bio);
        match cmd {
            BIO_CTRL_FLUSH => 1,
            BIO_CTRL_EOF | BIO_CTRL_PENDING | BIO_CTRL_WPENDING | BIO_CTRL_DGRAM_MTU_EXCEEDED => 0,
            BIO_CTRL_DGRAM_QUERY_MTU | BIO_CTRL_DGRAM_GET_MTU => io.mtu() as c_long,
            BIO_CTRL_DGRAM_SET_MTU => {
                if num <= 0 || num > u32::MAX as c_long {
                    return 0;
                }
                io.set_mtu(num as u32);
                num
            }
            BIO_CTRL_DGRAM_GET_FALLBACK_MTU => 1200,
            BIO_CTRL_DGRAM_GET_MTU_OVERHEAD => BIO_MTU_OVERHEAD,
            BIO_CTRL_DGRAM_SET_PEEK_MODE => {
                io.set_peek_mode(num != 0);
                1
            }
            BIO_CTRL_DGRAM_SET_NEXT_TIMEOUT => 1,
            BIO_CTRL_DGRAM_GET_CAPS | BIO_CTRL_DGRAM_GET_EFFECTIVE_CAPS => {
                BIO_DGRAM_CAP_HANDLES_DST_ADDR | BIO_DGRAM_CAP_PROVIDES_SRC_ADDR
            }
            BIO_CTRL_GET_RPOLL_DESCRIPTOR | BIO_CTRL_GET_WPOLL_DESCRIPTOR => {
                write_poll_descriptor(io, ptr)
            }
            _ => 0,
        }
    })
}

#[cfg(unix)]
unsafe fn write_poll_descriptor(io: &BatchIo, ptr: *mut c_void) -> c_long {
    if ptr.is_null() {
        return 0;
    }
    let desc = unsafe { &mut *ptr.cast::<BioPollDescriptor>() };
    desc.type_ = BIO_POLL_DESCRIPTOR_TYPE_SOCK_FD;
    desc.value.fd = io.as_raw_fd();
    1
}

#[cfg(not(unix))]
unsafe fn write_poll_descriptor(_io: &BatchIo, _ptr: *mut c_void) -> c_long {
    0
}

#[cfg(dtls_batch)]
unsafe extern "C" fn bsendmmsg(
    bio: *mut BIO,
    msg: *mut BIO_MSG,
    stride: usize,
    num_msg: usize,
    _flags: u64,
    msgs_processed: *mut usize,
) -> c_int {
    catch_bio(0, || batch_send(bio, msg, stride, num_msg, msgs_processed))
}

#[cfg(dtls_batch)]
unsafe extern "C" fn brecvmmsg(
    bio: *mut BIO,
    msg: *mut BIO_MSG,
    stride: usize,
    num_msg: usize,
    _flags: u64,
    msgs_processed: *mut usize,
) -> c_int {
    catch_bio(0, || batch_recv(bio, msg, stride, num_msg, msgs_processed))
}

#[cfg(dtls_batch)]
fn batch_send(
    bio: *mut BIO,
    msg: *mut BIO_MSG,
    stride: usize,
    num_msg: usize,
    msgs_processed: *mut usize,
) -> c_int {
    unsafe { BIO_clear_retry_flags(bio) };
    if msgs_processed.is_null() || stride < size_of::<BIO_MSG>() {
        return 0;
    }
    unsafe { *msgs_processed = 0 };
    if num_msg == 0 {
        return 1;
    }
    let count = num_msg.min(DTLS_BIO_MAX_MSGS);
    let mut payloads = Vec::with_capacity(count);
    let mut peers = Vec::with_capacity(count);
    for index in 0..count {
        let message = unsafe { &*msg_at(msg, stride, index) };
        if message.data.is_null() && message.data_len > 0 {
            return 0;
        }
        let data = unsafe { slice::from_raw_parts(message.data.cast::<u8>(), message.data_len) };
        let peer = addr_from_bio(message.peer);
        payloads.push(data);
        peers.push(peer);
        if !message.local.is_null() {
            unsafe { BIO_ADDR_clear(message.local) };
        }
    }
    let lens: Vec<usize> = payloads.iter().map(|data| data.len()).collect();
    let mut slots: Vec<OutSlot<'_>> = payloads
        .iter()
        .zip(peers.iter().copied())
        .map(|(data, peer)| OutSlot { data, peer })
        .collect();
    let sent = match drive(bio, false, |io, cx| io.poll_send(cx, &mut slots, true)) {
        Drive::Ready(n) => n,
        Drive::PendingRead => {
            mark_batch_retry(bio, true);
            return 0;
        }
        Drive::PendingWrite => {
            mark_batch_retry(bio, false);
            return 0;
        }
        Drive::Failed => return 0,
    };
    drop(slots);
    drop(payloads);
    for (index, len) in lens.into_iter().enumerate().take(sent) {
        let message = unsafe { &mut *msg_at(msg, stride, index) };
        message.data_len = len;
        message.flags = 0;
    }
    unsafe { *msgs_processed = sent };
    1
}

#[cfg(dtls_batch)]
fn batch_recv(
    bio: *mut BIO,
    msg: *mut BIO_MSG,
    stride: usize,
    num_msg: usize,
    msgs_processed: *mut usize,
) -> c_int {
    unsafe { BIO_clear_retry_flags(bio) };
    if msgs_processed.is_null() || stride < size_of::<BIO_MSG>() {
        return 0;
    }
    unsafe { *msgs_processed = 0 };
    if num_msg == 0 {
        return 1;
    }
    let count = num_msg.min(DTLS_BIO_MAX_MSGS);
    let mut bufs = Vec::with_capacity(count);
    for index in 0..count {
        let message = unsafe { &mut *msg_at(msg, stride, index) };
        if message.data.is_null() || message.data_len == 0 {
            return 0;
        }
        let buf = unsafe { slice::from_raw_parts_mut(message.data.cast::<u8>(), message.data_len) };
        bufs.push(buf);
        if !message.local.is_null() {
            unsafe { BIO_ADDR_clear(message.local) };
        }
    }
    let mut slots: Vec<InSlot<'_>> = bufs
        .iter_mut()
        .map(|buf| InSlot {
            buf,
            len: 0,
            peer: None,
        })
        .collect();
    let got = match drive(bio, true, |io, cx| io.poll_recv(cx, &mut slots, true)) {
        Drive::Ready(n) => n,
        Drive::PendingRead => {
            mark_batch_retry(bio, true);
            return 0;
        }
        Drive::PendingWrite => {
            mark_batch_retry(bio, false);
            return 0;
        }
        Drive::Failed => return 0,
    };
    let meta: Vec<(usize, Option<SocketAddr>)> = slots
        .iter()
        .take(got)
        .map(|slot| (slot.len, slot.peer))
        .collect();
    drop(slots);
    drop(bufs);
    for (index, (len, peer)) in meta.into_iter().enumerate() {
        let message = unsafe { &mut *msg_at(msg, stride, index) };
        message.data_len = len;
        message.flags = 0;
        if !message.peer.is_null()
            && let Some(peer) = peer
        {
            addr_to_bio(peer, message.peer);
        }
    }
    unsafe { *msgs_processed = got };
    1
}

#[cfg(dtls_batch)]
unsafe fn msg_at(base: *mut BIO_MSG, stride: usize, index: usize) -> *mut BIO_MSG {
    unsafe { base.cast::<u8>().add(index * stride).cast() }
}

#[cfg(dtls_batch)]
fn addr_from_bio(addr: *mut openssl_sys::BIO_ADDR) -> Option<SocketAddr> {
    if addr.is_null() {
        return None;
    }
    unsafe {
        let family = BIO_ADDR_family(addr);
        // `BIO_ADDR_rawport` returns the port in network byte order.
        let port = u16::from_be(BIO_ADDR_rawport(addr));
        if family == libc::AF_INET {
            let mut raw = [0u8; 4];
            let mut len = raw.len();
            if BIO_ADDR_rawaddress(addr, raw.as_mut_ptr().cast(), &mut len) != 1 {
                return None;
            }
            Some(SocketAddr::from((raw, port)))
        } else if family == libc::AF_INET6 {
            let mut raw = [0u8; 16];
            let mut len = raw.len();
            if BIO_ADDR_rawaddress(addr, raw.as_mut_ptr().cast(), &mut len) != 1 {
                return None;
            }
            Some(SocketAddr::from((raw, port)))
        } else {
            None
        }
    }
}

#[cfg(dtls_batch)]
fn addr_to_bio(addr: SocketAddr, out: *mut openssl_sys::BIO_ADDR) {
    let ok = unsafe {
        match addr {
            SocketAddr::V4(v4) => {
                let ip = v4.ip().octets();
                BIO_ADDR_rawmake(
                    out,
                    libc::AF_INET,
                    ip.as_ptr().cast(),
                    ip.len(),
                    v4.port().to_be(),
                )
            }
            SocketAddr::V6(v6) => {
                let ip = v6.ip().octets();
                BIO_ADDR_rawmake(
                    out,
                    libc::AF_INET6,
                    ip.as_ptr().cast(),
                    ip.len(),
                    v6.port().to_be(),
                )
            }
        }
    };
    if ok != 1 {
        unsafe { BIO_ADDR_clear(out) };
    }
}

enum Drive {
    Ready(usize),
    PendingRead,
    PendingWrite,
    Failed,
}

fn drive(
    bio: *mut BIO,
    read: bool,
    op: impl FnOnce(&mut BatchIo, &mut Context<'_>) -> std::task::Poll<io::Result<usize>>,
) -> Drive {
    let waker = {
        let io = unsafe { &*bio_state(bio) };
        match io.copy_waker() {
            Some(waker) => waker,
            None => return Drive::Failed,
        }
    };
    let io = unsafe { &mut *bio_state(bio) };
    let mut cx = Context::from_waker(&waker);
    match op(io, &mut cx) {
        std::task::Poll::Ready(Ok(n)) => Drive::Ready(n),
        std::task::Poll::Ready(Err(_)) => Drive::Failed,
        std::task::Poll::Pending if read => Drive::PendingRead,
        std::task::Poll::Pending => Drive::PendingWrite,
    }
}

fn mark_retry(bio: *mut BIO, read: bool) {
    unsafe {
        if read {
            BIO_set_retry_read(bio);
        } else {
            BIO_set_retry_write(bio);
        }
    }
}

#[cfg(dtls_batch)]
fn mark_batch_retry(bio: *mut BIO, read: bool) {
    // `BIO_sendmmsg` / `BIO_recvmmsg` callers use `BIO_err_is_non_fatal`.
    // `ERR_LIB_SYS` would make OpenSSL 3.5 `SSL_get_error` return
    // `SSL_ERROR_SYSCALL` before it looks at the retry flag, so the queued
    // reason is `BIO_R_NON_FATAL` instead.
    const ERR_LIB_BIO: c_int = 32;
    const BIO_R_NON_FATAL: c_int = 112;
    unsafe {
        openssl_sys::ERR_new();
        openssl_sys::ERR_set_debug(c"vey-dtls".as_ptr(), 0, c"dtls".as_ptr());
        openssl_sys::ERR_set_error(ERR_LIB_BIO, BIO_R_NON_FATAL, ptr::null());
    }
    mark_retry(bio, read);
}

fn catch_bio<R: Copy>(fallback: R, f: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => fallback,
    }
}

#[cfg(all(test, dtls_batch))]
mod tests {
    use std::future::poll_fn;
    use std::ptr;
    use std::task::Poll;

    use openssl_sys::{
        BIO, BIO_MSG, BIO_free_all, BIO_new, BIO_recvmmsg, BIO_sendmmsg, BIO_set_data, BIO_set_init,
    };
    use tokio::net::UdpSocket;

    use super::super::udp::BatchIo;
    use super::{OwnedBioMethod, bio_state, new_method};

    struct LiveBio {
        bio: usize,
        method: OwnedBioMethod,
    }

    impl Drop for LiveBio {
        fn drop(&mut self) {
            let _keep_method = &self.method;
            unsafe { BIO_free_all(self.bio as *mut BIO) };
        }
    }

    impl LiveBio {
        fn new(socket: UdpSocket) -> Self {
            let method = new_method().unwrap();
            let bio = unsafe { BIO_new(method.0) };
            assert!(!bio.is_null());
            unsafe {
                BIO_set_data(bio, Box::into_raw(Box::new(BatchIo::new(socket))).cast());
                BIO_set_init(bio, 1);
            }
            LiveBio {
                bio: bio as usize,
                method,
            }
        }

        fn bio(&self) -> *mut BIO {
            self.bio as *mut BIO
        }
    }

    #[tokio::test]
    async fn sendmmsg_and_recvmmsg_move_three_datagrams() {
        let left = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let right = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        left.connect(right.local_addr().unwrap()).await.unwrap();
        right.connect(left.local_addr().unwrap()).await.unwrap();
        let sender = LiveBio::new(left);
        let receiver = LiveBio::new(right);

        let mut payloads = [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()];
        let mut msgs: Vec<BIO_MSG> = payloads
            .iter_mut()
            .map(|payload| BIO_MSG {
                data: payload.as_mut_ptr().cast(),
                data_len: payload.len(),
                peer: ptr::null_mut(),
                local: ptr::null_mut(),
                flags: 0,
            })
            .collect();
        let sent = poll_fn(|cx| {
            unsafe { (*bio_state(sender.bio())).set_waker(cx.waker()) };
            let mut processed = 0;
            let rc = unsafe {
                BIO_sendmmsg(
                    sender.bio(),
                    msgs.as_mut_ptr(),
                    size_of::<BIO_MSG>(),
                    msgs.len(),
                    0,
                    &mut processed,
                )
            };
            if rc == 1 && processed == 3 {
                return Poll::Ready(processed);
            }
            if unsafe { (*bio_state(sender.bio())).would_block() } {
                return Poll::Pending;
            }
            panic!("BIO_sendmmsg rc={rc} processed={processed}");
        })
        .await;
        assert_eq!(sent, 3);
        let stats = unsafe { (*bio_state(sender.bio())).stats() };
        assert_eq!(stats.sendmmsg_calls, 1);
        assert_eq!(stats.sendmmsg_max_msgs, 3);
        assert_eq!(stats.write_calls, 0);

        let mut bufs = [vec![0u8; 8], vec![0u8; 8], vec![0u8; 8]];
        let mut incoming: Vec<BIO_MSG> = bufs
            .iter_mut()
            .map(|buf| BIO_MSG {
                data: buf.as_mut_ptr().cast(),
                data_len: buf.len(),
                peer: ptr::null_mut(),
                local: ptr::null_mut(),
                flags: 0,
            })
            .collect();
        let got = poll_fn(|cx| {
            unsafe { (*bio_state(receiver.bio())).set_waker(cx.waker()) };
            let mut processed = 0;
            let rc = unsafe {
                BIO_recvmmsg(
                    receiver.bio(),
                    incoming.as_mut_ptr(),
                    size_of::<BIO_MSG>(),
                    incoming.len(),
                    0,
                    &mut processed,
                )
            };
            if rc == 1 && processed == 3 {
                return Poll::Ready(processed);
            }
            if unsafe { (*bio_state(receiver.bio())).would_block() } {
                return Poll::Pending;
            }
            panic!("BIO_recvmmsg rc={rc} processed={processed}");
        })
        .await;
        assert_eq!(got, 3);
        assert_eq!(&bufs[0][..incoming[0].data_len], b"one");
        assert_eq!(&bufs[1][..incoming[1].data_len], b"two");
        assert_eq!(&bufs[2][..incoming[2].data_len], b"three");
        let stats = unsafe { (*bio_state(receiver.bio())).stats() };
        assert_eq!(stats.recvmmsg_calls, 1);
        assert_eq!(stats.recvmmsg_max_msgs, 3);
        assert_eq!(stats.read_calls, 0);
    }
}
