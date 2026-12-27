/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io::Write;
use std::str::FromStr;

use bytes::BufMut;
use http::{HeaderMap, HeaderName, Method, Response, StatusCode, Version, header};
use tokio::io::AsyncBufRead;

use vey_io_ext::LimitedBufReadExt;
use vey_types::net::http_names;
use vey_types::net::{
    AuthorizationValueParser, ConnectionValue, H1HeaderMap, H1HeaderValue, HttpKnownHeaderName,
    KeepAliveValue, TransferEncodingValue,
};

use super::{HttpAdaptedResponse, HttpResponseParseError};
use crate::{HttpBodyType, HttpHeaderLine, HttpLineParseError, HttpStatusLine};

pub struct HttpForwardRemoteResponse {
    pub version: Version,
    pub code: u16,
    pub reason: String,
    pub end_to_end_headers: H1HeaderMap,
    pub hop_by_hop_headers: H1HeaderMap,
    original_connection_name: HttpKnownHeaderName<http_names::CONNECTION>,
    connection: ConnectionValue,
    origin_header_size: usize,
    keep_alive: bool,
    content_length: u64,
    transfer_encoding: TransferEncodingValue,
    original_transfer_encoding_name: HttpKnownHeaderName<http_names::TRANSFER_ENCODING>,
    has_content_length: bool,
    www_negotiate_auth: bool,
    support_session_based_auth: bool,
}

impl HttpForwardRemoteResponse {
    fn new(version: Version, code: u16, reason: String) -> Self {
        HttpForwardRemoteResponse {
            version,
            code,
            reason,
            end_to_end_headers: H1HeaderMap::default(),
            hop_by_hop_headers: H1HeaderMap::default(),
            original_connection_name: HttpKnownHeaderName::new(),
            connection: ConnectionValue::default(),
            origin_header_size: 0,
            keep_alive: false,
            content_length: 0,
            transfer_encoding: TransferEncodingValue::default(),
            original_transfer_encoding_name: HttpKnownHeaderName::new(),
            has_content_length: false,
            www_negotiate_auth: false,
            support_session_based_auth: false,
        }
    }

    pub fn adapt_with_body(&self, adapted: HttpAdaptedResponse) -> Self {
        let hop_by_hop_headers = self.hop_by_hop_headers.clone();
        match adapted.content_length {
            Some(content_length) => HttpForwardRemoteResponse {
                version: adapted.version,
                code: adapted.status.as_u16(),
                reason: adapted.reason,
                end_to_end_headers: adapted.headers,
                hop_by_hop_headers,
                original_connection_name: self.original_connection_name,
                connection: self.connection.clone(),
                origin_header_size: self.origin_header_size,
                keep_alive: self.keep_alive,
                content_length,
                transfer_encoding: TransferEncodingValue::default(),
                original_transfer_encoding_name: self.original_transfer_encoding_name.cleared(),
                has_content_length: true,
                www_negotiate_auth: self.www_negotiate_auth,
                support_session_based_auth: self.support_session_based_auth,
            },
            None => HttpForwardRemoteResponse {
                version: adapted.version,
                code: adapted.status.as_u16(),
                reason: adapted.reason,
                end_to_end_headers: adapted.headers,
                hop_by_hop_headers,
                original_connection_name: self.original_connection_name,
                connection: self.connection.clone(),
                origin_header_size: self.origin_header_size,
                keep_alive: self.keep_alive,
                content_length: 0,
                transfer_encoding: if self.transfer_encoding.chunked() {
                    self.transfer_encoding
                } else {
                    TransferEncodingValue::CHUNKED
                },
                original_transfer_encoding_name: self
                    .original_transfer_encoding_name
                    .received_or_default(),
                has_content_length: false,
                www_negotiate_auth: self.www_negotiate_auth,
                support_session_based_auth: self.support_session_based_auth,
            },
        }
    }

    pub fn adapt_without_body(&self, adapted: HttpAdaptedResponse) -> Self {
        let hop_by_hop_headers = self.hop_by_hop_headers.clone();
        let mut end_to_end_headers = adapted.headers;
        if let Some(mut v) = end_to_end_headers.remove(header::CONTENT_LENGTH) {
            v.set_static_value("0");
            end_to_end_headers.insert(header::CONTENT_LENGTH, v);
        } else {
            end_to_end_headers.insert(header::CONTENT_LENGTH, H1HeaderValue::from_static("0"));
        }
        HttpForwardRemoteResponse {
            version: adapted.version,
            code: adapted.status.as_u16(),
            reason: adapted.reason,
            end_to_end_headers,
            hop_by_hop_headers,
            original_connection_name: self.original_connection_name,
            connection: self.connection.clone(),
            origin_header_size: self.origin_header_size,
            keep_alive: self.keep_alive,
            content_length: 0,
            transfer_encoding: TransferEncodingValue::default(),
            original_transfer_encoding_name: self.original_transfer_encoding_name.cleared(),
            has_content_length: true,
            www_negotiate_auth: self.www_negotiate_auth,
            support_session_based_auth: self.support_session_based_auth,
        }
    }

