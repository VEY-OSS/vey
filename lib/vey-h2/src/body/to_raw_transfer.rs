/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use h2::RecvStream;
use thiserror::Error;
use tokio::io::AsyncWrite;

#[derive(Debug, Error)]
pub enum H2StreamToRawTransferError {
    #[error("write error: {0:?}")]
    WriteError(io::Error),
    #[error("recv data failed: {0}")]
    RecvDataFailed(h2::Error),
    #[error("recv trailer failed: {0}")]
    RecvTrailerFailed(h2::Error),
    #[error("request body length does not match content-length")]
    ContentLengthMismatch,
}

/// Copy an HTTP/2 request body onto an HTTP/1.1 connection as raw bytes.
///
/// Used when the converted request keeps `Content-Length` and therefore must
/// not be wrapped in chunked transfer encoding. Trailer fields, if any arrive,
/// are drained and dropped: a content-length body cannot carry them.
pub struct H2StreamToRawTransfer<'a, W> {
    recv_stream: &'a mut RecvStream,
    writer: &'a mut W,
    yield_size: usize,
    pending: Option<Bytes>,
    copied: u64,
    content_length: u64,
    read_data_finished: bool,
    trailers_done: bool,
    active: bool,
    finished: bool,
}

impl<'a, W> H2StreamToRawTransfer<'a, W> {
    pub fn new(
        recv_stream: &'a mut RecvStream,
        writer: &'a mut W,
        yield_size: usize,
        content_length: u64,
    ) -> Self {
        H2StreamToRawTransfer {
            recv_stream,
            writer,
            yield_size,
            pending: None,
            copied: 0,
            content_length,
            read_data_finished: false,
            trailers_done: false,
            active: false,
            finished: false,
        }
    }

