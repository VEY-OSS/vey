/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use atoi::FromRadix16Checked;

use super::HttpLineParseError;

#[derive(Debug)]
pub struct HttpChunkedLine<'a> {
    pub chunk_size: u64,
    pub extension: Option<&'a str>,
}

impl<'a> HttpChunkedLine<'a> {
    pub fn parse(buf: &'a [u8]) -> Result<HttpChunkedLine<'a>, HttpLineParseError> {
        let (chunk_size, offset) = u64::from_radix_16_checked(buf);
        let Some(chunk_size) = chunk_size else {
            return Err(HttpLineParseError::InvalidChunkSize);
        };
        if offset == 0 {
            return Err(HttpLineParseError::InvalidChunkSize);
        }

        if buf.len() == offset {
            return Err(HttpLineParseError::NotLongEnough);
        }

        match buf[offset] {
            b'\n' => Ok(HttpChunkedLine {
                chunk_size,
                extension: None,
            }),
            b'\r' => {
                if buf.len() == offset + 1 {
                    return Err(HttpLineParseError::NotLongEnough);
                }
                if buf[offset + 1] != b'\n' {
                    return Err(HttpLineParseError::InvalidChunkSize);
                }
                Ok(HttpChunkedLine {
                    chunk_size,
                    extension: None,
                })
            }
            b';' => {
                let extension = std::str::from_utf8(&buf[offset + 1..])
                    .map_err(HttpLineParseError::InvalidUtf8Encoding)?
                    .trim();
                Ok(HttpChunkedLine {
                    chunk_size,
                    extension: Some(extension),
                })
            }
            _ => Err(HttpLineParseError::InvalidChunkSize),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple() {
        let chunk = HttpChunkedLine::parse(b"1\r\n").unwrap();
        assert_eq!(chunk.chunk_size, 1);

        let chunk = HttpChunkedLine::parse(b"1F\r\n").unwrap();
        assert_eq!(chunk.chunk_size, 0x1f);
    }

    #[test]
    fn with_extension() {
        let chunk = HttpChunkedLine::parse(b"1; ieof\r\n").unwrap();
        assert_eq!(chunk.chunk_size, 1);
        assert_eq!(chunk.extension, Some("ieof"));
    }

    #[test]
    fn empty_input() {
        let err = HttpChunkedLine::parse(b"").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::InvalidChunkSize);
    }

    #[test]
    fn no_suffix() {
        let err = HttpChunkedLine::parse(b"1").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::NotLongEnough);
    }

    #[test]
    fn invalid_suffix() {
        let err = HttpChunkedLine::parse(b"1X").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::InvalidChunkSize);
    }

    #[test]
    fn non_utf8_extension() {
        let err = HttpChunkedLine::parse(b"1;\xFF").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::InvalidUtf8Encoding(_));
    }

    #[test]
    fn reject_overflowing_chunk_size() {
        // 2^64 in hex — must not wrap to 0
        let err = HttpChunkedLine::parse(b"10000000000000000\r\n").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::InvalidChunkSize);

        let err = HttpChunkedLine::parse(b"1000000000000000f\r\n").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::InvalidChunkSize);
    }

    #[test]
    fn bare_lf_ends_the_chunk_size() {
        let chunk = HttpChunkedLine::parse(b"5\n").unwrap();
        assert_eq!(chunk.chunk_size, 5);

        let err = HttpChunkedLine::parse(b"5\rX\n").unwrap_err();
        std::assert_matches!(err, HttpLineParseError::InvalidChunkSize);
    }
}
