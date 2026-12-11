/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

#[non_exhaustive]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum KeylessOpCode {
    /// Requests an RSA PKCS#1 v1.5 decrypted payload.
    RsaDecrypt = 0x01,
    /// Requests an RSA signature on an MD5+SHA1 hash payload.
    RsaSignMd5Sha1 = 0x02,
    /// Requests an RSA signature on a SHA1 hash payload.
    RsaSignSha1 = 0x03,
    /// Requests an RSA signature on a SHA224 hash payload.
    RsaSignSha224 = 0x04,
    /// Requests an RSA signature on a SHA256 hash payload.
    RsaSignSha256 = 0x05,
    /// Requests an RSA signature on a SHA384 hash payload.
    RsaSignSha384 = 0x06,
    /// Requests an RSA signature on a SHA512 hash payload.
    RsaSignSha512 = 0x07,
    /// Requests a raw (unpadded) RSA decrypted payload.
    RsaDecryptRaw = 0x08,
    /// Requests an ECDSA signature on an MD5+SHA1 hash payload.
    EcdsaSignMd5Sha1 = 0x12,
    /// Requests an ECDSA signature on a SHA1 hash payload.
    EcdsaSignSha1 = 0x13,
    /// Requests an ECDSA signature on a SHA224 hash payload.
    EcdsaSignSha224 = 0x14,
    /// Requests an ECDSA signature on a SHA256 hash payload.
    EcdsaSignSha256 = 0x15,
    /// Requests an ECDSA signature on a SHA384 hash payload.
    EcdsaSignSha384 = 0x16,
    /// Requests an ECDSA signature on a SHA512 hash payload.
    EcdsaSignSha512 = 0x17,
    /// Requests an Ed25519 signature on an arbitrary-length payload.
    Ed25519Sign = 0x18,
    /// Asks to encrypt a blob (such as a TLS session ticket).
    Seal = 0x21,
    /// Asks to decrypt a blob encrypted by `Seal`.
    Unseal = 0x22,
    /// Requests an RSASSA-PSS signature on a SHA256 hash payload.
    RsaPssSignSha256 = 0x35,
    /// Requests an RSASSA-PSS signature on a SHA384 hash payload.
    RsaPssSignSha384 = 0x36,
    /// Requests an RSASSA-PSS signature on a SHA512 hash payload.
    RsaPssSignSha512 = 0x37,
    /// Signs the TLS 1.3 server CertificateVerify input with ML-DSA-44.
    MlDsa44Sign = 0x41,
    /// Signs the TLS 1.3 server CertificateVerify input with ML-DSA-65.
    MlDsa65Sign = 0x42,
    /// Signs the TLS 1.3 server CertificateVerify input with ML-DSA-87.
    MlDsa87Sign = 0x43,
    /// Health check / echo ping request.
    Ping = 0xF1,
}

impl KeylessOpCode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl From<KeylessOpCode> for u8 {
    #[inline]
    fn from(value: KeylessOpCode) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for KeylessOpCode {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(KeylessOpCode::RsaDecrypt),
            0x02 => Ok(KeylessOpCode::RsaSignMd5Sha1),
            0x03 => Ok(KeylessOpCode::RsaSignSha1),
            0x04 => Ok(KeylessOpCode::RsaSignSha224),
            0x05 => Ok(KeylessOpCode::RsaSignSha256),
            0x06 => Ok(KeylessOpCode::RsaSignSha384),
            0x07 => Ok(KeylessOpCode::RsaSignSha512),
            0x08 => Ok(KeylessOpCode::RsaDecryptRaw),
            0x12 => Ok(KeylessOpCode::EcdsaSignMd5Sha1),
            0x13 => Ok(KeylessOpCode::EcdsaSignSha1),
            0x14 => Ok(KeylessOpCode::EcdsaSignSha224),
            0x15 => Ok(KeylessOpCode::EcdsaSignSha256),
            0x16 => Ok(KeylessOpCode::EcdsaSignSha384),
            0x17 => Ok(KeylessOpCode::EcdsaSignSha512),
            0x18 => Ok(KeylessOpCode::Ed25519Sign),
            0x21 => Ok(KeylessOpCode::Seal),
            0x22 => Ok(KeylessOpCode::Unseal),
            0x35 => Ok(KeylessOpCode::RsaPssSignSha256),
            0x36 => Ok(KeylessOpCode::RsaPssSignSha384),
            0x37 => Ok(KeylessOpCode::RsaPssSignSha512),
            0x41 => Ok(KeylessOpCode::MlDsa44Sign),
            0x42 => Ok(KeylessOpCode::MlDsa65Sign),
            0x43 => Ok(KeylessOpCode::MlDsa87Sign),
            0xF1 => Ok(KeylessOpCode::Ping),
            other => Err(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::KeylessOpCode;

    #[test]
    fn opcode_roundtrip() {
        let all = [
            KeylessOpCode::RsaDecrypt,
            KeylessOpCode::RsaSignMd5Sha1,
            KeylessOpCode::RsaSignSha1,
            KeylessOpCode::RsaSignSha224,
            KeylessOpCode::RsaSignSha256,
            KeylessOpCode::RsaSignSha384,
            KeylessOpCode::RsaSignSha512,
            KeylessOpCode::RsaDecryptRaw,
            KeylessOpCode::EcdsaSignMd5Sha1,
            KeylessOpCode::EcdsaSignSha1,
            KeylessOpCode::EcdsaSignSha224,
            KeylessOpCode::EcdsaSignSha256,
            KeylessOpCode::EcdsaSignSha384,
            KeylessOpCode::EcdsaSignSha512,
            KeylessOpCode::Ed25519Sign,
            KeylessOpCode::Seal,
            KeylessOpCode::Unseal,
            KeylessOpCode::RsaPssSignSha256,
            KeylessOpCode::RsaPssSignSha384,
            KeylessOpCode::RsaPssSignSha512,
            KeylessOpCode::MlDsa44Sign,
            KeylessOpCode::MlDsa65Sign,
            KeylessOpCode::MlDsa87Sign,
            KeylessOpCode::Ping,
        ];
        for op in all {
            let raw: u8 = op.into();
            assert_eq!(raw, op.as_u8());
            assert_eq!(KeylessOpCode::try_from(raw), Ok(op));
        }

        assert_eq!(KeylessOpCode::try_from(0x00), Err(0x00));
        assert_eq!(KeylessOpCode::try_from(0xF0), Err(0xF0));
        assert_eq!(KeylessOpCode::try_from(0xFF), Err(0xFF));
    }
}