    pub fn with_prefix(
        recv_stream: &'a mut RecvStream,
        writer: &'a mut W,
        yield_size: usize,
        prefix: Bytes,
        content_length: u64,
    ) -> Self {
        H2StreamToRawTransfer {
            recv_stream,
            writer,
            yield_size,
            pending: if prefix.is_empty() {
                None
            } else {
                Some(prefix)
            },
            copied: 0,
            content_length,
            read_data_finished: false,
            trailers_done: false,
            active: false,
            finished: false,
        }
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    #[inline]
    pub fn recv_finished(&self) -> bool {
        self.read_data_finished
    }

    pub fn is_idle(&self) -> bool {
        !self.active
    }

    pub fn reset_active(&mut self) {
        self.active = false;
    }

    pub fn no_cached_data(&self) -> bool {
        self.pending.is_none()
    }

    #[inline]
    pub fn copied_size(&self) -> u64 {
        self.copied
    }

    #[inline]
    pub fn received_size(&self) -> u64 {
        self.copied + self.pending.as_ref().map(|c| c.len() as u64).unwrap_or(0)
    }

    pub fn add_copied(&mut self, n: u64) {
        self.copied += n;
    }

    fn poll_transfer(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<u64, H2StreamToRawTransferError>>
    where
        W: AsyncWrite + Unpin,
    {
        if self.finished {
            return Poll::Ready(Ok(self.copied));
        }
        if self.received_size() > self.content_length {
            return Poll::Ready(Err(H2StreamToRawTransferError::ContentLengthMismatch));
        }

        let mut copy_this_round = 0usize;
        loop {
            if self.pending.is_none() && !self.read_data_finished {
                match ready!(self.recv_stream.poll_data(cx)) {
                    Some(Ok(chunk)) => {
                        self.active = true;
                        if chunk.is_empty() {
                            continue;
                        }
                        let nr = chunk.len();
                        if self.received_size() + nr as u64 > self.content_length {
                            return Poll::Ready(Err(
                                H2StreamToRawTransferError::ContentLengthMismatch,
                            ));
                        }
                        self.recv_stream
                            .flow_control()
                            .release_capacity(nr)
                            .map_err(H2StreamToRawTransferError::RecvDataFailed)?;
                        self.pending = Some(chunk);
                    }
                    Some(Err(e)) => {
                        return Poll::Ready(Err(H2StreamToRawTransferError::RecvDataFailed(e)));
                    }
                    None => {
                        self.read_data_finished = true;
                        self.active = true;
                    }
                }
            }

            while let Some(mut chunk) = self.pending.take() {
                let writer = Pin::new(&mut *self.writer);
                match writer.poll_write(cx, &chunk) {
                    Poll::Ready(Ok(0)) => {
                        self.pending = Some(chunk);
                        return Poll::Ready(Err(H2StreamToRawTransferError::WriteError(
                            io::Error::new(io::ErrorKind::WriteZero, "zero byte written out"),
                        )));
                    }
                    Poll::Ready(Ok(nw)) => {
                        let left = chunk.split_off(nw);
                        self.copied += nw as u64;
                        copy_this_round += nw;
                        self.active = true;
                        if !left.is_empty() {
                            self.pending = Some(left);
                        }
                    }
                    Poll::Ready(Err(e)) => {
                        self.pending = Some(chunk);
                        return Poll::Ready(Err(H2StreamToRawTransferError::WriteError(e)));
                    }
                    Poll::Pending => {
                        self.pending = Some(chunk);
                        return Poll::Pending;
                    }
                }
            }

            if self.read_data_finished {
                if !self.trailers_done {
                    match ready!(self.recv_stream.poll_trailers(cx)) {
                        Ok(_) => {
                            self.trailers_done = true;
                            self.active = true;
                        }
                        Err(e) => {
                            return Poll::Ready(Err(
                                H2StreamToRawTransferError::RecvTrailerFailed(e),
                            ));
                        }
                    }
                }
                ready!(Pin::new(&mut *self.writer).poll_flush(cx))
                    .map_err(H2StreamToRawTransferError::WriteError)?;
                if self.copied != self.content_length {
                    return Poll::Ready(Err(H2StreamToRawTransferError::ContentLengthMismatch));
                }
                self.finished = true;
                return Poll::Ready(Ok(self.copied));
            }

            if copy_this_round >= self.yield_size {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
    }
}

impl<W> Future for H2StreamToRawTransfer<'_, W>
where
    W: AsyncWrite + Unpin,
{
    type Output = Result<u64, H2StreamToRawTransferError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_transfer(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup_h2_body(chunks: &[&[u8]]) -> (RecvStream, tokio::task::JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let ((mut send_request, conn), mut server) = tokio::join!(
            async { h2::client::handshake(client_io).await.unwrap() },
            async { h2::server::handshake(server_io).await.unwrap() },
        );
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(async move {
            let (request, mut respond) = server.accept().await.unwrap().unwrap();
            respond
                .send_response(http::Response::new(()), true)
                .unwrap();
            let _ = accepted_tx.send(request.into_body());
            while server.accept().await.is_some() {}
        });

        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri("http://example.com/")
            .body(())
            .unwrap();
        let (response, mut send_stream) = send_request.send_request(request, false).unwrap();
        for (idx, chunk) in chunks.iter().enumerate() {
            let eos = idx + 1 == chunks.len();
            send_stream
                .send_data(Bytes::copy_from_slice(chunk), eos)
                .unwrap();
        }
        if chunks.is_empty() {
            send_stream.send_data(Bytes::new(), true).unwrap();
        }
        let body = accepted_rx.await.unwrap();
        response.await.unwrap();
        (body, server_task)
    }

    #[tokio::test]
    async fn transfers_exact_content_length() {
        let (mut body, server_task) = setup_h2_body(&[b"hel", b"lo"]).await;
        let mut out = Vec::new();
        let mut transfer = H2StreamToRawTransfer::new(&mut body, &mut out, 1024, 5);
        let copied = (&mut transfer).await.unwrap();
        assert_eq!(copied, 5);
        assert!(transfer.finished());
        assert_eq!(out, b"hello");
        server_task.abort();
    }

    #[tokio::test]
    async fn transfers_with_prefix_and_prior_copied() {
        let (mut body, server_task) = setup_h2_body(&[b"ld"]).await;
        let mut out = Vec::new();
        let mut transfer = H2StreamToRawTransfer::with_prefix(
            &mut body,
            &mut out,
            1024,
            Bytes::from_static(b"wor"),
            8,
        );
        transfer.add_copied(3);
        let copied = (&mut transfer).await.unwrap();
        assert_eq!(copied, 8);
        assert_eq!(out, b"world");
        server_task.abort();
    }

    #[tokio::test]
    async fn rejects_shorter_body() {
        let (mut body, server_task) = setup_h2_body(&[b"hi"]).await;
        let mut out = Vec::new();
        let mut transfer = H2StreamToRawTransfer::new(&mut body, &mut out, 1024, 5);
        let err = (&mut transfer).await.unwrap_err();
        assert!(matches!(
            err,
            H2StreamToRawTransferError::ContentLengthMismatch
        ));
        server_task.abort();
    }

    #[tokio::test]
    async fn rejects_longer_body() {
        let (mut body, server_task) = setup_h2_body(&[b"hello!"]).await;
        let mut out = Vec::new();
        let mut transfer = H2StreamToRawTransfer::new(&mut body, &mut out, 1024, 5);
        let err = (&mut transfer).await.unwrap_err();
        assert!(matches!(
            err,
            H2StreamToRawTransferError::ContentLengthMismatch
        ));
        server_task.abort();
    }

    #[tokio::test]
    async fn rejects_prefix_exceeding_content_length() {
        let (mut body, server_task) = setup_h2_body(&[]).await;
        let mut out = Vec::new();
        let mut transfer = H2StreamToRawTransfer::with_prefix(
            &mut body,
            &mut out,
            1024,
            Bytes::from_static(b"too-long"),
            4,
        );
        let err = (&mut transfer).await.unwrap_err();
        assert!(matches!(
            err,
            H2StreamToRawTransferError::ContentLengthMismatch
        ));
        assert!(out.is_empty());
        server_task.abort();
    }
}
