/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::str::FromStr;

use http::{HeaderMap, HeaderName, Response, StatusCode, Version};
use tokio::io::AsyncBufRead;

use vey_io_ext::LimitedBufReadExt;
use vey_types::net::{ConnectionValue, H1HeaderMap, H1HeaderValue};

use super::HttpResponseParseError;
use crate::{HttpHeaderLine, HttpLineParseError, HttpStatusLine};

#[derive(Debug)]
pub struct HttpAdaptedResponse {
    pub version: Version,
    pub status: StatusCode,
    pub reason: String,
    pub headers: H1HeaderMap,
    pub content_length: Option<u64>,
    connection: ConnectionValue,
    bytes_read: usize,
    header_limit: usize,
}

impl HttpAdaptedResponse {
    fn new(version: Version, status: StatusCode, reason: String) -> Self {
        HttpAdaptedResponse {
            version,
            status,
            reason,
            headers: H1HeaderMap::default(),
            content_length: None,
            connection: ConnectionValue::default(),
            bytes_read: 0,
            header_limit: 0,
        }
    }

    /// The encapsulated header ended on its blank line at `header_size`.
    pub fn header_section_finished(&self) -> bool {
        self.bytes_read >= self.header_limit
    }

    /// A following body can only be read when the header fills the encapsulated section.
    pub fn require_header_section_finished(&self) -> Result<(), HttpResponseParseError> {
        self.header_section_finished()
            .ok_or(HttpResponseParseError::HeaderEndedEarly(self.header_limit))
    }

    /// Convert this adapted H1 response into an H2 response head.
    ///
    /// See [`Self::to_h2_headers`] for the headers.
    pub fn to_h2_response(&self) -> Response<()> {
        let mut rsp = Response::new(());
        *rsp.version_mut() = Version::HTTP_2;
        *rsp.status_mut() = self.status;
        *rsp.headers_mut() = self.to_h2_headers();
        rsp
    }

