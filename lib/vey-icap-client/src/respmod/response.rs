/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use log::warn;
use tokio::io::AsyncBufRead;

use vey_io_ext::LimitedBufReadExt;

use super::{IcapRespmodParseError, IcapRespmodResponsePayload};
use crate::IcapServiceConfig;
use crate::parse::{HeaderLine, StatusLine, encapsulated};

pub(crate) struct RespmodResponse {
    pub(crate) code: u16,
    pub(crate) reason: String,
    pub(crate) keep_alive: bool,
    pub(crate) payload: IcapRespmodResponsePayload,
    http_req_hdr_len: usize,
}

impl RespmodResponse {
    fn new(code: u16, reason: String) -> Self {
        RespmodResponse {
            code,
            reason,
            keep_alive: true,
            payload: IcapRespmodResponsePayload::NoPayload,
            http_req_hdr_len: 0,
        }
    }

    pub(crate) async fn parse<R>(
        reader: &mut R,
        config: &IcapServiceConfig,
    ) -> Result<RespmodResponse, IcapRespmodParseError>
    where
        R: AsyncBufRead + Unpin,
    {
        let result = match tokio::time::timeout(
            config.response_header_timeout,
            Self::read(reader, config.icap_max_header_size),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(IcapRespmodParseError::TimedOut),
        };
        match result {
            Ok(rsp) => Ok(rsp),
            Err(e) if config.bypass => {
                warn!("ICAP RESPMOD response read failed, bypass as 204: {e}");
                Ok(Self::bypassed())
            }
            Err(e) => Err(e),
        }
    }

    fn bypassed() -> Self {
        RespmodResponse {
            code: 204,
            reason: "No Modifications".to_string(),
            keep_alive: false,
            payload: IcapRespmodResponsePayload::NoPayload,
            http_req_hdr_len: 0,
        }
    }

    async fn read<R>(
        reader: &mut R,
        max_header_size: usize,
    ) -> Result<RespmodResponse, IcapRespmodParseError>
    where
        R: AsyncBufRead + Unpin,
    {
        let mut line_buf = Vec::<u8>::with_capacity(1024);
        let mut header_size = 0;

        let (found, nr) = reader
            .limited_read_until(b'\n', max_header_size, &mut line_buf)
            .await?;
        if nr == 0 {
            return Err(IcapRespmodParseError::RemoteClosed);
        }
        if !found {
            return if nr < max_header_size {
                Err(IcapRespmodParseError::RemoteClosed)
            } else {
                Err(IcapRespmodParseError::TooLargeHeader(max_header_size))
            };
        }
        header_size += nr;
        let mut rsp = Self::build_from_status_line(&line_buf)?;

        loop {
            if header_size >= max_header_size {
                return Err(IcapRespmodParseError::TooLargeHeader(max_header_size));
            }
            line_buf.clear();
            let max_len = max_header_size - header_size;
            let (found, nr) = reader
                .limited_read_until(b'\n', max_len, &mut line_buf)
                .await?;
            if nr == 0 {
                return Err(IcapRespmodParseError::RemoteClosed);
            }
            if !found {
                return if nr < max_len {
                    Err(IcapRespmodParseError::RemoteClosed)
                } else {
                    Err(IcapRespmodParseError::TooLargeHeader(max_header_size))
                };
            }
            header_size += nr;
            if (line_buf.len() == 1 && line_buf[0] == b'\n')
                || (line_buf.len() == 2 && line_buf[0] == b'\r' && line_buf[1] == b'\n')
            {
                // header end line
                break;
            }

            rsp.parse_header_line(&line_buf)?;
        }

        match rsp.payload {
            IcapRespmodResponsePayload::NoPayload => {}
            IcapRespmodResponsePayload::HttpResponseWithBody(hdr_len)
            | IcapRespmodResponsePayload::HttpResponseWithoutBody(hdr_len) => {
                if hdr_len > max_header_size || rsp.http_req_hdr_len > max_header_size {
                    return Err(IcapRespmodParseError::TooLargeHeader(max_header_size));
                }
                if rsp.http_req_hdr_len > 0 {
                    encapsulated::skip_bytes(reader, rsp.http_req_hdr_len).await?;
                }
            }
        }

        Ok(rsp)
    }

    fn build_from_status_line(line_buf: &[u8]) -> Result<Self, IcapRespmodParseError> {
        let status =
            StatusLine::parse(line_buf).map_err(IcapRespmodParseError::InvalidStatusLine)?;

        let rsp = RespmodResponse::new(status.code, status.message.to_owned());
        Ok(rsp)
    }

