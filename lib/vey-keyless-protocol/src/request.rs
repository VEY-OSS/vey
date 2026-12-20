/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::IpAddr;

use bytes::BufMut;
use tokio::io::AsyncRead;

use vey_codec::tlv::{T1L2BVParse, TlvParse};

use crate::frame::{KeylessFrameError, read_frame};
use crate::{
    ITEM_HEADER_LENGTH, KeylessEncodeError, KeylessOpCode, KeylessRequestDecodeError,
    MESSAGE_HEADER_LENGTH, MESSAGE_PADDED_LENGTH, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR,
    TAG_CLIENT_IP, TAG_DIGEST, TAG_OPCODE, TAG_PADDING, TAG_PAYLOAD, TAG_SERVER_IP, TAG_SKI,
    TAG_SNI,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeylessRequestBuilder {
    opcode: KeylessOpCode,
    cert_digest: Option<Vec<u8>>,
    sni: Option<String>,
    client_ip: Option<IpAddr>,
    cert_ski: Option<Vec<u8>>,
    server_ip: Option<IpAddr>,
    padding: bool,
}

impl KeylessRequestBuilder {
    pub fn new(opcode: KeylessOpCode) -> Self {
        KeylessRequestBuilder {
            opcode,
            cert_digest: None,
            sni: None,
            client_ip: None,
            cert_ski: None,
            server_ip: None,
            padding: true,
        }
    }

    pub fn with_ski(ski: &[u8], opcode: KeylessOpCode) -> Self {
        let mut builder = Self::new(opcode);
        builder.cert_ski = Some(ski.to_vec());
        builder
    }

    pub fn set_cert_digest(&mut self, digest: &[u8]) -> &mut Self {
        self.cert_digest = Some(digest.to_vec());
        self
    }

    pub fn set_sni(&mut self, sni: impl Into<String>) -> &mut Self {
        self.sni = Some(sni.into());
        self
    }

    pub fn set_client_ip(&mut self, ip: IpAddr) -> &mut Self {
        self.client_ip = Some(ip);
        self
    }

    pub fn set_ski(&mut self, ski: &[u8]) -> &mut Self {
        self.cert_ski = Some(ski.to_vec());
        self
    }

    pub fn set_server_ip(&mut self, ip: IpAddr) -> &mut Self {
        self.server_ip = Some(ip);
        self
    }

    pub fn set_padding(&mut self, enable: bool) -> &mut Self {
        self.padding = enable;
        self
    }

    pub fn build(&self, payload: &[u8]) -> Result<KeylessRequest, KeylessEncodeError> {
        let mut buf = Vec::with_capacity(MESSAGE_PADDED_LENGTH + 2);
        // Header: version (2B), length placeholder (2B), id placeholder (4B)
        buf.extend_from_slice(&[
            PROTOCOL_VERSION_MAJOR,
            PROTOCOL_VERSION_MINOR,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ]);

        if let Some(digest) = &self.cert_digest {
            let len = u16::try_from(digest.len())
                .map_err(|_| KeylessEncodeError::CertDigestTooLong(digest.len()))?;
            push_tlv(&mut buf, TAG_DIGEST, len, digest);
        }

        if let Some(sni) = &self.sni {
            let bytes = sni.as_bytes();
            let len = u16::try_from(bytes.len())
                .map_err(|_| KeylessEncodeError::SniTooLong(bytes.len()))?;
            push_tlv(&mut buf, TAG_SNI, len, bytes);
        }

        if let Some(ip) = self.client_ip {
            push_ip_tlv(&mut buf, TAG_CLIENT_IP, ip);
        }

        if let Some(ski) = &self.cert_ski {
            let len =
                u16::try_from(ski.len()).map_err(|_| KeylessEncodeError::SkiTooLong(ski.len()))?;
            push_tlv(&mut buf, TAG_SKI, len, ski);
        }

        if let Some(ip) = self.server_ip {
            push_ip_tlv(&mut buf, TAG_SERVER_IP, ip);
        }

        // OpCode
        buf.put_slice(&[TAG_OPCODE, 0x00, 0x01, self.opcode.as_u8()]);

        // Payload
        let payload_len = u16::try_from(payload.len())
            .map_err(|_| KeylessEncodeError::PayloadTooLong(payload.len()))?;
        push_tlv(&mut buf, TAG_PAYLOAD, payload_len, payload);

        if self.padding {
            match MESSAGE_PADDED_LENGTH.checked_sub(buf.len()) {
                Some(0) | None => {}
                Some(1..=ITEM_HEADER_LENGTH) => buf.put_slice(&[TAG_PADDING, 0x00, 0x00]),
                Some(n) => {
                    let left = (n - ITEM_HEADER_LENGTH) as u16;
                    buf.push(TAG_PADDING);
                    buf.put_slice(&left.to_be_bytes());
                    buf.resize(MESSAGE_PADDED_LENGTH, 0);
                }
            }
        }

        let body_len = buf.len() - MESSAGE_HEADER_LENGTH;
        let body_len =
            u16::try_from(body_len).map_err(|_| KeylessEncodeError::MessageTooLong(body_len))?;
        buf[2..4].copy_from_slice(&body_len.to_be_bytes());

        Ok(KeylessRequest { buf, id: 0 })
    }
}

fn push_tlv(buf: &mut Vec<u8>, tag: u8, len: u16, value: &[u8]) {
    buf.push(tag);
    buf.put_slice(&len.to_be_bytes());
    buf.put_slice(value);
}

fn push_ip_tlv(buf: &mut Vec<u8>, tag: u8, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => push_tlv(buf, tag, 4, &v4.octets()),
        IpAddr::V6(v6) => push_tlv(buf, tag, 16, &v6.octets()),
    }
}

