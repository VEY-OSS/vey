/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2024-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug, Error)]
pub enum RecvLineError {
    #[error("io error: {0:?}")]
    IoError(#[from] io::Error),
    #[error("io closed")]
    IoClosed,
    #[error("read line timeout")]
    Timeout,
    #[error("line too long")]
    LineTooLong,
}

pub struct LineRecvBuf<const MAX_LINE_SIZE: usize> {
    length: usize,
    line_start: usize,
    line_end: usize,
    buf: [u8; MAX_LINE_SIZE],
}

impl<const MAX_LINE_SIZE: usize> Default for LineRecvBuf<MAX_LINE_SIZE> {
    fn default() -> Self {
        LineRecvBuf {
            length: 0,
            line_start: 0,
            line_end: 0,
            buf: [0u8; MAX_LINE_SIZE],
        }
    }
}

impl<const MAX_LINE_SIZE: usize> LineRecvBuf<MAX_LINE_SIZE> {
    pub async fn read_line_with_timeout<R>(
        &mut self,
        reader: &mut R,
        timeout: Duration,
    ) -> Result<&[u8], RecvLineError>
    where
        R: AsyncRead + Unpin,
    {
        tokio::time::timeout(timeout, self.read_line(reader))
            .await
            .map_err(|_| RecvLineError::Timeout)?
    }

    pub async fn read_line<R>(&mut self, reader: &mut R) -> Result<&[u8], RecvLineError>
    where
        R: AsyncRead + Unpin,
    {
        self.read_line_size(reader).await?;
        Ok(&self.buf[self.line_start..self.line_end])
    }

    async fn read_line_size<R>(&mut self, reader: &mut R) -> Result<(), RecvLineError>
    where
        R: AsyncRead + Unpin,
    {
        if let Some(end) = self.get_line() {
            return Ok(end);
        }
        loop {
            let mut unfilled = &mut self.buf[self.length..];
            if unfilled.is_empty() {
                return self.get_line().ok_or(RecvLineError::LineTooLong);
            }
            let nr = reader.read_buf(&mut unfilled).await?;
            if nr == 0 {
                return self.get_line().ok_or(RecvLineError::IoClosed);
            }
            self.length += nr;
            if let Some(line) = self.get_line() {
                return Ok(line);
            }
        }
    }

    fn get_line(&mut self) -> Option<()> {
        if self.line_end > self.line_start {
            return Some(());
        }
        if self.line_start >= self.length {
            return None;
        }
        match memchr::memchr(b'\n', &self.buf[self.line_start..self.length]) {
            Some(p) => {
                self.line_end = self.line_start + p + 1;
                Some(())
            }
            None => None,
        }
    }

    pub fn buffered_line(&mut self) -> Option<&[u8]> {
        self.get_line()?;
        Some(&self.buf[self.line_start..self.line_end])
    }

    /// Take up to `max_size` bytes already buffered after the current line.
    ///
    /// Those bytes stay ahead of [`consume_line`](Self::consume_line), so the command line is
    /// dropped with them on the next call. Bytes past `max_size` stay after the line.
    pub fn consume_after_line(&mut self, max_size: usize) -> &[u8] {
        if self.line_end >= self.length || max_size == 0 {
            return &[];
        }
        let n = max_size.min(self.length - self.line_end);
        let start = self.line_end;
        self.line_end += n;
        &self.buf[start..self.line_end]
    }

    pub fn consume_line(&mut self) {
        self.line_start = self.line_end;
        if self.get_line().is_some() {
            return;
        }
        if self.line_start < self.length {
            self.buf.copy_within(self.line_start..self.length, 0);
            self.length -= self.line_start;
        } else {
            self.length = 0;
        }
        self.line_start = 0;
        self.line_end = 0;
    }

