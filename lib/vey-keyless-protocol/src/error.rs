/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;

use thiserror::Error;

/// Standard error codes defined by the Cloudflare Keyless SSL wire protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Error)]
#[repr(u8)]
pub enum KeylessResponseErrorCode {
    #[error("no error")]
    NoError = 0x00,
    #[error("cryptography failure")]
    CryptographyFailure = 0x01,
    #[error("no matching certificate ID")]
    KeyNotFound = 0x02,
    #[error("I/O read failure")]
    ReadError = 0x03,
    #[error("unsupported version incorrect")]
    VersionMismatch = 0x04,
    #[error("use of unknown opcode in request")]
    BadOpCode = 0x05,
    #[error("use of unexpected opcode in request")]
    UnexpectedOpCode = 0x06,
    #[error("malformed message")]
    FormatError = 0x07,
    #[error("memory or other internal error")]
    InternalError = 0x08,
    #[error("certificate not found")]
    CertNotFound = 0x09,
    #[error("sealing key expired")]
    Expired = 0x0A,
    #[error("the remote keyserver was not configured correctly")]
    RemoteConfiguration = 0x0B,
}

impl KeylessResponseErrorCode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl From<KeylessResponseErrorCode> for u8 {
    #[inline]
    fn from(value: KeylessResponseErrorCode) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for KeylessResponseErrorCode {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(KeylessResponseErrorCode::NoError),
            0x01 => Ok(KeylessResponseErrorCode::CryptographyFailure),
            0x02 => Ok(KeylessResponseErrorCode::KeyNotFound),
            0x03 => Ok(KeylessResponseErrorCode::ReadError),
            0x04 => Ok(KeylessResponseErrorCode::VersionMismatch),
            0x05 => Ok(KeylessResponseErrorCode::BadOpCode),
            0x06 => Ok(KeylessResponseErrorCode::UnexpectedOpCode),
            0x07 => Ok(KeylessResponseErrorCode::FormatError),
            0x08 => Ok(KeylessResponseErrorCode::InternalError),
            0x09 => Ok(KeylessResponseErrorCode::CertNotFound),
            0x0A => Ok(KeylessResponseErrorCode::Expired),
            0x0B => Ok(KeylessResponseErrorCode::RemoteConfiguration),
            other => Err(other),
        }
    }
}

/// Server error received in a response frame (`opcode == 0xFF`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Error)]
pub enum KeylessServerError {
    #[error("cryptography error")]
    CryptographyFailure,
    #[error("key not found due to no matching SKI/SNI/ServerIP")]
    KeyNotFound,
    #[error("I/O read failure")]
    ReadError,
    #[error("version mismatch")]
    VersionMismatch,
    #[error("bad opcode")]
    BadOpCode,
    #[error("unexpected opcode")]
    UnexpectedOpCode,
    #[error("malformed message")]
    FormatError,
    #[error("internal error")]
    InternalError,
    #[error("certificate not found")]
    CertNotFound,
    #[error("sealing key expired")]
    Expired,
    #[error("remote keyserver configuration error")]
    RemoteConfiguration,
    #[error("unsupported server error code {0}")]
    Unknown(u8),
}

impl KeylessServerError {
    pub const fn code(self) -> u8 {
        match self {
            KeylessServerError::CryptographyFailure => {
                KeylessResponseErrorCode::CryptographyFailure.as_u8()
            }
            KeylessServerError::KeyNotFound => KeylessResponseErrorCode::KeyNotFound.as_u8(),
            KeylessServerError::ReadError => KeylessResponseErrorCode::ReadError.as_u8(),
            KeylessServerError::VersionMismatch => {
                KeylessResponseErrorCode::VersionMismatch.as_u8()
            }
            KeylessServerError::BadOpCode => KeylessResponseErrorCode::BadOpCode.as_u8(),
            KeylessServerError::UnexpectedOpCode => {
                KeylessResponseErrorCode::UnexpectedOpCode.as_u8()
            }
            KeylessServerError::FormatError => KeylessResponseErrorCode::FormatError.as_u8(),
            KeylessServerError::InternalError => KeylessResponseErrorCode::InternalError.as_u8(),
            KeylessServerError::CertNotFound => KeylessResponseErrorCode::CertNotFound.as_u8(),
            KeylessServerError::Expired => KeylessResponseErrorCode::Expired.as_u8(),
            KeylessServerError::RemoteConfiguration => {
                KeylessResponseErrorCode::RemoteConfiguration.as_u8()
            }
            KeylessServerError::Unknown(code) => code,
        }
    }
}

