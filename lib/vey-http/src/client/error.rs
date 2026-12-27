/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;

use http::Version;
use thiserror::Error;

use vey_types::net::{HttpUpgradeTokenParseError, InvalidTransferEncodingValue};

use crate::HttpLineParseError;

#[derive(Debug, Error)]
pub enum HttpResponseParseError {
    #[error("remote closed")]
    RemoteClosed,
    #[error("too large header, should be less than {0}")]
    TooLargeHeader(usize),
    #[error("http header ended before declared section length {0}")]
    HeaderEndedEarly(usize),
    #[error("invalid version {0:?}")]
    InvalidVersion(Version),
    #[error("invalid status line: {0}")]
    InvalidStatusLine(HttpLineParseError),
    #[error("invalid header line: {0}")]
    InvalidHeaderLine(HttpLineParseError),
    #[error("invalid transfer-encoding value: {0}")]
    InvalidTransferEncoding(InvalidTransferEncodingValue),
    #[error("transfer-encoding on HTTP/1.0 response")]
    TransferEncodingOnHttp10,
    #[error("invalid content length")]
    InvalidContentLength,
    #[error("invalid upgrade protocol: {0}")]
    InvalidUpgradeProtocol(#[from] HttpUpgradeTokenParseError),
    #[error("io failed: {0:?}")]
    IoFailed(#[from] io::Error),
}
