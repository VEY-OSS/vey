/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::rsa::Padding;
use tokio::io::AsyncRead;

use vey_keyless_protocol::{
    KeylessOpCode, KeylessRequestDecodeError, KeylessRequestFrame, READ_BUF_CAPACITY,
};

use super::{KeylessAction, KeylessRequest, KeylessRequestError};
use crate::protocol::KeylessErrorResponse;

impl KeylessRequest {
    /// Capacity hint for the read buffer used with [`Self::read_cloudflare`].
    ///
    /// Cloudflare Keyless messages are typically padded to 1024 bytes, plus a
    /// small margin for the framing header.
    pub(crate) const CLOUDFLARE_READ_BUF_CAPACITY: usize = READ_BUF_CAPACITY;

    pub(crate) async fn read_cloudflare<R>(
        reader: &mut R,
        buf: &mut Vec<u8>,
        msg_count: usize,
    ) -> Result<Self, KeylessRequestError>
    where
        R: AsyncRead + Unpin,
    {
        let frame = KeylessRequestFrame::read(reader, buf)
            .await
            .map_err(|e| match e {
                KeylessRequestDecodeError::Closed
                | KeylessRequestDecodeError::InvalidMessageLength => {
                    if msg_count == 0 {
                        KeylessRequestError::ClosedEarly
                    } else {
                        KeylessRequestError::InvalidMessageLength
                    }
                }
                KeylessRequestDecodeError::ReadFailed(err) => {
                    if msg_count == 0 {
                        KeylessRequestError::ClosedEarly
                    } else {
                        KeylessRequestError::ReadFailed(err)
                    }
                }
                KeylessRequestDecodeError::UnexpectedVersion(major, minor) => {
                    KeylessRequestError::UnexpectedVersion(major, minor)
                }
                KeylessRequestDecodeError::CorruptedMessage => {
                    KeylessRequestError::CorruptedMessage
                }
                KeylessRequestDecodeError::InvalidItemLength(tag) => {
                    KeylessRequestError::InvalidItemLength(tag)
                }
            })?;

        let mut req = KeylessRequest::new(frame.id);
        req.opcode = frame.opcode;
        req.ski = frame.ski;
        req.payload = frame.payload;
        Ok(req)
    }

    pub(crate) fn verify_cloudflare_opcode(&mut self) -> Result<(), KeylessErrorResponse> {
        let Ok(opcode) = KeylessOpCode::try_from(self.opcode) else {
            return Err(KeylessErrorResponse::new(self.id).bad_op_code());
        };
        let action = match opcode {
            KeylessOpCode::RsaDecrypt => KeylessAction::RsaDecrypt(Padding::PKCS1),
            KeylessOpCode::RsaSignMd5Sha1 => {
                self.check_payload_for_message_digest(
                    MessageDigest::from_nid(Nid::MD5_SHA1).unwrap(),
                )?;
                KeylessAction::RsaSign(Nid::MD5_SHA1)
            }
            KeylessOpCode::RsaSignSha1 => {
                self.check_payload_for_message_digest(MessageDigest::sha1())?;
                KeylessAction::RsaSign(Nid::SHA1)
            }
            KeylessOpCode::RsaSignSha224 => {
                self.check_payload_for_message_digest(MessageDigest::sha224())?;
                KeylessAction::RsaSign(Nid::SHA224)
            }
            KeylessOpCode::RsaSignSha256 => {
                self.check_payload_for_message_digest(MessageDigest::sha256())?;
                KeylessAction::RsaSign(Nid::SHA256)
            }
            KeylessOpCode::RsaSignSha384 => {
                self.check_payload_for_message_digest(MessageDigest::sha384())?;
                KeylessAction::RsaSign(Nid::SHA384)
            }
            KeylessOpCode::RsaSignSha512 => {
                self.check_payload_for_message_digest(MessageDigest::sha512())?;
                KeylessAction::RsaSign(Nid::SHA512)
            }
            KeylessOpCode::RsaDecryptRaw => KeylessAction::RsaDecrypt(Padding::NONE),
            KeylessOpCode::EcdsaSignMd5Sha1 => {
                self.check_payload_for_message_digest(
                    MessageDigest::from_nid(Nid::MD5_SHA1).unwrap(),
                )?;
                KeylessAction::EcdsaSign(Nid::MD5_SHA1)
            }
            KeylessOpCode::EcdsaSignSha1 => {
                self.check_payload_for_message_digest(MessageDigest::sha1())?;
                KeylessAction::EcdsaSign(Nid::SHA1)
            }
            KeylessOpCode::EcdsaSignSha224 => {
                self.check_payload_for_message_digest(MessageDigest::sha224())?;
                KeylessAction::EcdsaSign(Nid::SHA224)
            }
            KeylessOpCode::EcdsaSignSha256 => {
                self.check_payload_for_message_digest(MessageDigest::sha256())?;
                KeylessAction::EcdsaSign(Nid::SHA256)
            }
            KeylessOpCode::EcdsaSignSha384 => {
                self.check_payload_for_message_digest(MessageDigest::sha384())?;
                KeylessAction::EcdsaSign(Nid::SHA384)
            }
            KeylessOpCode::EcdsaSignSha512 => {
                self.check_payload_for_message_digest(MessageDigest::sha512())?;
                KeylessAction::EcdsaSign(Nid::SHA512)
            }
            KeylessOpCode::Ed25519Sign => KeylessAction::Ed25519Sign,
            KeylessOpCode::RsaPssSignSha256 => {
                self.check_payload_for_message_digest(MessageDigest::sha256())?;
                KeylessAction::RsaPssSign(Nid::SHA256)
            }
            KeylessOpCode::RsaPssSignSha384 => {
                self.check_payload_for_message_digest(MessageDigest::sha384())?;
                KeylessAction::RsaPssSign(Nid::SHA384)
            }
            KeylessOpCode::RsaPssSignSha512 => {
                self.check_payload_for_message_digest(MessageDigest::sha512())?;
                KeylessAction::RsaPssSign(Nid::SHA512)
            }
            #[cfg(any(ossl350, boringssl, awslc))]
            KeylessOpCode::MlDsa44Sign => {
                self.check_ml_dsa_payload()?;
                KeylessAction::MlDsaSign(openssl::pkey::MlDsaParam::MlDsa44)
            }
            #[cfg(any(ossl350, boringssl, awslc))]
            KeylessOpCode::MlDsa65Sign => {
                self.check_ml_dsa_payload()?;
                KeylessAction::MlDsaSign(openssl::pkey::MlDsaParam::MlDsa65)
            }
            #[cfg(any(ossl350, boringssl, awslc))]
            KeylessOpCode::MlDsa87Sign => {
                self.check_ml_dsa_payload()?;
                KeylessAction::MlDsaSign(openssl::pkey::MlDsaParam::MlDsa87)
            }
            KeylessOpCode::Ping => KeylessAction::Ping,
            _ => return Err(KeylessErrorResponse::new(self.id).bad_op_code()),
        };
        self.action = action;
        Ok(())
    }

