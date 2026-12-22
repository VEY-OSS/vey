/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::BufMut;
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};

use crate::parse::HttpChunkedLine;

struct ChunkedDataDecodeReaderInternal {
    body_line_max_size: usize,
    chunk_header: Vec<u8>,
    this_chunk_size: u64,
    left_chunk_size: u64,
    poll_chunk_end_r: bool,
    poll_chunk_end_n: bool,
    poll_chunk_end: bool,
}

impl ChunkedDataDecodeReaderInternal {
    fn new(body_line_max_size: usize) -> Self {
        ChunkedDataDecodeReaderInternal {
            body_line_max_size,
            chunk_header: Vec::with_capacity(32),
            this_chunk_size: 0,
            left_chunk_size: 0,
            poll_chunk_end_r: false,
            poll_chunk_end_n: false,
            poll_chunk_end: false,
        }
    }

    fn finished(&self) -> bool {
        self.poll_chunk_end && self.this_chunk_size == 0
    }

    fn left_chunk_size(&self) -> Option<u64> {
        if self.poll_chunk_end_r || self.poll_chunk_end_n {
            return None;
        }
        Some(self.left_chunk_size)
    }

    fn pending_cancel_safe(&self) -> bool {
        self.chunk_header.is_empty() && !self.poll_chunk_end_r && !self.poll_chunk_end_n
    }

