/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use tokio::io::AsyncRead;

use vey_codec::tlv::{T1L2BVParse, TlvParse};

use crate::frame::{KeylessFrameError, read_frame};
use crate::{
    ITEM_HEADER_LENGTH, KeylessEncodeError, KeylessLocalError, KeylessResponseError,
    KeylessServerError, MESSAGE_HEADER_LENGTH, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR,
    RSP_OPCODE_DATA, RSP_OPCODE_ERROR, RSP_OPCODE_PONG, TAG_OPCODE, TAG_PADDING, TAG_PAYLOAD,
};

const RESPONSE_PREFIX_LEN: usize =
    MESSAGE_HEADER_LENGTH + ITEM_HEADER_LENGTH + 1 + ITEM_HEADER_LENGTH;

/// Encode a `Response` (`0xF0`) wire message.
pub fn encode_data_response(id: u32, payload: &[u8]) -> Result<Vec<u8>, KeylessEncodeError> {
    encode_payload_response(id, RSP_OPCODE_DATA, payload)
}

/// Encode a `Pong` (`0xF2`) wire message.
pub fn encode_pong_response(id: u32, payload: &[u8]) -> Result<Vec<u8>, KeylessEncodeError> {
    encode_payload_response(id, RSP_OPCODE_PONG, payload)
}

/// Encode an `Error` (`0xFF`) wire message.
pub fn encode_error_response(id: u32, code: u8) -> Vec<u8> {
    let b = id.to_be_bytes();
    vec![
        PROTOCOL_VERSION_MAJOR,
        PROTOCOL_VERSION_MINOR,
        0x00,
        0x08, // message length: 4 (opcode TLV) + 4 (1-byte payload TLV)
        b[0],
        b[1],
        b[2],
        b[3],
        TAG_OPCODE,
        0x00,
        0x01,
        RSP_OPCODE_ERROR,
        TAG_PAYLOAD,
        0x00,
        0x01,
        code,
    ]
}

fn encode_payload_response(
    id: u32,
    opcode: u8,
    payload: &[u8],
) -> Result<Vec<u8>, KeylessEncodeError> {
    let item_len = u16::try_from(payload.len())
        .map_err(|_| KeylessEncodeError::PayloadTooLong(payload.len()))?;
    let [item_len_h, item_len_l] = item_len.to_be_bytes();

    let body_len = payload
        .len()
        .checked_add(RESPONSE_PREFIX_LEN - MESSAGE_HEADER_LENGTH)
        .ok_or(KeylessEncodeError::MessageTooLong(usize::MAX))?;
    let msg_len =
        u16::try_from(body_len).map_err(|_| KeylessEncodeError::MessageTooLong(body_len))?;
    let [msg_len_h, msg_len_l] = msg_len.to_be_bytes();

    let b = id.to_be_bytes();
    let prefix: [u8; RESPONSE_PREFIX_LEN] = [
        PROTOCOL_VERSION_MAJOR,
        PROTOCOL_VERSION_MINOR,
        msg_len_h,
        msg_len_l,
        b[0],
        b[1],
        b[2],
        b[3],
        TAG_OPCODE,
        0x00,
        0x01,
        opcode,
        TAG_PAYLOAD,
        item_len_h,
        item_len_l,
    ];
    let mut buf = Vec::with_capacity(payload.len() + RESPONSE_PREFIX_LEN);
    buf.extend_from_slice(&prefix);
    buf.extend_from_slice(payload);
    Ok(buf)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeylessResponseBody {
    Data(Vec<u8>),
    Pong(Vec<u8>),
    Error(KeylessServerError),
}

struct KeylessResponseTlvParser<'a> {
    opcode: Option<u8>,
    payload: Option<&'a [u8]>,
}

