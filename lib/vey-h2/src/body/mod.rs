/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

mod error;
pub use error::H2StreamBodyTransferError;

mod transfer;
pub use transfer::H2BodyTransfer;

mod encoder;
pub use encoder::{
    H2BodyEncodeTransfer, H2StreamBodyEncodeTransferError, ROwnedH2BodyEncodeTransfer,
};

mod reader;
pub use reader::H2StreamReader;

mod writer;
pub use writer::H2StreamWriter;

mod to_chunked_transfer;
pub use to_chunked_transfer::{H2StreamToChunkedTransfer, H2StreamToChunkedTransferError};

mod to_raw_transfer;
pub use to_raw_transfer::{H2StreamToRawTransfer, H2StreamToRawTransferError};

mod from_chunked_transfer;
pub use from_chunked_transfer::{H2StreamFromChunkedTransfer, H2StreamFromChunkedTransferError};

mod preview;
pub use preview::{H2PreviewData, H2PreviewError};

#[cfg(test)]
mod body_size;
