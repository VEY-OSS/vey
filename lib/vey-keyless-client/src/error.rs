/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use thiserror::Error;

use vey_keyless_protocol::{
    KeylessEncodeError, KeylessLocalError, KeylessResponseError, KeylessServerError,
};

#[derive(Debug, Error)]
pub enum KeylessClientError {
    #[error("encode request failed: {0}")]
    EncodeFailed(#[from] KeylessEncodeError),
    #[error("keyless server error: {0}")]
    ServerError(#[from] KeylessServerError),
    #[error("keyless protocol error: {0}")]
    ProtocolError(#[from] KeylessLocalError),
    #[error("request queue is full")]
    QueueFull,
    #[error("request timed out")]
    RequestTimeout,
    #[error("no available keyless connection")]
    NoAvailableConnection,
    #[error("connection closed before receiving response")]
    ConnectionClosed,
    #[error("keyless client pool closed")]
    PoolClosed,
}

impl From<KeylessResponseError> for KeylessClientError {
    fn from(value: KeylessResponseError) -> Self {
        match value {
            KeylessResponseError::ServerError(e) => KeylessClientError::ServerError(e),
            KeylessResponseError::LocalError(e) => KeylessClientError::ProtocolError(e),
        }
    }
}