    /// Get the adapted headers for an H2 response.
    ///
    /// Connection-specific headers and headers named on `Connection` are removed.
    /// `Content-Length` is kept when the adapter announced a fixed body.
    pub fn to_h2_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::from(&self.headers);
        for name in self.connection.extra_headers() {
            headers.remove(name);
        }
        crate::header::remove_h2_connection_specific_headers(&mut headers);
        headers
    }

    pub async fn parse<R>(
        reader: &mut R,
        header_size: usize,
    ) -> Result<Self, HttpResponseParseError>
    where
        R: AsyncBufRead + Unpin,
    {
        let mut line_buf = Vec::<u8>::with_capacity(1024);
        let mut read_size: usize = 0;

        let (found, nr) = reader
            .limited_read_until(b'\n', header_size, &mut line_buf)
            .await?;
        if nr == 0 {
            return Err(HttpResponseParseError::RemoteClosed);
        }
        if !found {
            return if nr < header_size {
                Err(HttpResponseParseError::RemoteClosed)
            } else {
                Err(HttpResponseParseError::TooLargeHeader(header_size))
            };
        }
        read_size += nr;

        let mut rsp = HttpAdaptedResponse::build_from_status_line(&line_buf)?;

        loop {
            if read_size >= header_size {
                return Err(HttpResponseParseError::TooLargeHeader(header_size));
            }
            line_buf.clear();
            let max_len = header_size - read_size;
            let (found, nr) = reader
                .limited_read_until(b'\n', max_len, &mut line_buf)
                .await?;
            if nr == 0 {
                return Err(HttpResponseParseError::RemoteClosed);
            }
            if !found {
                return if nr < max_len {
                    Err(HttpResponseParseError::RemoteClosed)
                } else {
                    Err(HttpResponseParseError::TooLargeHeader(header_size))
                };
            }
            read_size += nr;
            if (line_buf.len() == 1 && line_buf[0] == b'\n')
                || (line_buf.len() == 2 && line_buf[0] == b'\r' && line_buf[1] == b'\n')
            {
                // header end line
                break;
            }

            rsp.parse_header_line(&line_buf)?;
        }

        rsp.bytes_read = read_size;
        rsp.header_limit = header_size;
        Ok(rsp)
    }

    fn build_from_status_line(line_buf: &[u8]) -> Result<Self, HttpResponseParseError> {
        let rsp =
            HttpStatusLine::parse(line_buf).map_err(HttpResponseParseError::InvalidStatusLine)?;
        let version = match rsp.version {
            0 => Version::HTTP_10,
            1 => Version::HTTP_11,
            2 => Version::HTTP_2,
            _ => unreachable!(),
        };
        let status = StatusCode::from_u16(rsp.code).map_err(|_| {
            HttpResponseParseError::InvalidStatusLine(HttpLineParseError::InvalidStatusCode)
        })?;

        Ok(HttpAdaptedResponse::new(
            version,
            status,
            rsp.reason.to_owned(),
        ))
    }

    fn parse_header_line(&mut self, line_buf: &[u8]) -> Result<(), HttpResponseParseError> {
        let header =
            HttpHeaderLine::parse(line_buf).map_err(HttpResponseParseError::InvalidHeaderLine)?;
        self.handle_header(header)
    }

    fn handle_header(&mut self, header: HttpHeaderLine) -> Result<(), HttpResponseParseError> {
        let name = HeaderName::from_str(header.name).map_err(|_| {
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderName)
        })?;

        match name.as_str() {
            "connection" => {
                self.connection.parse(header.value.as_bytes());
                return Ok(());
            }
            "keep-alive" => {
                // ignored hop-by-hop options
                return Ok(());
            }
            "content-length" => {
                let content_length = crate::header::parse_content_length(header.value)
                    .ok_or(HttpResponseParseError::InvalidContentLength)?;
                match self.content_length {
                    Some(prev) if prev != content_length => {
                        return Err(HttpResponseParseError::InvalidContentLength);
                    }
                    Some(_) => return Ok(()),
                    None => self.content_length = Some(content_length),
                }
            }
            "transfer-encoding" => {
                if self.version == Version::HTTP_10 {
                    return Err(HttpResponseParseError::TransferEncodingOnHttp10);
                }
                // this will always be chunked encoding
                return Ok(());
            }
            _ => {}
        }

        let mut value = H1HeaderValue::from_str(header.value).map_err(|_| {
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderValue)
        })?;
        value.set_original_name(header.name);
        self.headers.append(name, value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;
    use tokio_test::io::Builder as MockIoBuilder;

    #[tokio::test]
    async fn parse_success() {
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Custom: value\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert_eq!(rsp.version, Version::HTTP_11);
        assert_eq!(rsp.status, StatusCode::OK);
        assert_eq!(rsp.reason, "OK");
        assert_eq!(rsp.content_length, Some(5));
        assert_eq!(rsp.headers.get("x-custom").unwrap().to_str(), "value");
    }

    #[tokio::test]
    async fn http_10_version() {
        let data = b"HTTP/1.0 200 OK\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert_eq!(rsp.version, Version::HTTP_10);
        assert_eq!(rsp.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn http2_version() {
        let data = b"HTTP/2.0 200 OK\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert_eq!(rsp.version, Version::HTTP_2);
        assert_eq!(rsp.status, StatusCode::OK);
        assert_eq!(rsp.reason, "OK");
    }

    #[tokio::test]
    async fn invalid_status_line() {
        let data = b"INVALID/1.1 200 OK\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(
            err,
            HttpResponseParseError::InvalidStatusLine(HttpLineParseError::InvalidVersion)
        );
    }

    #[tokio::test]
    async fn ignore_hop_by_hop_headers() {
        let data = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nContent-Length: 0\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert!(rsp.headers.get("connection").is_none());
        assert!(rsp.headers.get("keep-alive").is_none());
    }

    #[tokio::test]
    async fn invalid_status_code() {
        let data = b"HTTP/1.1 99 Invalid\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(
            err,
            HttpResponseParseError::InvalidStatusLine(HttpLineParseError::InvalidStatusCode)
        );
    }

    #[tokio::test]
    async fn invalid_header_name() {
        let data = b"HTTP/1.1 200 OK\r\nInvalid@Header: value\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(
            err,
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderName)
        );
    }

    #[tokio::test]
    async fn invalid_header_value() {
        let data = b"HTTP/1.1 200 OK\r\nX-Custom: \x00invalid\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(
            err,
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderValue)
        );
    }

    #[tokio::test]
    async fn content_length_parsing() {
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 123\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert_eq!(rsp.content_length, Some(123));
    }

    #[tokio::test]
    async fn invalid_content_length() {
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: invalid\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(err, HttpResponseParseError::InvalidContentLength);

        let data = b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(err, HttpResponseParseError::InvalidContentLength);
    }

    #[tokio::test]
    async fn mismatched_duplicate_content_length_is_rejected() {
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 10\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(err, HttpResponseParseError::InvalidContentLength);
    }

    #[tokio::test]
    async fn identical_duplicate_content_length_keeps_one_header() {
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert_eq!(rsp.content_length, Some(5));
        assert_eq!(rsp.headers.get_all("content-length").iter().count(), 1);
        assert_eq!(rsp.headers.get("content-length").unwrap().to_str(), "5");
    }

    #[tokio::test]
    async fn remote_closed() {
        let data = b"";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(err, HttpResponseParseError::RemoteClosed);

        let data = b"HTTP/1.1 200 OK\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(err, HttpResponseParseError::RemoteClosed);
    }

    #[tokio::test]
    async fn header_too_large() {
        let large_header = vec![b'A'; 1025];
        let mut data = b"HTTP/1.1 200 OK\r\n".to_vec();
        data.extend_from_slice(&large_header);
        data.extend_from_slice(b"\r\n\r\n");

        let mut reader = BufReader::new(MockIoBuilder::new().read(&data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();

        std::assert_matches!(err, HttpResponseParseError::TooLargeHeader(1024));
    }

    #[tokio::test]
    async fn ignore_transfer_encoding() {
        let data = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 1024).await.unwrap();

        assert!(!rsp.headers.contains_key("transfer-encoding"));
    }

    #[tokio::test]
    async fn http10_rejects_chunked_transfer_encoding() {
        let data = b"HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let err = HttpAdaptedResponse::parse(&mut reader, 1024)
            .await
            .unwrap_err();
        std::assert_matches!(err, HttpResponseParseError::TransferEncodingOnHttp10);
    }

    #[tokio::test]
    async fn to_h2_response_sets_http2_and_keeps_end_to_end_headers() {
        let data = b"HTTP/1.1 204 No Content\r\nX-Test: yes\r\nContent-Length: 0\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 4096).await.unwrap();
        let h2 = rsp.to_h2_response();
        assert_eq!(h2.version(), Version::HTTP_2);
        assert_eq!(h2.status(), StatusCode::NO_CONTENT);
        assert_eq!(h2.headers().get("x-test").unwrap(), "yes");
        assert_eq!(h2.headers().get("content-length").unwrap(), "0");
        assert!(h2.headers().get("transfer-encoding").is_none());
        assert!(h2.headers().get("connection").is_none());
    }

    #[tokio::test]
    async fn to_h2_response_drops_headers_listed_on_connection() {
        let data = b"HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            X-A: 1\r\n\
            X-Conn-Token: secret\r\n\
            Connection: keep-alive, x-conn-token\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 4096).await.unwrap();
        assert_eq!(rsp.headers.get("x-conn-token").unwrap().to_str(), "secret");
        let h2 = rsp.to_h2_response();
        assert_eq!(h2.headers().get("x-a").unwrap(), "1");
        assert!(h2.headers().get("x-conn-token").is_none());
        assert!(h2.headers().get("connection").is_none());
    }

    #[tokio::test]
    async fn to_h2_headers_drops_connection_specific_headers() {
        let data = b"HTTP/1.1 200 OK\r\n\
            X-A: 1\r\n\
            Upgrade: websocket\r\n\
            Proxy-Connection: keep-alive\r\n\
            TE: gzip\r\n\r\n";
        let mut reader = BufReader::new(MockIoBuilder::new().read(data).build());
        let rsp = HttpAdaptedResponse::parse(&mut reader, 4096).await.unwrap();
        let headers = rsp.to_h2_headers();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers.get("x-a").unwrap(), "1");
    }

    #[tokio::test]
    async fn blank_line_before_section_end_is_unfinished() {
        let headers = b"HTTP/1.1 200 OK\r\n\r\n";
        let mut data = headers.to_vec();
        data.extend_from_slice(b"LEFTOVER");
        let mut reader = BufReader::new(std::io::Cursor::new(data));
        let rsp = HttpAdaptedResponse::parse(&mut reader, headers.len() + 8)
            .await
            .unwrap();
        assert!(!rsp.header_section_finished());
        let err = rsp.require_header_section_finished().unwrap_err();
        std::assert_matches!(err, HttpResponseParseError::HeaderEndedEarly(_));
        let buffered = tokio::io::AsyncBufReadExt::fill_buf(&mut reader)
            .await
            .unwrap();
        assert_eq!(buffered, b"LEFTOVER");
    }
}