/// Wire-encoded Cloudflare Keyless request ready to be sent by a client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeylessRequest {
    buf: Vec<u8>,
    id: u32,
}

impl KeylessRequest {
    pub fn ping(payload: &[u8]) -> Result<Self, KeylessEncodeError> {
        let mut builder = KeylessRequestBuilder::new(KeylessOpCode::Ping);
        builder.set_padding(false);
        builder.build(payload)
    }

    pub fn set_id(&mut self, id: u32) {
        self.buf[4..8].copy_from_slice(&id.to_be_bytes());
        self.id = id;
    }

    #[inline]
    pub fn id(&self) -> u32 {
        self.id
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.as_slice()
    }

    #[inline]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// Decoded Cloudflare Keyless request frame received by a server.
///
/// Only the fields used by the server (`id`, `opcode`, `ski`, and `payload`)
/// are retained; auxiliary routing/padding TLVs (`TAG_DIGEST`, `TAG_SNI`,
/// `TAG_CLIENT_IP`, `TAG_SERVER_IP`, `TAG_PADDING`) are ignored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeylessRequestFrame {
    pub id: u32,
    pub opcode: u8,
    pub ski: Vec<u8>,
    pub payload: Vec<u8>,
}

struct KeylessRequestTlvParser {
    opcode: Option<u8>,
    ski: Option<Vec<u8>>,
    payload: Option<Vec<u8>>,
}

impl T1L2BVParse<'_> for KeylessRequestTlvParser {
    type Error = KeylessRequestDecodeError;

    fn no_enough_data() -> Self::Error {
        KeylessRequestDecodeError::CorruptedMessage
    }

    fn parse_value(&mut self, tag: u8, v: &[u8]) -> Result<(), Self::Error> {
        match tag {
            TAG_DIGEST => {}
            TAG_SKI => {
                if self.ski.is_some() {
                    return Err(KeylessRequestDecodeError::CorruptedMessage);
                }
                self.ski = Some(v.to_vec());
            }
            TAG_OPCODE => {
                if self.opcode.is_some() {
                    return Err(KeylessRequestDecodeError::CorruptedMessage);
                }
                if v.len() != 1 {
                    return Err(KeylessRequestDecodeError::InvalidItemLength(tag));
                }
                self.opcode = Some(v[0]);
            }
            TAG_PAYLOAD => {
                if self.payload.is_some() {
                    return Err(KeylessRequestDecodeError::CorruptedMessage);
                }
                self.payload = Some(v.to_vec());
            }
            TAG_PADDING => {}
            _ => {}
        }
        Ok(())
    }
}