    fn parse_header_line(&mut self, line: &[u8]) -> Result<(), IcapRespmodParseError> {
        let header = HeaderLine::parse(line).map_err(IcapRespmodParseError::InvalidHeaderLine)?;

        match header.name.to_lowercase().as_str() {
            "connection" => {
                let value = header.value.to_lowercase();

                for v in value.as_str().split(',') {
                    if v.is_empty() {
                        continue;
                    }

                    match v.trim() {
                        "keep-alive" => {
                            // keep the original value from request
                        }
                        "close" => {
                            self.keep_alive = false;
                        }
                        _ => {} // ignore other custom hop-by-hop headers
                    }
                }
            }
            "encapsulated" => {
                (self.payload, self.http_req_hdr_len) =
                    IcapRespmodResponsePayload::parse(header.value)?;
            }
            _ => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::Duration;

    use crate::IcapMethod;

    const HEADER_TIMEOUT: Duration = Duration::from_secs(5);

    fn config(max_header_size: usize, timeout: Duration) -> IcapServiceConfig {
        let mut config = IcapServiceConfig::new(
            IcapMethod::Respmod,
            url::Url::parse("icap://icap.example/respmod").unwrap(),
        )
        .unwrap();
        config.set_icap_max_header_size(max_header_size);
        config.set_response_header_timeout(timeout);
        config
    }

    #[tokio::test]
    async fn parse_null_body_response() {
        let data = b"ICAP/1.0 204 No Modifications\r\n\
Encapsulated: null-body=0\r\n\
\r\n";
        let mut reader = Cursor::new(&data[..]);
        let rsp = RespmodResponse::parse(&mut reader, &config(8192, HEADER_TIMEOUT))
            .await
            .unwrap();
        assert_eq!(rsp.code, 204);
        assert_eq!(rsp.reason, "No Modifications");
        assert!(rsp.keep_alive);
        assert_eq!(rsp.payload, IcapRespmodResponsePayload::NoPayload);
    }

    #[tokio::test]
    async fn parse_connection_close_and_res_body() {
        let data = b"ICAP/1.0 200 OK\r\n\
Connection: Keep-Alive, close\r\n\
Encapsulated: res-hdr=0, res-body=100\r\n\
\r\n";
        let mut reader = Cursor::new(&data[..]);
        let rsp = RespmodResponse::parse(&mut reader, &config(8192, HEADER_TIMEOUT))
            .await
            .unwrap();
        assert_eq!(rsp.code, 200);
        assert!(!rsp.keep_alive);
        assert_eq!(
            rsp.payload,
            IcapRespmodResponsePayload::HttpResponseWithBody(100)
        );
    }

    #[tokio::test]
    async fn parse_skips_http_request_header() {
        let data = b"ICAP/1.0 200 OK\r\n\
Encapsulated: req-hdr=0, res-hdr=18, res-body=37\r\n\
\r\n\
GET / HTTP/1.1\r\n\r\n\
HTTP/1.1 200 OK\r\n\r\n";
        let mut reader = Cursor::new(&data[..]);
        let rsp = RespmodResponse::parse(&mut reader, &config(8192, HEADER_TIMEOUT))
            .await
            .unwrap();
        assert_eq!(
            rsp.payload,
            IcapRespmodResponsePayload::HttpResponseWithBody(19)
        );
        let pos = reader.position() as usize;
        assert!(data[pos..].starts_with(b"HTTP/1.1 200 OK\r\n"));
    }

    #[tokio::test]
    async fn parse_rejects_too_large_encapsulated_header() {
        let data = b"ICAP/1.0 200 OK\r\nEncapsulated: res-hdr=0, res-body=100000\r\n\r\n";
        let mut reader = Cursor::new(&data[..]);
        match RespmodResponse::parse(&mut reader, &config(8192, HEADER_TIMEOUT)).await {
            Err(IcapRespmodParseError::TooLargeHeader(8192)) => {}
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("expected TooLargeHeader"),
        }
    }

    #[tokio::test]
    async fn parse_rejects_too_large_header() {
        let data = b"ICAP/1.0 200 OK\r\nEncapsulated: null-body=0\r\n\r\n";
        let mut reader = Cursor::new(&data[..]);
        match RespmodResponse::parse(&mut reader, &config(8, HEADER_TIMEOUT)).await {
            Err(IcapRespmodParseError::TooLargeHeader(8)) => {}
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("expected TooLargeHeader"),
        }
    }

    #[tokio::test]
    async fn parse_rejects_remote_closed() {
        let data = b"";
        let mut reader = Cursor::new(&data[..]);
        match RespmodResponse::parse(&mut reader, &config(8192, HEADER_TIMEOUT)).await {
            Err(IcapRespmodParseError::RemoteClosed) => {}
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("expected RemoteClosed"),
        }
    }

    #[tokio::test]
    async fn parse_times_out_when_the_server_stays_silent() {
        let mut reader = PendingReader;
        match RespmodResponse::parse(&mut reader, &config(8192, Duration::from_millis(20))).await {
            Err(IcapRespmodParseError::TimedOut) => {}
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("expected TimedOut"),
        }
    }

    #[tokio::test]
    async fn parse_bypass_turns_a_silent_server_into_204() {
        let mut service = config(8192, Duration::from_millis(20));
        service.set_bypass(true);
        let mut reader = PendingReader;
        let rsp = RespmodResponse::parse(&mut reader, &service).await.unwrap();
        assert_eq!(rsp.code, 204);
        assert_eq!(rsp.reason, "No Modifications");
        assert!(!rsp.keep_alive);
        assert_eq!(rsp.payload, IcapRespmodResponsePayload::NoPayload);
    }

    #[tokio::test]
    async fn parse_bypass_turns_a_closed_connection_into_204() {
        let mut service = config(8192, HEADER_TIMEOUT);
        service.set_bypass(true);
        let mut reader = Cursor::new(b"");
        let rsp = RespmodResponse::parse(&mut reader, &service).await.unwrap();
        assert_eq!(rsp.code, 204);
        assert!(!rsp.keep_alive);
    }

    struct PendingReader;

    impl tokio::io::AsyncRead for PendingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl tokio::io::AsyncBufRead for PendingReader {
        fn poll_fill_buf(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<&[u8]>> {
            std::task::Poll::Pending
        }

        fn consume(self: std::pin::Pin<&mut Self>, _amt: usize) {}
    }
}
