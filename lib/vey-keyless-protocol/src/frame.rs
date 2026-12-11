/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{MESSAGE_HEADER_LENGTH, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR};

pub(crate) enum KeylessFrameError {
    Closed,
    InvalidMessageLength,
    UnexpectedVersion(u8, u8),
    ReadFailed(io::Error),
}

pub(crate) async fn read_frame<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<u32, KeylessFrameError>
where
    R: AsyncRead + Unpin,
{
    let mut hdr_buf = [0u8; MESSAGE_HEADER_LENGTH];
    let mut read_len = 0usize;
    while read_len < MESSAGE_HEADER_LENGTH {
        let n = reader
            .read(&mut hdr_buf[read_len..])
            .await
            .map_err(KeylessFrameError::ReadFailed)?;
        if n == 0 {
            return if read_len == 0 {
                Err(KeylessFrameError::Closed)
            } else {
                Err(KeylessFrameError::InvalidMessageLength)
            };
        }
        read_len += n;
    }

    let major = hdr_buf[0];
    let minor = hdr_buf[1];
    if major != PROTOCOL_VERSION_MAJOR || minor != PROTOCOL_VERSION_MINOR {
        return Err(KeylessFrameError::UnexpectedVersion(major, minor));
    }

    let len = u16::from_be_bytes([hdr_buf[2], hdr_buf[3]]) as usize;
    buf.clear();
    buf.resize(len, 0);
    if len > 0 {
        reader.read_exact(buf).await.map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                KeylessFrameError::InvalidMessageLength
            } else {
                KeylessFrameError::ReadFailed(e)
            }
        })?;
    }

    Ok(u32::from_be_bytes([
        hdr_buf[4], hdr_buf[5], hdr_buf[6], hdr_buf[7],
    ]))
}