    #[cfg(any(ossl350, boringssl, awslc))]
    fn check_ml_dsa_payload(&self) -> Result<(), KeylessErrorResponse> {
        // TLS 1.3 CertificateVerify input: 64 0x20 bytes, the server context,
        // a 0x00 separator, then a 32-byte or 48-byte transcript hash.
        const CONTEXT: &[u8] = b"TLS 1.3, server CertificateVerify";
        let payload = self.payload.as_slice();
        let hash_len = payload.len().saturating_sub(64 + CONTEXT.len() + 1);
        if hash_len != 32 && hash_len != 48 {
            return Err(KeylessErrorResponse::new(self.id).format_error());
        }
        if !payload[..64].iter().all(|byte| *byte == 0x20) {
            return Err(KeylessErrorResponse::new(self.id).format_error());
        }
        let rest = &payload[64..];
        if !rest.starts_with(CONTEXT) || rest[CONTEXT.len()] != 0 {
            return Err(KeylessErrorResponse::new(self.id).format_error());
        }
        Ok(())
    }

    fn check_payload_for_message_digest(
        &self,
        d: MessageDigest,
    ) -> Result<(), KeylessErrorResponse> {
        if d.size() != self.payload.len() {
            return Err(KeylessErrorResponse::new(self.id).format_error());
        }
        Ok(())
    }
}

#[cfg(all(test, any(ossl350, boringssl, awslc)))]
mod tests {
    use super::super::KeylessRequest;

    fn cert_verify_payload(hash_len: usize) -> Vec<u8> {
        let mut payload = vec![0x20; 64];
        payload.extend_from_slice(b"TLS 1.3, server CertificateVerify");
        payload.push(0);
        payload.extend(vec![0xab; hash_len]);
        payload
    }

    #[test]
    fn ml_dsa65_accepts_a_server_cert_verify_payload() {
        let mut request = KeylessRequest::new(7);
        request.opcode = 0x42;
        request.payload = cert_verify_payload(32);
        assert!(request.verify_cloudflare_opcode().is_ok());
        assert!(matches!(
            request.action,
            super::super::KeylessAction::MlDsaSign(openssl::pkey::MlDsaParam::MlDsa65)
        ));
    }

    #[test]
    fn ml_dsa_rejects_a_truncated_payload() {
        let mut request = KeylessRequest::new(7);
        request.opcode = 0x41;
        request.payload = cert_verify_payload(16);
        assert!(request.verify_cloudflare_opcode().is_err());
    }
}