    /// Consume a chunk-ending CRLF that was not available when the payload was read.
    ///
    /// Stops at the next chunk-size line. Does not read that line.
    fn poll_finish_chunk_end<R>(
        &mut self,
        cx: &mut Context<'_>,
        mut reader: Pin<&mut R>,
    ) -> Poll<io::Result<()>>
    where
        R: AsyncBufRead + Unpin,
    {
        loop {
            if self.poll_chunk_end {
                if self.this_chunk_size != 0 {
                    self.poll_chunk_end = false;
                    self.poll_chunk_end_n = false;
                    self.poll_chunk_end_r = false;
                }
                return Poll::Ready(Ok(()));
            } else if self.poll_chunk_end_n {
                let r_buf = ready!(reader.as_mut().poll_fill_buf(cx))?;
                if r_buf.is_empty() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "reader closed while reading chunk line end whitespace",
                    )));
                } else if r_buf[0] == b'\n' {
                    reader.as_mut().consume(1);
                    self.poll_chunk_end = true;
                } else {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "no end whitespace found",
                    )));
                }
            } else if self.poll_chunk_end_r {
                let r_buf = ready!(reader.as_mut().poll_fill_buf(cx))?;
                match r_buf.len() {
                    0 => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "reader closed while reading chunk line end whitespace",
                        )));
                    }
                    1 => match r_buf[0] {
                        b'\r' => {
                            reader.as_mut().consume(1);
                            self.poll_chunk_end_n = true;
                        }
                        b'\n' => {
                            reader.as_mut().consume(1);
                            self.poll_chunk_end = true;
                        }
                        _ => {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "no end whitespace found",
                            )));
                        }
                    },
                    _ => match r_buf[0] {
                        b'\r' => {
                            if r_buf[1] != b'\n' {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "invalid end whitespace pair",
                                )));
                            } else {
                                reader.as_mut().consume(2);
                                self.poll_chunk_end = true;
                            }
                        }
                        b'\n' => {
                            reader.as_mut().consume(1);
                            self.poll_chunk_end = true;
                        }
                        _ => {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "no end whitespace found",
                            )));
                        }
                    },
                }
            } else {
                return Poll::Ready(Ok(()));
            }
        }
    }

    fn poll_decode<R>(
        &mut self,
        cx: &mut Context<'_>,
        mut reader: Pin<&mut R>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>>
    where
        R: AsyncBufRead + Unpin,
    {
        loop {
            if self.poll_chunk_end {
                if self.this_chunk_size == 0 {
                    return Poll::Ready(Ok(()));
                } else {
                    self.poll_chunk_end = false;
                    self.poll_chunk_end_n = false;
                    self.poll_chunk_end_r = false;
                }
            } else if self.poll_chunk_end_n {
                let r_buf = ready!(reader.as_mut().poll_fill_buf(cx))?;
                if r_buf.is_empty() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "reader closed while reading chunk line end whitespace",
                    )));
                } else if r_buf[0] == b'\n' {
                    reader.as_mut().consume(1);
                    self.poll_chunk_end = true;
                    continue;
                } else {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "no end whitespace found",
                    )));
                }
            } else if self.poll_chunk_end_r {
                let r_buf = ready!(reader.as_mut().poll_fill_buf(cx))?;
                match r_buf.len() {
                    0 => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "reader closed while reading chunk line end whitespace",
                        )));
                    }
                    1 => match r_buf[0] {
                        b'\r' => {
                            reader.as_mut().consume(1);
                            self.poll_chunk_end_n = true;
                            continue;
                        }
                        b'\n' => {
                            reader.as_mut().consume(1);
                            self.poll_chunk_end = true;
                            continue;
                        }
                        _ => {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "no end whitespace found",
                            )));
                        }
                    },
                    _ => match r_buf[0] {
                        b'\r' => {
                            if r_buf[1] != b'\n' {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "invalid end whitespace pair",
                                )));
                            } else {
                                reader.as_mut().consume(2);
                                self.poll_chunk_end = true;
                                continue;
                            }
                        }
                        b'\n' => {
                            reader.as_mut().consume(1);
                            self.poll_chunk_end = true;
                            continue;
                        }
                        _ => {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "no end whitespace found",
                            )));
                        }
                    },
                }
            } else if self.left_chunk_size > 0 {
                let buf_remaining = buf.remaining();
                if buf_remaining == 0 {
                    return Poll::Ready(Ok(()));
                }

                let to_read = usize::try_from(self.left_chunk_size)
                    .unwrap_or(usize::MAX)
                    .min(buf_remaining);
                let mut new_buf = ReadBuf::new(buf.initialize_unfilled_to(to_read));
                ready!(reader.as_mut().poll_read(cx, &mut new_buf))?;
                let nr = new_buf.filled().len();
                if nr == 0 {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "reader closed while reading chunk data",
                    )));
                }
                buf.advance(nr);
                self.left_chunk_size -= nr as u64;
                if self.left_chunk_size == 0 {
                    self.poll_chunk_end_r = true;
                }
            } else {
                loop {
                    let r_buf = ready!(reader.as_mut().poll_fill_buf(cx))?;
                    if r_buf.is_empty() {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "reader closed while reading chunk line",
                        )));
                    }

                    match memchr::memchr(b'\n', r_buf) {
                        Some(p) => {
                            let len = p + 1;
                            if self.chunk_header.len() + len > self.body_line_max_size {
                                return Poll::Ready(Err(io::Error::other(format!(
                                    "chunk header line too long (> {})",
                                    self.body_line_max_size
                                ))));
                            }
                            self.chunk_header.put_slice(&r_buf[..len]);
                            reader.as_mut().consume(len);
                            break;
                        }
                        None => {
                            let len = r_buf.len();
                            if self.chunk_header.len() + len > self.body_line_max_size {
                                return Poll::Ready(Err(io::Error::other(format!(
                                    "chunk header line too long (> {})",
                                    self.body_line_max_size
                                ))));
                            }
                            self.chunk_header.put_slice(r_buf);
                            reader.as_mut().consume(len);
                        }
                    }
                }

                let chunk_line = HttpChunkedLine::parse(&self.chunk_header)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                self.this_chunk_size = chunk_line.chunk_size;
                self.left_chunk_size = chunk_line.chunk_size;
                if self.left_chunk_size == 0 {
                    self.poll_chunk_end = true;
                    return Poll::Ready(Ok(()));
                }
                self.chunk_header.clear();
            }
        }
    }
}