    pub fn origin_header_size(&self) -> usize {
        self.origin_header_size
    }

    pub fn keep_alive(&self) -> bool {
        self.keep_alive
    }

    #[inline]
    pub fn keep_alive_header(&self) -> KeepAliveValue {
        self.connection.keep_alive_header()
    }

    pub fn set_no_keep_alive(&mut self) {
        self.connection.clear_keep_alive_header();
        self.keep_alive = false;
    }

    #[inline]
    pub fn www_negotiate_auth(&self) -> bool {
        self.www_negotiate_auth
    }

    pub fn set_session_based_auth(&mut self, enable: bool) {
        self.support_session_based_auth = enable;
    }

    fn expect_no_body(&self, method: &Method) -> bool {
        self.code < 200 || self.code == 204 || self.code == 304 || method.eq(&Method::HEAD)
    }

    pub fn body_type(&self, method: &Method) -> Option<HttpBodyType> {
        // see https://tools.ietf.org/html/rfc7230#section-3.3.1 for the Transfer-Encoding
        // see https://tools.ietf.org/html/rfc7230#section-3.3.2 for the Content-Length
        // see https://datatracker.ietf.org/doc/html/rfc7230#section-3.3.3 for Message Body Length
        if self.expect_no_body(method) {
            None
        } else if self.transfer_encoding.chunked() {
            Some(HttpBodyType::Chunked)
        } else if self.original_transfer_encoding_name.is_received() {
            Some(HttpBodyType::ReadUntilEnd)
        } else if self.has_content_length {
            if self.content_length > 0 {
                Some(HttpBodyType::ContentLength(self.content_length))
            } else {
                None
            }
        } else {
            Some(HttpBodyType::ReadUntilEnd)
        }
    }

    /// Convert this H1 origin response into an H2 response head.
    ///
    /// Hop-by-hop headers (`Connection`, `Transfer-Encoding`, `Keep-Alive`, …)
    /// are not in `end_to_end_headers` and are dropped. Headers named on
    /// `Connection` are also removed. `Content-Length` is kept for fixed-size
    /// bodies; chunked H1 bodies become H2 DATA plus optional trailers (no
    /// `Content-Length`).
    pub fn to_h2_response(&self) -> Response<()> {
        let mut rsp = Response::new(());
        *rsp.version_mut() = Version::HTTP_2;
        *rsp.status_mut() =
            StatusCode::from_u16(self.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut headers = HeaderMap::from(&self.end_to_end_headers);
        for name in self.connection.extra_headers() {
            headers.remove(name);
        }
        *rsp.headers_mut() = headers;
        rsp
    }

    pub async fn parse<R>(
        reader: &mut R,
        method: &Method,
        keep_alive: bool,
        max_header_size: usize,
    ) -> Result<Self, HttpResponseParseError>
    where
        R: AsyncBufRead + Unpin,
    {
        let mut line_buf = Vec::<u8>::with_capacity(1024);
        let mut header_size: usize = 0;

        let (found, nr) = reader
            .limited_read_until(b'\n', max_header_size, &mut line_buf)
            .await?;
        if nr == 0 {
            return Err(HttpResponseParseError::RemoteClosed);
        }
        if !found {
            return if nr < max_header_size {
                Err(HttpResponseParseError::RemoteClosed)
            } else {
                Err(HttpResponseParseError::TooLargeHeader(max_header_size))
            };
        }
        header_size += nr;

        let mut rsp = HttpForwardRemoteResponse::build_from_status_line(line_buf.as_ref())?;

        loop {
            if header_size >= max_header_size {
                return Err(HttpResponseParseError::TooLargeHeader(max_header_size));
            }
            line_buf.clear();
            let max_len = max_header_size - header_size;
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
                    Err(HttpResponseParseError::TooLargeHeader(max_header_size))
                };
            }
            header_size += nr;
            if (line_buf.len() == 1 && line_buf[0] == b'\n')
                || (line_buf.len() == 2 && line_buf[0] == b'\r' && line_buf[1] == b'\n')
            {
                // header end line
                break;
            }

            rsp.parse_header_line(line_buf.as_ref())?;
        }
        rsp.origin_header_size = header_size;