impl KeylessRequestFrame {
    /// Read and decode one request frame from `reader`.
    ///
    /// This method is not cancellation-safe: dropping the returned future mid-read
    /// leaves `reader` at a partial frame boundary and the connection must be closed.
    pub async fn read<R>(
        reader: &mut R,
        buf: &mut Vec<u8>,
    ) -> Result<Self, KeylessRequestDecodeError>
    where
        R: AsyncRead + Unpin,
    {
        let id = read_frame(reader, buf).await.map_err(|e| match e {
            KeylessFrameError::Closed => KeylessRequestDecodeError::Closed,
            KeylessFrameError::InvalidMessageLength => {
                KeylessRequestDecodeError::InvalidMessageLength
            }
            KeylessFrameError::UnexpectedVersion(major, minor) => {
                KeylessRequestDecodeError::UnexpectedVersion(major, minor)
            }
            KeylessFrameError::ReadFailed(err) => KeylessRequestDecodeError::ReadFailed(err),
        })?;

        let mut parser = KeylessRequestTlvParser {
            opcode: None,
            ski: None,
            payload: None,
        };
        parser.parse_tlv(buf)?;
        let Some(opcode) = parser.opcode else {
            return Err(KeylessRequestDecodeError::CorruptedMessage);
        };
        Ok(KeylessRequestFrame {
            id,
            opcode,
            ski: parser.ski.unwrap_or_default(),
            payload: parser.payload.unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use vey_codec::tlv::{T1L2BVParse, TlvParse};

    use super::*;

    #[derive(Default)]
    struct DecodedItems {
        items: Vec<(u8, Vec<u8>)>,
    }

    impl<'a> T1L2BVParse<'a> for DecodedItems {
        type Error = ();

        fn no_enough_data() -> Self::Error {}

        fn parse_value(&mut self, tag: u8, buf: &'a [u8]) -> Result<(), Self::Error> {
            self.items.push((tag, buf.to_vec()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn build_padded_request_and_roundtrip_decode() {
        let ski = [0xAA; 20];
        let payload = [0xBB; 32];
        let builder = KeylessRequestBuilder::with_ski(&ski, KeylessOpCode::EcdsaSignSha256);
        let mut req = builder.build(&payload).unwrap();
        assert_eq!(req.id(), 0);
        assert_eq!(req.as_bytes().len(), MESSAGE_PADDED_LENGTH);

        req.set_id(0x01020304);
        assert_eq!(req.id(), 0x01020304);

        let bytes = req.as_bytes();
        assert_eq!(&bytes[0..2], &[0x01, 0x00]);
        assert_eq!(
            u16::from_be_bytes([bytes[2], bytes[3]]) as usize,
            bytes.len() - MESSAGE_HEADER_LENGTH
        );
        assert_eq!(&bytes[4..8], &[0x01, 0x02, 0x03, 0x04]);

        let mut cursor = bytes;
        let mut buf = Vec::new();
        let frame = KeylessRequestFrame::read(&mut cursor, &mut buf)
            .await
            .unwrap();
        assert_eq!(frame.id, 0x01020304);
        assert_eq!(frame.opcode, KeylessOpCode::EcdsaSignSha256.as_u8());
        assert_eq!(frame.ski, ski);
        assert_eq!(frame.payload, payload);
    }

    #[test]
    fn build_with_all_optional_fields_unpadded() {
        let mut builder = KeylessRequestBuilder::new(KeylessOpCode::RsaSignSha256);
        builder
            .set_cert_digest(&[0x11; 32])
            .set_sni("example.com")
            .set_client_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
            .set_ski(&[0x22; 20])
            .set_server_ip(IpAddr::V6(Ipv6Addr::LOCALHOST))
            .set_padding(false);

        let req = builder.build(&[0x33; 32]).unwrap();
        let bytes = req.as_bytes();
        assert!(bytes.len() < MESSAGE_PADDED_LENGTH);

        let mut decoded = DecodedItems::default();
        decoded.parse_tlv(&bytes[MESSAGE_HEADER_LENGTH..]).unwrap();
        assert_eq!(decoded.items.len(), 7);
        assert_eq!(decoded.items[0], (TAG_DIGEST, vec![0x11; 32]));
        assert_eq!(decoded.items[1], (TAG_SNI, b"example.com".to_vec()));
        assert_eq!(decoded.items[2], (TAG_CLIENT_IP, vec![192, 0, 2, 1]));
        assert_eq!(decoded.items[3], (TAG_SKI, vec![0x22; 20]));
        assert_eq!(
            decoded.items[4],
            (TAG_SERVER_IP, Ipv6Addr::LOCALHOST.octets().to_vec())
        );
        assert_eq!(
            decoded.items[5],
            (TAG_OPCODE, vec![KeylessOpCode::RsaSignSha256.as_u8()])
        );
        assert_eq!(decoded.items[6], (TAG_PAYLOAD, vec![0x33; 32]));
    }

    #[test]
    fn padding_edge_cases() {
        let builder = KeylessRequestBuilder::new(KeylessOpCode::Ed25519Sign);
        // Header (8) + OpCode TLV (4) + Payload TLV header (3) = 15 bytes overhead.
        // Remaining 1024 - 15 = 1009 bytes.
        let exact = builder.build(&vec![0x55; 1009]).unwrap();
        assert_eq!(exact.as_bytes().len(), MESSAGE_PADDED_LENGTH);

        // 1..=3 bytes remaining -> emits 3-byte zero-length padding TLV.
        for remaining in 1..=ITEM_HEADER_LENGTH {
            let payload_len = MESSAGE_PADDED_LENGTH - 15 - remaining;
            let req = builder.build(&vec![0x55; payload_len]).unwrap();
            assert_eq!(
                req.as_bytes().len(),
                MESSAGE_PADDED_LENGTH - remaining + ITEM_HEADER_LENGTH
            );
            assert!(req.as_bytes().ends_with(&[TAG_PADDING, 0x00, 0x00]));
        }

        // Larger than 1024 -> no padding added.
        let large = builder.build(&vec![0x55; 2000]).unwrap();
        assert_eq!(large.as_bytes().len(), 15 + 2000);
    }

    #[tokio::test]
    async fn ping_request_roundtrip() {
        let mut req = KeylessRequest::ping(b"hello").unwrap();
        req.set_id(77);
        let mut cursor = req.as_bytes();
        let mut buf = Vec::new();
        let frame = KeylessRequestFrame::read(&mut cursor, &mut buf)
            .await
            .unwrap();
        assert_eq!(frame.id, 77);
        assert_eq!(frame.opcode, KeylessOpCode::Ping.as_u8());
        assert!(frame.ski.is_empty());
        assert_eq!(frame.payload, b"hello");
    }

    #[test]
    fn rejects_oversized_inputs() {
        let builder = KeylessRequestBuilder::new(KeylessOpCode::Ed25519Sign);
        assert_eq!(
            builder.build(&vec![0u8; u16::MAX as usize + 1]),
            Err(KeylessEncodeError::PayloadTooLong(u16::MAX as usize + 1))
        );

        let mut builder = KeylessRequestBuilder::with_ski(&[0xAA; 20], KeylessOpCode::Ed25519Sign);
        builder.set_padding(false);
        assert!(matches!(
            builder.build(&vec![0u8; u16::MAX as usize]),
            Err(KeylessEncodeError::MessageTooLong(_))
        ));
    }

    #[tokio::test]
    async fn request_decode_errors() {
        let mut buf = Vec::new();

        let mut empty: &[u8] = &[];
        assert!(matches!(
            KeylessRequestFrame::read(&mut empty, &mut buf).await,
            Err(KeylessRequestDecodeError::Closed)
        ));

        let mut partial: &[u8] = &[0x01, 0x00, 0x00];
        assert!(matches!(
            KeylessRequestFrame::read(&mut partial, &mut buf).await,
            Err(KeylessRequestDecodeError::InvalidMessageLength)
        ));

        let mut bad_ver: &[u8] = &[0x02, 0x00, 0x00, 0x00, 0, 0, 0, 1];
        assert!(matches!(
            KeylessRequestFrame::read(&mut bad_ver, &mut buf).await,
            Err(KeylessRequestDecodeError::UnexpectedVersion(2, 0))
        ));

        let mut bad_op_len: &[u8] = &[
            0x01, 0x00, 0x00, 0x05, 0, 0, 0, 1, TAG_OPCODE, 0x00, 0x02, 0x01, 0x02,
        ];
        assert!(matches!(
            KeylessRequestFrame::read(&mut bad_op_len, &mut buf).await,
            Err(KeylessRequestDecodeError::InvalidItemLength(TAG_OPCODE))
        ));

        let mut missing_op: &[u8] = &[0x01, 0x00, 0x00, 0x03, 0, 0, 0, 1, TAG_PAYLOAD, 0x00, 0x00];
        assert!(matches!(
            KeylessRequestFrame::read(&mut missing_op, &mut buf).await,
            Err(KeylessRequestDecodeError::CorruptedMessage)
        ));

        let mut dup_op: &[u8] = &[
            0x01, 0x00, 0x00, 0x08, 0, 0, 0, 1, TAG_OPCODE, 0x00, 0x01, 0xF1, TAG_OPCODE, 0x00,
            0x01, 0xF1,
        ];
        assert!(matches!(
            KeylessRequestFrame::read(&mut dup_op, &mut buf).await,
            Err(KeylessRequestDecodeError::CorruptedMessage)
        ));
    }
}
