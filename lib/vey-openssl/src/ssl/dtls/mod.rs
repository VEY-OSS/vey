/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! DTLS over a datagram transport. A UDP socket is one transport; any
//! [`AsyncDatagram`] can carry the association. The datagram BIO lives in
//! variant-ssl.

mod stream;
mod transport;
mod udp;

pub use openssl::ssl::PollDescriptor;
pub use stream::{DtlsAcceptor, DtlsConnector, DtlsStream};
pub use transport::{AsyncDatagram, RecvBatch};

/// How many times OpenSSL entered the batch BIO, and the largest batch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DtlsBatchStats {
    pub sendmmsg_calls: u64,
    pub sendmmsg_max_msgs: usize,
    pub recvmmsg_calls: u64,
    pub recvmmsg_max_msgs: usize,
    pub write_calls: u64,
    pub read_calls: u64,
}