        rsp.post_check_and_fix(method, keep_alive)?;
        Ok(rsp)
    }

    /// do some necessary check and fix
    fn post_check_and_fix(
        &mut self,
        method: &Method,
        request_keep_alive: bool,
    ) -> Result<(), HttpResponseParseError> {
        if self.version == Version::HTTP_10 && self.original_transfer_encoding_name.is_received() {
            return Err(HttpResponseParseError::TransferEncodingOnHttp10);
        }

        self.keep_alive = self.connection.keep_alive(self.version) && request_keep_alive;
        if self.original_transfer_encoding_name.is_received() {
            if self.has_content_length || !self.transfer_encoding.chunked() {
                // TE+CL (rfc9112 §6.1) or non-chunked TE (length is the connection)
                self.keep_alive = false;
            }
        } else if !self.has_content_length && !self.expect_no_body(method) {
            // no TE and no CL: read to end and close
            self.keep_alive = false;
        }

        // Don't move non-standard connection headers to hop-by-hop headers, as we don't support them
        Ok(())
    }

    fn build_from_status_line(line_buf: &[u8]) -> Result<Self, HttpResponseParseError> {
        let rsp =
            HttpStatusLine::parse(line_buf).map_err(HttpResponseParseError::InvalidStatusLine)?;
        let version = match rsp.version {
            0 => Version::HTTP_10,
            1 => Version::HTTP_11,
            2 => return Err(HttpResponseParseError::InvalidVersion(Version::HTTP_2)),
            _ => unreachable!(),
        };

        Ok(HttpForwardRemoteResponse::new(
            version,
            rsp.code,
            rsp.reason.to_owned(),
        ))
    }

    fn parse_header_line(&mut self, line_buf: &[u8]) -> Result<(), HttpResponseParseError> {
        let header =
            HttpHeaderLine::parse(line_buf).map_err(HttpResponseParseError::InvalidHeaderLine)?;
        self.handle_header(header)
    }

    fn insert_hop_by_hop_header(
        &mut self,
        name: HeaderName,
        header: &HttpHeaderLine,
    ) -> Result<(), HttpResponseParseError> {
        let mut value = H1HeaderValue::from_str(header.value).map_err(|_| {
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderValue)
        })?;
        value.set_original_name(header.name);
        self.hop_by_hop_headers.append(name, value);
        Ok(())
    }

    pub fn append_trailer_header(&mut self, name: HeaderName, value: H1HeaderValue) {
        self.end_to_end_headers.append(name, value);
    }

    fn handle_header(&mut self, header: HttpHeaderLine) -> Result<(), HttpResponseParseError> {
        let name = HeaderName::from_str(header.name).map_err(|_| {
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderName)
        })?;

        match name.as_str() {
            "connection" | "proxy-connection" => {
                // proxy-connection is not standard, but at least curl use it
                self.connection.parse(header.value.as_bytes());
                self.original_connection_name.receive(header.name);
                return Ok(());
            }
            "upgrade" => {
                return self.insert_hop_by_hop_header(name, &header);
            }
            "keep-alive" => {
                self.connection
                    .parse_keep_alive(header.name.as_bytes(), header.value.as_bytes());
                return Ok(());
            }
            "transfer-encoding" => {
                self.original_transfer_encoding_name.receive(header.name);
                if self.has_content_length {
                    // delete content-length
                    self.end_to_end_headers.remove(header::CONTENT_LENGTH);
                    self.content_length = 0;
                }

                self.transfer_encoding
                    .parse(header.value.as_bytes())
                    .map_err(HttpResponseParseError::InvalidTransferEncoding)?;
                return Ok(());
            }
            "content-length" => {
                if self.original_transfer_encoding_name.is_received() {
                    self.has_content_length = true;
                    return Ok(());
                }

                let content_length = crate::header::parse_content_length(header.value)
                    .ok_or(HttpResponseParseError::InvalidContentLength)?;

                if self.has_content_length && self.content_length != content_length {
                    return Err(HttpResponseParseError::InvalidContentLength);
                }
                self.has_content_length = true;
                self.content_length = content_length;
            }
            "www-authenticate"
                if AuthorizationValueParser::parse(header.value.as_bytes())
                    .is_some_and(|auth| auth.is_session_based()) =>
            {
                self.www_negotiate_auth = true;
            }
            "proxy-support" => {
                if header.value.to_lowercase() == "session-based-authentication" {
                    self.support_session_based_auth = true;
                }
                return Ok(());
            }
            _ => {}
        }

        let mut value = H1HeaderValue::from_str(header.value).map_err(|_| {
            HttpResponseParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderValue)
        })?;
        value.set_original_name(header.name);
        self.end_to_end_headers.append(name, value);
        Ok(())
    }

    pub fn serialize(&self) -> Vec<u8> {
        const RESERVED_LEN_FOR_EXTRA_HEADERS: usize = 256;
        let mut buf =
            Vec::<u8>::with_capacity(self.origin_header_size + RESERVED_LEN_FOR_EXTRA_HEADERS);
        self.serialize_to(&mut buf);
        buf
    }

    pub fn serialize_to(&self, buf: &mut Vec<u8>) {
        let _ = write!(buf, "{:?} {} {}\r\n", self.version, self.code, self.reason);
        self.end_to_end_headers
            .for_each(|name, value| value.write_to_buf(name, buf));
        if self.support_session_based_auth {
            buf.extend_from_slice(b"Proxy-support: Session-Based-Authentication\r\n");
        }
        self.hop_by_hop_headers
            .for_each(|name, value| value.write_to_buf(name, buf));
        self.transfer_encoding
            .write(&self.original_transfer_encoding_name, buf);

        self.connection
            .write_for_rsp(&self.original_connection_name, self.keep_alive, buf);
        buf.put_slice(b"\r\n");
    }

    pub fn serialize_for_adapter(&self) -> Vec<u8> {
        let mut buf = Vec::<u8>::with_capacity(self.origin_header_size);

        let _ = write!(buf, "{:?} {} {}\r\n", self.version, self.code, self.reason);

        self.end_to_end_headers
            .for_each(|name, value| value.write_to_buf(name, &mut buf));
        if self.support_session_based_auth {
            buf.extend_from_slice(b"Proxy-support: Session-Based-Authentication\r\n");
        }
        buf.put_slice(b"\r\n");
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn read_get() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Date: Fri, 11 Nov 2022 03:22:03 GMT\r\n\
            Content-Type: text/plain; charset=utf-8\r\n\
            Content-Length: 4\r\n\
            Connection: keep-alive\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let method = Method::GET;
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096)
            .await
            .unwrap();
        assert_eq!(rsp.code, 200);
        assert!(rsp.keep_alive());
        assert_eq!(rsp.body_type(&method), Some(HttpBodyType::ContentLength(4)));
    }

    #[tokio::test]
    async fn content_length_rejects_leading_plus() {
        let content = b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let method = Method::GET;
        match HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096).await {
            Err(HttpResponseParseError::InvalidContentLength) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected InvalidContentLength"),
        }
    }

    #[tokio::test]
    async fn read_get_to_end() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Date: Fri, 11 Nov 2022 03:22:03 GMT\r\n\
            Content-Type: text/plain; charset=utf-8\r\n\
            Connection: close\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let method = Method::GET;
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096)
            .await
            .unwrap();
        assert_eq!(rsp.code, 200);
        assert!(!rsp.keep_alive());
        assert_eq!(rsp.body_type(&method), Some(HttpBodyType::ReadUntilEnd));
    }

    #[tokio::test]
    async fn http10_keep_alive_token_and_request_must_agree() {
        let content = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\nConnection: Keep-Alive\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let method = Method::GET;
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096)
            .await
            .unwrap();
        assert!(rsp.keep_alive());

        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, false, 4096)
            .await
            .unwrap();
        assert!(!rsp.keep_alive());

        let content = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096)
            .await
            .unwrap();
        assert!(!rsp.keep_alive());
    }

    #[tokio::test]
    async fn notchunked_is_rejected() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Transfer-Encoding: notchunked\r\n\
            Connection: keep-alive\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let method = Method::GET;
        match HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096).await {
            Err(HttpResponseParseError::InvalidTransferEncoding(_)) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected InvalidTransferEncoding"),
        }
    }

    #[tokio::test]
    async fn http10_rejects_chunked_transfer_encoding() {
        let content = b"HTTP/1.0 200 OK\r\n\
            Transfer-Encoding: chunked\r\n\
            Connection: keep-alive\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        match HttpForwardRemoteResponse::parse(&mut buf_stream, &Method::GET, true, 4096).await {
            Err(HttpResponseParseError::TransferEncodingOnHttp10) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected TransferEncodingOnHttp10"),
        }
    }

    #[tokio::test]
    async fn keep_alive_header_is_parsed_and_serialized() {
        let content = b"HTTP/1.0 200 OK\r\n\
            Content-Length: 0\r\n\
            Connection: Keep-Alive\r\n\
            Keep-Alive: timeout=5, max=1000\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let method = Method::GET;
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096)
            .await
            .unwrap();
        assert!(rsp.keep_alive());
        assert_eq!(
            rsp.keep_alive_header().timeout(),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(rsp.keep_alive_header().max(), Some(1000));
        assert!(
            rsp.end_to_end_headers
                .get(HeaderName::from_static("keep-alive"))
                .is_none()
        );
        assert!(
            rsp.hop_by_hop_headers
                .get(HeaderName::from_static("keep-alive"))
                .is_none()
        );
        let serialized = String::from_utf8(rsp.serialize()).unwrap();
        assert!(serialized.contains("Keep-Alive: timeout=5, max=1000\r\n"));

        let content = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &method, true, 4096)
            .await
            .unwrap();
        assert!(rsp.keep_alive());
        assert!(rsp.keep_alive_header().is_empty());
        let serialized = String::from_utf8(rsp.serialize())
            .unwrap()
            .to_ascii_lowercase();
        assert!(!serialized.contains("keep-alive:"));
    }

    #[tokio::test]
    async fn connection_drops_framing_tokens_and_keeps_content_length() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Content-Length: 4\r\n\
            X-Foo: bar\r\n\
            Connection: keep-alive, content-length, x-foo\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &Method::GET, true, 4096)
            .await
            .unwrap();
        assert_eq!(
            rsp.body_type(&Method::GET),
            Some(HttpBodyType::ContentLength(4))
        );
        let serialized = String::from_utf8(rsp.serialize()).unwrap();
        assert!(serialized.contains("Content-Length: 4\r\n"));
        assert!(serialized.contains("X-Foo: bar\r\n"));
        assert!(serialized.contains("Connection: Keep-Alive, x-foo\r\n"));
        let h2 = rsp.to_h2_response();
        assert_eq!(h2.headers().get("content-length").unwrap(), "4");
        assert!(h2.headers().get("x-foo").is_none());

        let content = b"HTTP/1.1 200 OK\r\n\
            Transfer-Encoding: chunked\r\n\
            Connection: keep-alive, transfer-encoding\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &Method::GET, true, 4096)
            .await
            .unwrap();
        let serialized = String::from_utf8(rsp.serialize()).unwrap();
        assert!(serialized.contains("Transfer-Encoding: chunked\r\n"));
        assert!(serialized.contains("Connection: Keep-Alive\r\n"));
        assert!(
            !serialized
                .to_ascii_lowercase()
                .contains("connection: keep-alive, transfer-encoding")
        );
    }

    #[tokio::test]
    async fn to_h2_response_keeps_content_length_and_drops_hop_by_hop() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Content-Length: 4\r\n\
            X-A: 1\r\n\
            Connection: keep-alive\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &Method::GET, true, 4096)
            .await
            .unwrap();
        let h2 = rsp.to_h2_response();
        assert_eq!(h2.version(), Version::HTTP_2);
        assert_eq!(h2.status(), http::StatusCode::OK);
        assert_eq!(h2.headers().get("x-a").unwrap(), "1");
        assert_eq!(h2.headers().get("content-length").unwrap(), "4");
        assert!(h2.headers().get("connection").is_none());
        assert!(h2.headers().get("transfer-encoding").is_none());
    }

    #[tokio::test]
    async fn to_h2_response_drops_headers_listed_on_connection() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            X-A: 1\r\n\
            X-Conn-Token: secret\r\n\
            Connection: keep-alive, x-conn-token\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &Method::GET, true, 4096)
            .await
            .unwrap();
        assert_eq!(
            rsp.end_to_end_headers
                .get("x-conn-token")
                .unwrap()
                .as_bytes(),
            b"secret"
        );
        let h2 = rsp.to_h2_response();
        assert_eq!(h2.headers().get("x-a").unwrap(), "1");
        assert!(h2.headers().get("x-conn-token").is_none());
        assert!(h2.headers().get("connection").is_none());
    }

    #[tokio::test]
    async fn to_h2_response_chunked_drops_transfer_encoding() {
        let content = b"HTTP/1.1 200 OK\r\n\
            Transfer-Encoding: chunked\r\n\
            X-A: 1\r\n\
            Connection: keep-alive\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let rsp = HttpForwardRemoteResponse::parse(&mut buf_stream, &Method::GET, true, 4096)
            .await
            .unwrap();
        let h2 = rsp.to_h2_response();
        assert_eq!(h2.version(), Version::HTTP_2);
        assert_eq!(h2.headers().get("x-a").unwrap(), "1");
        assert!(h2.headers().get("content-length").is_none());
        assert!(h2.headers().get("transfer-encoding").is_none());
        assert!(h2.headers().get("connection").is_none());
    }
}