/// Decode chunked data, and leave the trailer fields
pub struct ChunkedDataDecodeReader<'a, R> {
    reader: &'a mut R,
    internal: ChunkedDataDecodeReaderInternal,
}

impl<'a, R> ChunkedDataDecodeReader<'a, R> {
    pub fn new(reader: &'a mut R, body_line_max_size: usize) -> Self {
        ChunkedDataDecodeReader {
            reader,
            internal: ChunkedDataDecodeReaderInternal::new(body_line_max_size),
        }
    }

    /// Continue decoding after a preview read stopped mid-chunk.
    ///
    /// `left_chunk_size` is the remaining payload of the current chunk
    /// (`0` means the reader is at a chunk boundary).
    pub fn resume(reader: &'a mut R, body_line_max_size: usize, left_chunk_size: u64) -> Self {
        let mut internal = ChunkedDataDecodeReaderInternal::new(body_line_max_size);
        internal.left_chunk_size = left_chunk_size;
        internal.this_chunk_size = left_chunk_size;
        ChunkedDataDecodeReader { reader, internal }
    }

    #[inline]
    pub fn into_reader(self) -> &'a mut R {
        self.reader
    }

    #[inline]
    pub fn left_chunk_size(&self) -> Option<u64> {
        self.internal.left_chunk_size()
    }

    /// Finish a chunk-ending CRLF left pending when the payload read returned early.
    ///
    /// After this returns, `left_chunk_size` is `Some` unless the body is already finished.
    pub async fn finish_pending_chunk_end(&mut self) -> io::Result<()>
    where
        R: AsyncBufRead + Unpin,
    {
        std::future::poll_fn(|cx| {
            let ChunkedDataDecodeReader { reader, internal } = &mut *self;
            internal.poll_finish_chunk_end(cx, Pin::new(&mut **reader))
        })
        .await
    }

    /**
     * Check whether it's safe to break from a Poll::Pending state
     *
     * Return true of the inner reader is still possible to be read as chunked,
     * the `left_chink_size()` must be used in this case and the value must be `Some(size)`.
     */
    #[inline]
    pub fn pending_cancel_safe(&self) -> bool {
        self.internal.pending_cancel_safe()
    }

    pub fn finished(&self) -> bool {
        self.internal.finished()
    }
}