impl<'a> T1L2BVParse<'a> for KeylessResponseTlvParser<'a> {
    type Error = KeylessLocalError;

    fn no_enough_data() -> Self::Error {
        KeylessLocalError::NotEnoughData
    }

    fn parse_value(&mut self, tag: u8, v: &'a [u8]) -> Result<(), Self::Error> {
        match tag {
            TAG_OPCODE => {
                if self.opcode.is_some() {
                    return Err(KeylessLocalError::InvalidItemTag(tag));
                }
                if v.len() != 1 {
                    return Err(KeylessLocalError::InvalidItemLength(tag));
                }
                self.opcode = Some(v[0]);
            }
            TAG_PAYLOAD => {
                if self.payload.is_some() {
                    return Err(KeylessLocalError::InvalidItemTag(tag));
                }
                self.payload = Some(v);
            }
            TAG_PADDING => {}
            _ => return Err(KeylessLocalError::InvalidItemTag(tag)),
        }
        Ok(())
    }
}

impl<'a> KeylessResponseTlvParser<'a> {
    fn new() -> Self {
        KeylessResponseTlvParser {
            opcode: None,
            payload: None,
        }
    }

    fn parse_buf(&mut self, buf: &'a [u8]) -> Result<KeylessResponseBody, KeylessLocalError> {
        self.parse_tlv(buf)?;
        let Some(opcode) = self.opcode else {
            return Err(KeylessLocalError::NotEnoughData);
        };
        let Some(payload) = self.payload else {
            return Err(KeylessLocalError::NotEnoughData);
        };
        match opcode {
            RSP_OPCODE_DATA => Ok(KeylessResponseBody::Data(payload.to_vec())),
            RSP_OPCODE_PONG => Ok(KeylessResponseBody::Pong(payload.to_vec())),
            RSP_OPCODE_ERROR => {
                if payload.len() != 1 {
                    return Err(KeylessLocalError::InvalidItemLength(TAG_PAYLOAD));
                }
                Ok(KeylessResponseBody::Error(KeylessServerError::from(
                    payload[0],
                )))
            }
            _ => Err(KeylessLocalError::InvalidOpCode(opcode)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeylessResponse {
    id: u32,
    body: KeylessResponseBody,
}

impl KeylessResponse {
    pub fn new(id: u32, body: KeylessResponseBody) -> Self {
        KeylessResponse { id, body }
    }

    #[inline]
    pub fn id(&self) -> u32 {
        self.id
    }

    #[inline]
    pub fn body(&self) -> &KeylessResponseBody {
        &self.body
    }

    #[inline]
    pub fn into_body(self) -> KeylessResponseBody {
        self.body
    }

    pub fn encode(&self) -> Result<Vec<u8>, KeylessEncodeError> {
        match &self.body {
            KeylessResponseBody::Data(data) => encode_data_response(self.id, data),
            KeylessResponseBody::Pong(data) => encode_pong_response(self.id, data),
            KeylessResponseBody::Error(err) => Ok(encode_error_response(self.id, err.code())),
        }
    }

    pub fn into_data(self) -> Result<Vec<u8>, KeylessResponseError> {
        match self.body {
            KeylessResponseBody::Data(data) => Ok(data),
            KeylessResponseBody::Pong(_) => {
                Err(KeylessLocalError::UnexpectedResponseOpCode(RSP_OPCODE_PONG).into())
            }
            KeylessResponseBody::Error(err) => Err(err.into()),
        }
    }

    pub fn into_pong(self) -> Result<Vec<u8>, KeylessResponseError> {
        match self.body {
            KeylessResponseBody::Pong(data) => Ok(data),
            KeylessResponseBody::Data(_) => {
                Err(KeylessLocalError::UnexpectedResponseOpCode(RSP_OPCODE_DATA).into())
            }
            KeylessResponseBody::Error(err) => Err(err.into()),
        }
    }

    /// Read and decode one response frame from `reader`.
    ///
    /// This method is not cancellation-safe: dropping the returned future mid-read
    /// leaves `reader` at a partial frame boundary and the connection must be closed.
    pub async fn read<R>(reader: &mut R, buf: &mut Vec<u8>) -> Result<Self, KeylessLocalError>
    where
        R: AsyncRead + Unpin,
    {
        let id = read_frame(reader, buf).await.map_err(|e| match e {
            KeylessFrameError::Closed => KeylessLocalError::Closed,
            KeylessFrameError::InvalidMessageLength => KeylessLocalError::InvalidMessageLength,
            KeylessFrameError::UnexpectedVersion(major, minor) => {
                KeylessLocalError::UnexpectedVersion(major, minor)
            }
            KeylessFrameError::ReadFailed(err) => KeylessLocalError::ReadFailed(err),
        })?;

        let body = KeylessResponseTlvParser::new().parse_buf(buf)?;
        Ok(KeylessResponse { id, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KeylessResponseErrorCode;

    #[tokio::test]
    async fn encode_and_read_data_response() {
        let raw = encode_data_response(42, b"signature-bytes").unwrap();
        let mut cursor = raw.as_slice();
        let mut buf = Vec::new();
        let rsp = KeylessResponse::read(&mut cursor, &mut buf).await.unwrap();
        assert_eq!(rsp.id(), 42);
        assert_eq!(
            rsp.body(),
            &KeylessResponseBody::Data(b"signature-bytes".to_vec())
        );
        assert_eq!(rsp.encode().unwrap(), raw);
        assert_eq!(rsp.clone().into_data().unwrap(), b"signature-bytes");
        assert!(matches!(
            rsp.into_pong(),
            Err(KeylessResponseError::LocalError(
                KeylessLocalError::UnexpectedResponseOpCode(RSP_OPCODE_DATA)
            ))
        ));
    }

    #[tokio::test]
    async fn encode_and_read_pong_response() {
        let raw = encode_pong_response(7, b"ping-echo").unwrap();
        let mut cursor = raw.as_slice();
        let mut buf = Vec::new();
        let rsp = KeylessResponse::read(&mut cursor, &mut buf).await.unwrap();
        assert_eq!(rsp.id(), 7);
        assert_eq!(rsp.encode().unwrap(), raw);
        assert_eq!(rsp.clone().into_pong().unwrap(), b"ping-echo");
        assert!(matches!(
            rsp.into_data(),
            Err(KeylessResponseError::LocalError(
                KeylessLocalError::UnexpectedResponseOpCode(RSP_OPCODE_PONG)
            ))
        ));
    }

    #[tokio::test]
    async fn encode_and_read_server_errors() {
        for code in 0x01u8..=0x0Bu8 {
            let err_code = KeylessResponseErrorCode::try_from(code).unwrap();
            let raw = encode_error_response(code as u32, err_code.as_u8());
            let mut cursor = raw.as_slice();
            let mut buf = Vec::new();
            let rsp = KeylessResponse::read(&mut cursor, &mut buf).await.unwrap();
            assert_eq!(rsp.id(), code as u32);
            let expected = KeylessServerError::from(err_code);
            assert_eq!(expected.code(), code);
            assert_eq!(rsp.body(), &KeylessResponseBody::Error(expected));
            assert_eq!(rsp.encode().unwrap(), raw);
            assert!(matches!(
                rsp.into_data(),
                Err(KeylessResponseError::ServerError(e)) if e == expected
            ));
        }

        let raw = encode_error_response(99, 0x7F);
        let mut cursor = raw.as_slice();
        let mut buf = Vec::new();
        let rsp = KeylessResponse::read(&mut cursor, &mut buf).await.unwrap();
        assert_eq!(
            rsp.body(),
            &KeylessResponseBody::Error(KeylessServerError::Unknown(0x7F))
        );
    }

    #[test]
    fn encode_rejects_oversized_response_payloads() {
        let max_payload = u16::MAX as usize - (RESPONSE_PREFIX_LEN - MESSAGE_HEADER_LENGTH);
        assert!(encode_data_response(1, &vec![0u8; max_payload]).is_ok());
        assert_eq!(
            encode_data_response(1, &vec![0u8; max_payload + 1]),
            Err(KeylessEncodeError::MessageTooLong(u16::MAX as usize + 1))
        );
        assert_eq!(
            encode_pong_response(1, &vec![0u8; u16::MAX as usize + 1]),
            Err(KeylessEncodeError::PayloadTooLong(u16::MAX as usize + 1))
        );
    }

    #[tokio::test]
    async fn read_local_errors() {
        let mut buf = Vec::new();

        // Clean EOF
        let mut empty: &[u8] = &[];
        assert!(matches!(
            KeylessResponse::read(&mut empty, &mut buf).await,
            Err(KeylessLocalError::Closed)
        ));

        // Partial header
        let mut partial: &[u8] = &[0x01, 0x00, 0x00];
        assert!(matches!(
            KeylessResponse::read(&mut partial, &mut buf).await,
            Err(KeylessLocalError::InvalidMessageLength)
        ));

        // Wrong version
        let mut bad_ver: &[u8] = &[0x02, 0x01, 0x00, 0x00, 0, 0, 0, 1];
        assert!(matches!(
            KeylessResponse::read(&mut bad_ver, &mut buf).await,
            Err(KeylessLocalError::UnexpectedVersion(2, 1))
        ));

        // Truncated body
        let mut trunc_body: &[u8] = &[0x01, 0x00, 0x00, 0x08, 0, 0, 0, 1, 0x11, 0x00];
        assert!(matches!(
            KeylessResponse::read(&mut trunc_body, &mut buf).await,
            Err(KeylessLocalError::InvalidMessageLength)
        ));

        // Invalid item tag
        let bad_tag = [0x01, 0x00, 0x00, 0x04, 0, 0, 0, 1, 0x99, 0x00, 0x01, 0x00];
        let mut c = bad_tag.as_slice();
        assert!(matches!(
            KeylessResponse::read(&mut c, &mut buf).await,
            Err(KeylessLocalError::InvalidItemTag(0x99))
        ));

        // Missing payload item
        let no_payload = [
            0x01,
            0x00,
            0x00,
            0x04,
            0,
            0,
            0,
            1,
            TAG_OPCODE,
            0x00,
            0x01,
            RSP_OPCODE_DATA,
        ];
        let mut c = no_payload.as_slice();
        assert!(matches!(
            KeylessResponse::read(&mut c, &mut buf).await,
            Err(KeylessLocalError::NotEnoughData)
        ));

        // Duplicate opcode item
        let dup_op = [
            0x01,
            0x00,
            0x00,
            0x0B,
            0,
            0,
            0,
            1,
            TAG_OPCODE,
            0x00,
            0x01,
            RSP_OPCODE_DATA,
            TAG_OPCODE,
            0x00,
            0x01,
            RSP_OPCODE_DATA,
            TAG_PAYLOAD,
            0x00,
            0x00,
        ];
        let mut c = dup_op.as_slice();
        assert!(matches!(
            KeylessResponse::read(&mut c, &mut buf).await,
            Err(KeylessLocalError::InvalidItemTag(TAG_OPCODE))
        ));

        // Invalid error payload length
        let bad_err = encode_payload_response(1, RSP_OPCODE_ERROR, &[0x01, 0x02]).unwrap();
        let mut c = bad_err.as_slice();
        assert!(matches!(
            KeylessResponse::read(&mut c, &mut buf).await,
            Err(KeylessLocalError::InvalidItemLength(TAG_PAYLOAD))
        ));

        // Invalid opcode
        let bad_op = encode_payload_response(1, 0xAA, &[]).unwrap();
        let mut c = bad_op.as_slice();
        assert!(matches!(
            KeylessResponse::read(&mut c, &mut buf).await,
            Err(KeylessLocalError::InvalidOpCode(0xAA))
        ));
    }
}