impl From<u8> for KeylessServerError {
    fn from(value: u8) -> Self {
        match KeylessResponseErrorCode::try_from(value) {
            Ok(KeylessResponseErrorCode::CryptographyFailure) => {
                KeylessServerError::CryptographyFailure
            }
            Ok(KeylessResponseErrorCode::KeyNotFound) => KeylessServerError::KeyNotFound,
            Ok(KeylessResponseErrorCode::ReadError) => KeylessServerError::ReadError,
            Ok(KeylessResponseErrorCode::VersionMismatch) => KeylessServerError::VersionMismatch,
            Ok(KeylessResponseErrorCode::BadOpCode) => KeylessServerError::BadOpCode,
            Ok(KeylessResponseErrorCode::UnexpectedOpCode) => KeylessServerError::UnexpectedOpCode,
            Ok(KeylessResponseErrorCode::FormatError) => KeylessServerError::FormatError,
            Ok(KeylessResponseErrorCode::InternalError) => KeylessServerError::InternalError,
            Ok(KeylessResponseErrorCode::CertNotFound) => KeylessServerError::CertNotFound,
            Ok(KeylessResponseErrorCode::Expired) => KeylessServerError::Expired,
            Ok(KeylessResponseErrorCode::RemoteConfiguration) => {
                KeylessServerError::RemoteConfiguration
            }
            Ok(KeylessResponseErrorCode::NoError) | Err(_) => KeylessServerError::Unknown(value),
        }
    }
}

impl From<KeylessResponseErrorCode> for KeylessServerError {
    fn from(value: KeylessResponseErrorCode) -> Self {
        KeylessServerError::from(value.as_u8())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum KeylessEncodeError {
    #[error("cert digest length {0} exceeds maximum")]
    CertDigestTooLong(usize),
    #[error("SNI length {0} exceeds maximum")]
    SniTooLong(usize),
    #[error("SKI length {0} exceeds maximum")]
    SkiTooLong(usize),
    #[error("payload length {0} exceeds maximum")]
    PayloadTooLong(usize),
    #[error("encoded message length {0} exceeds maximum")]
    MessageTooLong(usize),
}

#[derive(Debug, Error)]
pub enum KeylessRequestDecodeError {
    #[error("connection closed")]
    Closed,
    #[error("read failed: {0:?}")]
    ReadFailed(io::Error),
    #[error("invalid message length")]
    InvalidMessageLength,
    #[error("unexpected version {0}.{1}")]
    UnexpectedVersion(u8, u8),
    #[error("corrupted message")]
    CorruptedMessage,
    #[error("invalid length for item {0}")]
    InvalidItemLength(u8),
}

#[derive(Debug, Error)]
pub enum KeylessLocalError {
    #[error("connection closed")]
    Closed,
    #[error("invalid message length")]
    InvalidMessageLength,
    #[error("unexpected version {0}.{1}")]
    UnexpectedVersion(u8, u8),
    #[error("read failed: {0:?}")]
    ReadFailed(io::Error),
    #[error("write failed: {0:?}")]
    WriteFailed(io::Error),
    #[error("not enough data for a valid item")]
    NotEnoughData,
    #[error("invalid length for item {0}")]
    InvalidItemLength(u8),
    #[error("invalid item tag {0}")]
    InvalidItemTag(u8),
    #[error("invalid opcode {0}")]
    InvalidOpCode(u8),
    #[error("unexpected response opcode {0}")]
    UnexpectedResponseOpCode(u8),
}

#[derive(Debug, Error)]
pub enum KeylessResponseError {
    #[error("server error: {0}")]
    ServerError(#[from] KeylessServerError),
    #[error("local error: {0}")]
    LocalError(#[from] KeylessLocalError),
}