impl<R> AsyncRead for ChunkedDataDecodeReader<'_, R>
where
    R: AsyncBufRead + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = &mut *self;

        let old_remaining = buf.remaining();
        match me.internal.poll_decode(cx, Pin::new(&mut me.reader), buf) {
            Poll::Pending => {
                if old_remaining > buf.remaining() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            }
            Poll::Ready(r) => Poll::Ready(r),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use tokio::io::{AsyncReadExt, BufReader};

    #[tokio::test]
    async fn read_single_chunked() {
        let body_len: usize = 9;
        let content = b"5\r\ntest\n\r\n4\r\nbody\r\n0\r\n\r\nXXX";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut body_deocder = ChunkedDataDecodeReader::new(&mut buf_stream, 1024);

        let mut buf = [0u8; 32];
        let len = body_deocder.read(&mut buf).await.unwrap();
        assert_eq!(len, body_len);
        assert_eq!(&buf[0..len], b"test\nbody");
        assert!(body_deocder.finished());
    }

    #[tokio::test]
    async fn bare_lf_chunk_size_line_stops_at_the_lf() {
        // Size 5 ends at the bare LF, so the payload is XXXXX. The next size
        // line is HELLO, which is not valid hex.
        let content = b"5\nXXXXX\r\nHELLO\r\n0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 1024);

        let mut buf = [0u8; 32];
        let err = decoder.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(!decoder.finished());
    }

    #[tokio::test]
    async fn bare_lf_chunked_body_decodes() {
        let content = b"5\nHELLO\n0\n\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 1024);

        let mut buf = [0u8; 32];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"HELLO");
        assert!(decoder.finished());
    }

    #[tokio::test]
    async fn read_single_tailer() {
        let body_len: usize = 9;
        let content = b"5\r\ntest\n\r\n4\r\nbody\r\n0\r\nA: B\r\n\r\nXXX";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut body_deocder = ChunkedDataDecodeReader::new(&mut buf_stream, 1024);

        let mut buf = [0u8; 32];
        let len = body_deocder.read(&mut buf).await.unwrap();
        assert_eq!(len, body_len);
        assert_eq!(&buf[0..len], b"test\nbody");
        assert!(body_deocder.finished());
    }

    #[tokio::test]
    async fn resume_mid_chunk_then_next_chunks() {
        let content = b"st\n\r\n4\r\nbody\r\n0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::resume(&mut buf_stream, 1024, 3);

        let mut buf = [0u8; 32];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"st\nbody");
        assert!(decoder.finished());
    }

    #[tokio::test]
    async fn resume_at_chunk_boundary() {
        let content = b"4\r\nbody\r\n0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::resume(&mut buf_stream, 1024, 0);

        let mut buf = [0u8; 32];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"body");
        assert!(decoder.finished());
    }

    #[tokio::test]
    async fn chunk_line_in_one_read_respects_max_size() {
        let content = b"123456789\n0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 8);

        let mut buf = [0u8; 16];
        let err = decoder.read(&mut buf).await.unwrap_err();
        assert!(
            err.to_string().contains("chunk header line too long"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn chunk_line_split_across_reads_respects_max_size() {
        let stream = tokio_test::io::Builder::new()
            .read(b"1234")
            .read(b"56789\n0\r\n\r\n")
            .build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 8);

        let mut buf = [0u8; 16];
        let err = decoder.read(&mut buf).await.unwrap_err();
        assert!(
            err.to_string().contains("chunk header line too long"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn finish_chunk_end_split_from_payload() {
        let stream = tokio_test::io::Builder::new()
            .read(b"5\r\nhello")
            .wait(std::time::Duration::from_millis(1))
            .read(b"\r\n4\r\nbody\r\n0\r\n\r\n")
            .build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 1024);

        let mut buf = [0u8; 5];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"hello");
        assert!(!decoder.finished());
        assert!(decoder.left_chunk_size().is_none());

        decoder.finish_pending_chunk_end().await.unwrap();
        assert_eq!(decoder.left_chunk_size(), Some(0));
        assert!(decoder.pending_cancel_safe());

        let mut decoder = ChunkedDataDecodeReader::resume(decoder.into_reader(), 1024, 0);
        let mut buf = [0u8; 16];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"body");
        assert!(decoder.finished());
    }

    #[tokio::test]
    async fn finish_chunk_end_split_crlf() {
        let stream = tokio_test::io::Builder::new()
            .read(b"5\r\nhello")
            .wait(std::time::Duration::from_millis(1))
            .read(b"\r")
            .wait(std::time::Duration::from_millis(1))
            .read(b"\n0\r\n\r\n")
            .build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 1024);

        let mut buf = [0u8; 5];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..len], b"hello");
        assert!(decoder.left_chunk_size().is_none());

        decoder.finish_pending_chunk_end().await.unwrap();
        assert_eq!(decoder.left_chunk_size(), Some(0));

        let mut decoder = ChunkedDataDecodeReader::resume(decoder.into_reader(), 1024, 0);
        let mut buf = [0u8; 8];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(len, 0);
        assert!(decoder.finished());
    }

    #[tokio::test]
    async fn chunk_line_at_max_size_is_accepted() {
        let content = b"0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut decoder = ChunkedDataDecodeReader::new(&mut buf_stream, 3);

        let mut buf = [0u8; 8];
        let len = decoder.read(&mut buf).await.unwrap();
        assert_eq!(len, 0);
        assert!(decoder.finished());
    }
}
