/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use vey_codec::tls::{
    ContentType, HandshakeCoalescer, RawVersion, Record, RecordHeader, RecordParseError,
};

use super::{MaybeProtocol, Protocol, ProtocolInspectError, ProtocolInspectState};

const SSL_HDR_LEN: usize = 5;
const TLS_CLIENT_HELLO_MAX_SIZE: usize = 1 << 14;
const TLS_MAX_RECORD_SIZE: usize = 1 << 14;

/// Wire bytes to collect while a ClientHello may still be incomplete.
/// Matches intercept: 1-byte handshake fragments plus one max TLS record.
pub(super) const TLS_CLIENT_HELLO_INSPECT_BUFFER_SIZE: usize =
    TLS_CLIENT_HELLO_MAX_SIZE * (RecordHeader::SIZE + 1) + TLS_MAX_RECORD_SIZE;

impl ProtocolInspectState {
    pub(crate) fn check_ssl_client_hello(
        &mut self,
        data: &[u8],
    ) -> Result<Option<Protocol>, ProtocolInspectError> {
        let data_len = data.len();

        /*
         * check ssl hdr
         *
         * struct ssl_hdr {
         *     __u8   type;
         *     __be16 legacy_record_version;
         *     __be16 len;
         * } __attribute_packed__;
         */
        if data_len < SSL_HDR_LEN {
            return Err(ProtocolInspectError::NeedMoreData(SSL_HDR_LEN - data_len));
        }

        if data[0] != ContentType::Handshake as u8 {
            self.exclude_current();
            return Ok(None);
        }

        // exclude impossible protocols
        self.exclude_other(MaybeProtocol::Ssh);
        self.exclude_other(MaybeProtocol::Http);
        self.exclude_other(MaybeProtocol::Rtsp);
        self.exclude_other(MaybeProtocol::Mqtt);
        self.exclude_other(MaybeProtocol::Stomp);
        self.exclude_other(MaybeProtocol::Smpp);
        self.exclude_other(MaybeProtocol::Rtmp);
        self.exclude_other(MaybeProtocol::BitTorrent);
        self.exclude_other(MaybeProtocol::Ldap);

        if check_legacy_version(data[1], data[2]).is_err() {
            self.exclude_current();
            return Ok(None);
        }
        if check_fragment_len(data[3], data[4]).is_err() {
            self.exclude_current();
            return Ok(None);
        }

        match parse_client_hello_protocol(data) {
            Ok(Some(protocol)) => Ok(Some(protocol)),
            Ok(None) => {
                self.exclude_current();
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

fn parse_client_hello_protocol(data: &[u8]) -> Result<Option<Protocol>, ProtocolInspectError> {
    let mut coalescer = HandshakeCoalescer::new(1 << 14);
    let mut offset = 0usize;

    loop {
        if offset >= data.len() {
            return Err(ProtocolInspectError::NeedMoreData(RecordHeader::SIZE));
        }

        let record = match Record::parse(&data[offset..]) {
            Ok(record) => record,
            Err(RecordParseError::NeedMoreData(needed)) => {
                return Err(ProtocolInspectError::NeedMoreData(needed));
            }
            Err(_) => return Ok(None),
        };
        let encoded_len = record.encoded_len();
        let fragment = &data[offset + RecordHeader::SIZE..offset + encoded_len];
        offset += encoded_len;

        if coalescer.coalesce_fragment(fragment).is_err() {
            return Ok(None);
        }

        match coalescer.parse_client_hello() {
            Ok(Some(ch)) => {
                if ch.supported_versions().iter().any(is_modern_tls_version) {
                    return Ok(Some(Protocol::TlsModern));
                }
                return Ok(protocol_from_raw_version(ch.legacy_version));
            }
            Ok(None) => {}
            Err(_) => return Ok(None),
        }
    }
}

fn is_modern_tls_version(version: &RawVersion) -> bool {
    matches!(
        (version.major(), version.minor()),
        (0x03, 0x03) | (0x03, 0x04)
    )
}

fn protocol_from_raw_version(version: RawVersion) -> Option<Protocol> {
    match (version.major(), version.minor()) {
        (0x01, 0x01) => Some(Protocol::TlsTlcp),
        (0x02, 0x00) | (0x03, 0x00) => Some(Protocol::SslLegacy),
        (0x03, 0x01) | (0x03, 0x02) => Some(Protocol::TlsLegacy),
        (0x03, 0x03) | (0x03, 0x04) => Some(Protocol::TlsModern),
        _ => None,
    }
}

fn check_legacy_version(byte0: u8, byte1: u8) -> Result<Protocol, ()> {
    match (byte0, byte1) {
        (0x01, 0x01) => Ok(Protocol::TlsTlcp),
        (0x02, 0x00) | (0x03, 0x00) => Ok(Protocol::SslLegacy),
        (0x03, 0x01) | (0x03, 0x02) => Ok(Protocol::TlsLegacy),
        (0x03, 0x03) => Ok(Protocol::TlsModern),
        _ => Err(()),
    }
}

fn check_fragment_len(byte0: u8, byte1: u8) -> Result<usize, ()> {
    let ssl_payload_len = u16::from_be_bytes([byte0, byte1]) as usize;
    if ssl_payload_len == 0 || ssl_payload_len > 1 << 14 {
        // The length MUST NOT exceed 2^14 bytes.
        Err(())
    } else {
        Ok(ssl_payload_len)
    }
}
