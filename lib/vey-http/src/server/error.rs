/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;

use http::{Method, StatusCode, Uri, Version};
use thiserror::Error;

use vey_types::net::{
    HttpUpgradeToken, InvalidAcceptTransferEncodingValue, InvalidTransferEncodingValue,
};

use crate::HttpLineParseError;

#[derive(Debug, Error)]
pub enum HttpRequestParseError {
    #[error("client closed")]
    ClientClosed,
    #[error("too large header, should be less than {0}")]
    TooLargeHeader(usize),
    #[error("http header ended before declared section length {0}")]
    HeaderEndedEarly(usize),
    #[error("invalid method line: {0}")]
    InvalidMethodLine(HttpLineParseError),
    #[error("unsupported method: {0}")]
    UnsupportedMethod(String),
    #[error("adapted method {adapted} does not match original method {original}")]
    AdaptedMethodMismatch { original: Method, adapted: Method },
    #[error("unsupported version: {0:?}")]
    UnsupportedVersion(Version),
    #[error("not a local request")]
    NotLocalRequest,
    #[error("unsupported uri: {0}")]
    UnsupportedUri(Uri),
    #[error("invalid request target")]
    InvalidRequestTarget,
    #[error("invalid scheme")]
    UnsupportedScheme,
    #[error("invalid header line: {0}")]
    InvalidHeaderLine(HttpLineParseError),
    #[error("invalid host header")]
    InvalidHost,
    #[error("unsupported (proxy) authorization")]
    UnsupportedAuthorization,
    #[error("missed host header")]
    MissedHost,
    #[error("unmatched host and authority")]
    UnmatchedHostAndAuthority,
    #[error("invalid transfer-encoding value: {0}")]
    InvalidTransferEncoding(InvalidTransferEncodingValue),
    #[error("invalid TE value: {0}")]
    InvalidAcceptTransferEncoding(InvalidAcceptTransferEncodingValue),
    #[error("not chunked transfer encoding")]
    NotChunkedTransferEncoding,
    #[error("unsupported transfer encoding")]
    UnsupportedTransferEncoding,
    #[error("invalid content length")]
    InvalidContentLength,
    #[error("invalid upgrade request")]
    InvalidUpgradeRequest,
    #[error("connect request with body")]
    ConnectRequestWithBody,
    #[error("transfer-encoding on HTTP/1.0 request")]
    TransferEncodingOnHttp10,
    #[error("unsupported upgrade token {0}")]
    UnsupportedUpgradeToken(HttpUpgradeToken),
    #[error("loop detected")]
    LoopDetected,
    #[error("io failed: {0:?}")]
    IoFailed(#[from] io::Error),
}

impl HttpRequestParseError {
    pub fn status_code(&self) -> Option<StatusCode> {
        match self {
            HttpRequestParseError::IoFailed(_) | HttpRequestParseError::ClientClosed => None,
            HttpRequestParseError::TooLargeHeader(_) => {
                Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
            }
            HttpRequestParseError::NotLocalRequest
            | HttpRequestParseError::UnsupportedUpgradeToken(_)
            | HttpRequestParseError::UnsupportedUri(_) => Some(StatusCode::FORBIDDEN),
            HttpRequestParseError::UnsupportedMethod(_)
            | HttpRequestParseError::UnsupportedScheme
            | HttpRequestParseError::UnsupportedTransferEncoding => {
                Some(StatusCode::NOT_IMPLEMENTED)
            }
            HttpRequestParseError::UnmatchedHostAndAuthority => Some(StatusCode::CONFLICT),
            HttpRequestParseError::LoopDetected => Some(StatusCode::LOOP_DETECTED),
            _ => Some(StatusCode::BAD_REQUEST),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{StatusCode, Version};
    use std::io;

    #[test]
    fn status_code() {
        // None cases
        assert_eq!(HttpRequestParseError::ClientClosed.status_code(), None);
        let io_err = io::Error::other("test error");
        assert_eq!(HttpRequestParseError::IoFailed(io_err).status_code(), None);

        // Specific status codes
        assert_eq!(
            HttpRequestParseError::TooLargeHeader(1024).status_code(),
            Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
        );
        assert_eq!(
            HttpRequestParseError::UnmatchedHostAndAuthority.status_code(),
            Some(StatusCode::CONFLICT)
        );
        assert_eq!(
            HttpRequestParseError::LoopDetected.status_code(),
            Some(StatusCode::LOOP_DETECTED)
        );

        // Not Implemented cases
        assert_eq!(
            HttpRequestParseError::InvalidUpgradeRequest.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::UnsupportedMethod("INVALID".to_string()).status_code(),
            Some(StatusCode::NOT_IMPLEMENTED)
        );
        assert_eq!(
            HttpRequestParseError::UnsupportedScheme.status_code(),
            Some(StatusCode::NOT_IMPLEMENTED)
        );
        assert_eq!(
            HttpRequestParseError::UnsupportedTransferEncoding.status_code(),
            Some(StatusCode::NOT_IMPLEMENTED)
        );

        // Bad Request cases
        let inner_err = HttpLineParseError::InvalidVersion;
        assert_eq!(
            HttpRequestParseError::InvalidMethodLine(inner_err).status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::UnsupportedVersion(Version::HTTP_3).status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::InvalidRequestTarget.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        let inner_err = HttpLineParseError::InvalidHeaderName;
        assert_eq!(
            HttpRequestParseError::InvalidHeaderLine(inner_err).status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::InvalidHost.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::UnsupportedAuthorization.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::MissedHost.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::NotChunkedTransferEncoding.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::InvalidTransferEncoding(
                InvalidTransferEncodingValue::InvalidCodingType
            )
            .status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::InvalidAcceptTransferEncoding(
                InvalidAcceptTransferEncodingValue::InvalidCodingType
            )
            .status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            HttpRequestParseError::InvalidContentLength.status_code(),
            Some(StatusCode::BAD_REQUEST)
        );
    }
}