    pub fn consume_left(&mut self, max_size: usize) -> &[u8] {
        if self.line_start >= self.length {
            return &[];
        }
        let left = self.length - self.line_start;
        let start = self.line_start;
        if max_size >= left {
            let end = self.length;
            self.length = 0;
            self.line_start = 0;
            self.line_end = 0;
            &self.buf[start..end]
        } else {
            self.line_start += max_size;
            self.line_end = self.line_start;
            &self.buf[start..self.line_start]
        }
    }

    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Append already-read bytes after any unread data.
    ///
    /// Returns the number of bytes copied. Extra bytes stay with the caller.
    pub fn extend_from_slice(&mut self, data: &[u8]) -> usize {
        if data.is_empty() {
            return 0;
        }
        if self.line_start > 0 {
            if self.line_start < self.length {
                self.buf.copy_within(self.line_start..self.length, 0);
                self.length -= self.line_start;
                self.line_end = self.line_end.saturating_sub(self.line_start);
            } else {
                self.length = 0;
                self.line_end = 0;
            }
            self.line_start = 0;
        }
        let n = data.len().min(MAX_LINE_SIZE.saturating_sub(self.length));
        if n > 0 {
            self.buf[self.length..self.length + n].copy_from_slice(&data[..n]);
            self.length += n;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn single_line() {
        let data = b"123 test line\r\n";

        let mut reader = tokio_test::io::Builder::new().read(data).build();

        let mut b: LineRecvBuf<512> = LineRecvBuf::default();
        let line = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line, data);
        b.consume_line();
        assert!(b.is_empty());

        let r = b.read_line(&mut reader).await;
        std::assert_matches!(r, Err(RecvLineError::IoClosed));
    }

    #[tokio::test]
    async fn multiple_line() {
        let data = b"123 test line\r\n456 second line\r\n789";

        let mut reader = tokio_test::io::Builder::new().read(data).build();

        let mut b: LineRecvBuf<512> = LineRecvBuf::default();
        let line1 = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line1, b"123 test line\r\n");
        b.consume_line();
        assert!(!b.is_empty());

        let line2 = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line2, b"456 second line\r\n");
        b.consume_line();
        assert!(!b.is_empty());

        let r = b.read_line(&mut reader).await;
        std::assert_matches!(r, Err(RecvLineError::IoClosed));
    }

    #[tokio::test]
    async fn multiple_line2() {
        let data1 = b"123 test line\r\n";
        let data2 = b"456 second ";
        let data3 = b"line\r\n789";

        let mut reader = tokio_test::io::Builder::new()
            .read(data1)
            .read(data2)
            .read(data3)
            .build();

        let mut b: LineRecvBuf<512> = LineRecvBuf::default();
        let line1 = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line1, b"123 test line\r\n");
        b.consume_line();
        assert!(b.is_empty());

        let line2 = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line2, b"456 second line\r\n");
        b.consume_line();
        assert!(!b.is_empty());

        let r = b.read_line(&mut reader).await;
        std::assert_matches!(r, Err(RecvLineError::IoClosed));
    }

    #[tokio::test]
    async fn consume_after_line_leaves_the_command_and_the_rest() {
        let data = b"BDAT 4\r\nABCDNEXT\r\n";
        let mut reader = tokio_test::io::Builder::new().read(data).build();
        let mut b: LineRecvBuf<512> = LineRecvBuf::default();
        let line = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line, b"BDAT 4\r\n");

        assert_eq!(b.consume_after_line(4), b"ABCD");
        b.consume_line();
        let next = b.read_line(&mut reader).await.unwrap();
        assert_eq!(next, b"NEXT\r\n");
    }

    #[tokio::test]
    async fn extend_from_slice_keeps_unread_bytes() {
        let data = b"BDAT 4\r\nABCD";
        let mut reader = tokio_test::io::Builder::new().read(data).build();
        let mut b: LineRecvBuf<512> = LineRecvBuf::default();
        let line = b.read_line(&mut reader).await.unwrap();
        assert_eq!(line, b"BDAT 4\r\n");
        assert_eq!(b.extend_from_slice(b"NEXT\r\n"), 6);
        b.consume_line();
        let next = b.read_line(&mut reader).await.unwrap();
        assert_eq!(next, b"ABCDNEXT\r\n");
    }

    #[tokio::test]
    #[should_panic]
    async fn too_long_line() {
        let data = b"123 test line\r\n";

        let mut reader = tokio_test::io::Builder::new().read(data).build();

        let mut b: LineRecvBuf<12> = LineRecvBuf::default();
        let r = b.read_line(&mut reader).await;
        std::assert_matches!(r, Err(RecvLineError::LineTooLong));
        // not all data read, so drop(reader) should panic
    }
}
