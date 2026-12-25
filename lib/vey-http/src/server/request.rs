/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::collections::HashSet;
use std::io::Write;
use std::net::IpAddr;
use std::str::FromStr;

use bytes::BufMut;
use http::{HeaderName, Method, Uri, Version, header};
use tokio::io::AsyncBufRead;

use vey_io_ext::LimitedBufReadExt;
use vey_types::net::http_names;
use vey_types::net::{
    AcceptTransferEncodingValue, AuthorizationValueParser, ConnectionValue, H1HeaderMap,
    H1HeaderValue, Host, HttpAuth, HttpKnownHeaderName, HttpUpgradeToken, KeepAliveValue,
    TransferEncodingValue, UpstreamAddr,
};

use super::{HttpAdaptedRequest, HttpRequestParseError};
use crate::{HttpBodyType, HttpHeaderLine, HttpLineParseError, HttpMethodLine};

pub struct HttpProxyClientRequest {
    pub version: Version,
    pub method: Method,
    pub uri: Uri,
    pub end_to_end_headers: H1HeaderMap,
    pub hop_by_hop_headers: H1HeaderMap,
    pub auth_info: HttpAuth,
    /// the port may be 0
    pub host: Option<UpstreamAddr>,
    original_host_name: HttpKnownHeaderName<http_names::HOST>,
    original_connection_name: HttpKnownHeaderName<http_names::CONNECTION>,
    connection: ConnectionValue,
    origin_header_size: usize,
    upgrade_token: Option<HttpUpgradeToken>,
    keep_alive: bool,
    content_length: u64,
    transfer_encoding: TransferEncodingValue,
    has_content_length: bool,
    expect_100_continue: bool,
    authorization_negotiate: bool,
    accept_transfer_encoding: AcceptTransferEncodingValue,
    original_te_name: HttpKnownHeaderName<http_names::TE>,
    original_transfer_encoding_name: HttpKnownHeaderName<http_names::TRANSFER_ENCODING>,
}

impl HttpProxyClientRequest {
    fn new(method: Method, uri: Uri, version: Version) -> Self {
        HttpProxyClientRequest {
            version,
            method,
            uri,
            end_to_end_headers: H1HeaderMap::default(),
            hop_by_hop_headers: H1HeaderMap::default(),
            auth_info: HttpAuth::None,
            host: None,
            original_host_name: HttpKnownHeaderName::new(),
            original_connection_name: HttpKnownHeaderName::new(),
            connection: ConnectionValue::default(),
            origin_header_size: 0,
            upgrade_token: None,
            keep_alive: false,
            content_length: 0,
            transfer_encoding: TransferEncodingValue::default(),
            has_content_length: false,
            expect_100_continue: false,
            authorization_negotiate: false,
            accept_transfer_encoding: AcceptTransferEncodingValue::default(),
            original_te_name: HttpKnownHeaderName::new(),
            original_transfer_encoding_name: HttpKnownHeaderName::new(),
        }
    }

    pub fn adapt_with_body(&self, adapted: HttpAdaptedRequest) -> Self {
        let hop_by_hop_headers = self.hop_by_hop_headers.clone();
        match adapted.content_length {
            Some(content_length) => HttpProxyClientRequest {
                version: adapted.version,
                method: adapted.method,
                uri: adapted.uri,
                end_to_end_headers: adapted.headers,
                hop_by_hop_headers,
                auth_info: HttpAuth::None,
                host: None,
                original_host_name: HttpKnownHeaderName::new(),
                original_connection_name: self.original_connection_name,
                connection: self.connection.clone(),
                origin_header_size: self.origin_header_size,
                upgrade_token: self.upgrade_token.clone(),
                keep_alive: self.keep_alive,
                content_length,
                transfer_encoding: TransferEncodingValue::default(),
                has_content_length: true,
                expect_100_continue: self.expect_100_continue,
                authorization_negotiate: self.authorization_negotiate,
                accept_transfer_encoding: self.accept_transfer_encoding,
                original_te_name: self.original_te_name,
                original_transfer_encoding_name: self.original_transfer_encoding_name.cleared(),
            },
            None => HttpProxyClientRequest {
                version: adapted.version,
                method: adapted.method,
                uri: adapted.uri,
                end_to_end_headers: adapted.headers,
                hop_by_hop_headers,
                auth_info: HttpAuth::None,
                host: None,
                original_host_name: HttpKnownHeaderName::new(),
                original_connection_name: self.original_connection_name,
                connection: self.connection.clone(),
                origin_header_size: self.origin_header_size,
                upgrade_token: self.upgrade_token.clone(),
                keep_alive: self.keep_alive,
                content_length: 0,
                transfer_encoding: TransferEncodingValue::CHUNKED,
                has_content_length: false,
                expect_100_continue: self.expect_100_continue,
                authorization_negotiate: self.authorization_negotiate,
                accept_transfer_encoding: self.accept_transfer_encoding,
                original_te_name: self.original_te_name,
                original_transfer_encoding_name: self
                    .original_transfer_encoding_name
                    .received_or_default(),
            },
        }
    }

    pub fn adapt_without_body(&self, adapted: HttpAdaptedRequest) -> Self {
        let hop_by_hop_headers = self.hop_by_hop_headers.clone();
        let mut end_to_end_headers = adapted.headers;
        if let Some(mut v) = end_to_end_headers.remove(header::CONTENT_LENGTH) {
            v.set_static_value("0");
            end_to_end_headers.insert(header::CONTENT_LENGTH, v);
        } else {
            end_to_end_headers.insert(header::CONTENT_LENGTH, H1HeaderValue::from_static("0"));
        }
        HttpProxyClientRequest {
            version: adapted.version,
            method: adapted.method,
            uri: adapted.uri,
            end_to_end_headers,
            hop_by_hop_headers,
            auth_info: HttpAuth::None,
            host: None,
            original_host_name: HttpKnownHeaderName::new(),
            original_connection_name: self.original_connection_name,
            connection: self.connection.clone(),
            origin_header_size: self.origin_header_size,
            upgrade_token: self.upgrade_token.clone(),
            keep_alive: self.keep_alive,
            content_length: 0,
            transfer_encoding: TransferEncodingValue::default(),
            has_content_length: true,
            expect_100_continue: self.expect_100_continue,
            authorization_negotiate: self.authorization_negotiate,
            accept_transfer_encoding: self.accept_transfer_encoding,
            original_te_name: self.original_te_name,
            original_transfer_encoding_name: self.original_transfer_encoding_name.cleared(),
        }
    }

    #[inline]
    pub fn origin_header_size(&self) -> usize {
        self.origin_header_size
    }

    #[inline]
    pub fn disable_keep_alive(&mut self) {
        self.keep_alive = false;
    }

    #[inline]
    pub fn keep_alive(&self) -> bool {
        self.keep_alive
    }

    #[inline]
    pub fn authorization_negotiate(&self) -> bool {
        self.authorization_negotiate
    }

    #[inline]
    pub fn keep_alive_header(&self) -> KeepAliveValue {
        self.connection.keep_alive_header()
    }

    fn check_body_type(&self) -> Option<HttpBodyType> {
        if self.transfer_encoding.chunked() {
            Some(HttpBodyType::Chunked)
        } else if self.content_length > 0 {
            Some(HttpBodyType::ContentLength(self.content_length))
        } else {
            None
        }
    }

    pub fn body_type(&self) -> Option<HttpBodyType> {
        if self.authorization_negotiate {
            // RFC 4559: body is only allowed after Negotiate/NTLM auth success
            None
        } else {
            self.check_body_type()
        }
    }

    #[inline]
    pub fn expect_100_continue(&self) -> bool {
        self.expect_100_continue
    }

    pub fn has_auth_info(&self) -> bool {
        !matches!(self.auth_info, HttpAuth::None)
    }

    pub fn pipeline_safe(&self) -> bool {
        if self.authorization_negotiate {
            // pipeline is not needed for Negotiate/NTLM auth request
            return false;
        }
        if matches!(
            &self.method,
            &Method::GET | &Method::HEAD | &Method::PUT | &Method::DELETE | &Method::QUERY
        ) {
            // only pipeline idempotent requests without body
            if self.check_body_type().is_none() {
                // reader should not be sent
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn upgrade_token(&self) -> Option<&HttpUpgradeToken> {
        self.upgrade_token.as_ref()
    }

    #[inline]
    pub fn take_upgrade_token(&mut self) -> Option<HttpUpgradeToken> {
        self.upgrade_token.take()
    }

    #[inline]
    pub fn is_connect(&self) -> bool {
        matches!(self.method, Method::CONNECT)
    }

    pub fn is_local_request(&self, local_names: &HashSet<Host>) -> bool {
        if local_names.is_empty() {
            // no local server name set, treat request without absolute URI as local targeted
            self.uri.scheme().is_none()
        } else {
            self.host
                .as_ref()
                .map(|addr| local_names.contains(addr.host()))
                .unwrap_or(false)
        }
    }

    pub fn set_host(&mut self, host: &UpstreamAddr) {
        let mut new_v = unsafe { H1HeaderValue::from_string_unchecked(host.to_string()) };
        if self.original_host_name.is_received() {
            let name = unsafe { std::str::from_utf8_unchecked(self.original_host_name.as_bytes()) };
            new_v.set_original_name(name);
        }
        self.end_to_end_headers.insert(header::HOST, new_v);
        self.host = Some(host.clone());
    }

    pub fn drop_default_port_in_host(&mut self, default_port: u16) {
        let Some(host) = &self.host else {
            return;
        };
        if host.port() == 0 || host.port() != default_port {
            return;
        }
        let value = match host.host() {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            host => host.to_string(),
        };
        let mut new_v = unsafe { H1HeaderValue::from_string_unchecked(value) };
        if self.original_host_name.is_received() {
            let name = unsafe { std::str::from_utf8_unchecked(self.original_host_name.as_bytes()) };
            new_v.set_original_name(name);
        }
        self.end_to_end_headers.insert(header::HOST, new_v);
    }

    pub async fn parse_basic<R>(
        reader: &mut R,
        max_header_size: usize,
        version: &mut Version,
    ) -> Result<Self, HttpRequestParseError>
    where
        R: AsyncBufRead + Unpin,
    {
        Self::parse(reader, max_header_size, version, |req, name, value| {
            req.append_parsed_header(name, value)
        })
        .await
    }

    pub async fn parse<R, F>(
        reader: &mut R,
        max_header_size: usize,
        version: &mut Version,
        mut parse_more_header: F,
    ) -> Result<Self, HttpRequestParseError>
    where
        R: AsyncBufRead + Unpin,
        F: FnMut(&mut Self, HeaderName, &HttpHeaderLine) -> Result<(), HttpRequestParseError>,
    {
        let mut line_buf = Vec::<u8>::with_capacity(1024);
        let mut header_size: usize = 0;

        let (found, nr) = reader
            .limited_read_until(b'\n', max_header_size, &mut line_buf)
            .await?;
        if nr == 0 {
            return Err(HttpRequestParseError::ClientClosed);
        }
        if !found {
            return if nr < max_header_size {
                Err(HttpRequestParseError::ClientClosed)
            } else {
                Err(HttpRequestParseError::TooLargeHeader(max_header_size))
            };
        }
        header_size += nr;

        let mut req = HttpProxyClientRequest::build_from_method_line(line_buf.as_ref())?;
        *version = req.version; // always set version in case of error

        loop {
            if header_size >= max_header_size {
                return Err(HttpRequestParseError::TooLargeHeader(max_header_size));
            }
            line_buf.clear();
            let max_len = max_header_size - header_size;
            let (found, nr) = reader
                .limited_read_until(b'\n', max_len, &mut line_buf)
                .await?;
            if nr == 0 {
                return Err(HttpRequestParseError::ClientClosed);
            }
            if !found {
                return if nr < max_len {
                    Err(HttpRequestParseError::ClientClosed)
                } else {
                    Err(HttpRequestParseError::TooLargeHeader(max_header_size))
                };
            }
            header_size += nr;
            if (line_buf.len() == 1 && line_buf[0] == b'\n')
                || (line_buf.len() == 2 && line_buf[0] == b'\r' && line_buf[1] == b'\n')
            {
                // header end line
                break;
            }

            req.parse_header_line(line_buf.as_ref(), &mut parse_more_header)?;
        }
        req.origin_header_size = header_size;

        req.post_check_and_fix()?;
        Ok(req)
    }

    /// do some necessary check and fix
    fn post_check_and_fix(&mut self) -> Result<(), HttpRequestParseError> {
        if self.connection.upgrade() {
            if self.has_content_length
                || self.original_transfer_encoding_name.is_received()
                || self.upgrade_token.is_none()
            {
                return Err(HttpRequestParseError::InvalidUpgradeRequest);
            }
        } else if self.upgrade_token.take().is_some() {
            self.hop_by_hop_headers.remove(header::UPGRADE);
        }

        if self.method == Method::CONNECT
            && (self.content_length > 0 || self.original_transfer_encoding_name.is_received())
        {
            return Err(HttpRequestParseError::ConnectRequestWithBody);
        }

        if self.version == Version::HTTP_10 && self.original_transfer_encoding_name.is_received() {
            return Err(HttpRequestParseError::TransferEncodingOnHttp10);
        }

        self.keep_alive = self.connection.keep_alive(self.version);
        if self.original_transfer_encoding_name.is_received() && self.has_content_length {
            self.keep_alive = false; // according to rfc9112 Section 6.1
        }

        // Don't move non-standard connection headers to hop-by-hop headers, as we don't support them

        Ok(())
    }

    fn build_from_method_line(line_buf: &[u8]) -> Result<Self, HttpRequestParseError> {
        let req =
            HttpMethodLine::parse(line_buf).map_err(HttpRequestParseError::InvalidMethodLine)?;

        let version = match req.version {
            0 => Version::HTTP_10,
            1 => Version::HTTP_11,
            2 => return Err(HttpRequestParseError::UnsupportedVersion(Version::HTTP_2)),
            _ => unreachable!(),
        };

        let method = Method::from_str(req.method)
            .map_err(|_| HttpRequestParseError::UnsupportedMethod(req.method.to_owned()))?;
        let uri =
            Uri::from_str(req.uri).map_err(|_| HttpRequestParseError::InvalidRequestTarget)?;
        Ok(HttpProxyClientRequest::new(method, uri, version))
    }

    fn parse_header_line<F>(
        &mut self,
        line_buf: &[u8],
        parse_more_header: &mut F,
    ) -> Result<(), HttpRequestParseError>
    where
        F: FnMut(&mut Self, HeaderName, &HttpHeaderLine) -> Result<(), HttpRequestParseError>,
    {
        let header =
            HttpHeaderLine::parse(line_buf).map_err(HttpRequestParseError::InvalidHeaderLine)?;
        self.handle_header(header, parse_more_header)
    }

    pub fn parse_header_authorization(&mut self, value: &str) -> Result<(), HttpRequestParseError> {
        let Some(parsed) = AuthorizationValueParser::parse(value.as_bytes()) else {
            return Err(HttpRequestParseError::UnsupportedAuthorization);
        };
        self.auth_info = HttpAuth::from_authorization(&parsed)
            .map_err(|_| HttpRequestParseError::UnsupportedAuthorization)?;
        Ok(())
    }

    pub fn parse_header_connection(
        &mut self,
        header: &HttpHeaderLine,
    ) -> Result<(), HttpRequestParseError> {
        self.connection.parse(header.value.as_bytes());
        if self.connection.upgrade() && self.method != Method::GET {
            return Err(HttpRequestParseError::InvalidUpgradeRequest);
        }
        self.original_connection_name.receive(header.name);
        Ok(())
    }

    pub fn append_parsed_header(
        &mut self,
        name: HeaderName,
        header: &HttpHeaderLine,
    ) -> Result<(), HttpRequestParseError> {
        let mut value = H1HeaderValue::from_str(header.value).map_err(|_| {
            HttpRequestParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderValue)
        })?;
        value.set_original_name(header.name);
        self.end_to_end_headers.append(name, value);
        Ok(())
    }

    fn insert_hop_by_hop_header(
        &mut self,
        name: HeaderName,
        header: &HttpHeaderLine,
    ) -> Result<(), HttpRequestParseError> {
        let mut value = H1HeaderValue::from_str(header.value).map_err(|_| {
            HttpRequestParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderValue)
        })?;
        value.set_original_name(header.name);
        self.hop_by_hop_headers.append(name, value);
        Ok(())
    }

    fn handle_header<F>(
        &mut self,
        header: HttpHeaderLine,
        parse_more_header: &mut F,
    ) -> Result<(), HttpRequestParseError>
    where
        F: FnMut(&mut Self, HeaderName, &HttpHeaderLine) -> Result<(), HttpRequestParseError>,
    {
        let name = HeaderName::from_str(header.name).map_err(|_| {
            HttpRequestParseError::InvalidHeaderLine(HttpLineParseError::InvalidHeaderName)
        })?;

        match name.as_str() {
            "host" => {
                if self.original_host_name.is_received() {
                    return Err(HttpRequestParseError::InvalidHost);
                }
                self.original_host_name.receive(header.name);
                if !header.value.is_empty() {
                    let host = UpstreamAddr::from_str(header.value)
                        .map_err(|_| HttpRequestParseError::InvalidHost)?;
                    // we didn't set the default port here, as we didn't know the server port
                    self.host = Some(host);
                }
            }
            "connection" => return self.parse_header_connection(&header),
            "keep-alive" => {
                self.connection
                    .parse_keep_alive(header.name.as_bytes(), header.value.as_bytes());
                return Ok(());
            }
            "te" => {
                self.accept_transfer_encoding
                    .parse(header.value.as_bytes())
                    .map_err(HttpRequestParseError::InvalidAcceptTransferEncoding)?;
                self.original_te_name.receive(header.name);
                return Ok(());
            }
            "upgrade" => {
                if self.upgrade_token.is_some() {
                    return Err(HttpRequestParseError::InvalidUpgradeRequest);
                }
                let upgrade_token = HttpUpgradeToken::from_str(header.value)
                    .map_err(|_| HttpRequestParseError::InvalidUpgradeRequest)?;
                self.upgrade_token = Some(upgrade_token);
                return self.insert_hop_by_hop_header(name, &header);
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
                    .map_err(HttpRequestParseError::InvalidTransferEncoding)?;
                if self.transfer_encoding.body_compressed() {
                    return Err(HttpRequestParseError::UnsupportedTransferEncoding);
                }
                if !self.transfer_encoding.chunked() {
                    return Err(HttpRequestParseError::NotChunkedTransferEncoding);
                }
                return Ok(());
            }
            "content-length" => {
                if self.original_transfer_encoding_name.is_received() {
                    self.has_content_length = true;
                    return Ok(());
                }

                let content_length = crate::header::parse_content_length(header.value)
                    .ok_or(HttpRequestParseError::InvalidContentLength)?;

                if self.has_content_length && self.content_length != content_length {
                    return Err(HttpRequestParseError::InvalidContentLength);
                }
                self.has_content_length = true;
                self.content_length = content_length;
            }
            "expect" if header.value.eq_ignore_ascii_case("100-continue") => {
                self.expect_100_continue = true;
            }
            "authorization"
                if AuthorizationValueParser::parse(header.value.as_bytes())
                    .is_some_and(|auth| auth.is_session_based()) =>
            {
                self.authorization_negotiate = true;
            }
            _ => {}
        }

        parse_more_header(self, name, &header)
    }

    pub fn serialize_for_origin(&self) -> Vec<u8> {
        const RESERVED_LEN_FOR_EXTRA_HEADERS: usize = 256;
        let mut buf =
            Vec::<u8>::with_capacity(self.origin_header_size + RESERVED_LEN_FOR_EXTRA_HEADERS);
        if let Some(pa) = self.uri.path_and_query() {
            let _ = write!(buf, "{} {} {:?}\r\n", self.method, pa, self.version);
        } else if self.method.eq(&Method::OPTIONS) {
            let _ = write!(buf, "OPTIONS * {:?}\r\n", self.version);
        } else {
            let _ = write!(buf, "{} / {:?}\r\n", self.method, self.version);
        }
        self.end_to_end_headers
            .for_each(|name, value| value.write_to_buf(name, &mut buf));
        self.hop_by_hop_headers
            .for_each(|name, value| value.write_to_buf(name, &mut buf));
        self.write_te_header(&mut buf);
        self.write_connection_header(&mut buf);
        buf.put_slice(b"\r\n");
        buf
    }

    pub fn partial_serialize_for_proxy(
        &self,
        upstream: &UpstreamAddr,
        reserve_size: usize,
    ) -> Vec<u8> {
        let mut buf = Vec::<u8>::with_capacity(self.origin_header_size + reserve_size);
        let scheme = self.uri.scheme_str().unwrap_or("http");
        if let Some(pa) = self.uri.path_and_query() {
            let _ = write!(
                buf,
                "{} {}://{}{} {:?}\r\n",
                self.method, scheme, upstream, pa, self.version
            );
        } else {
            let _ = write!(buf, "{} / {:?}\r\n", self.method, self.version);
        }
        self.end_to_end_headers
            .for_each(|name, value| value.write_to_buf(name, &mut buf));
        self.hop_by_hop_headers
            .for_each(|name, value| value.write_to_buf(name, &mut buf));
        self.write_te_header(&mut buf);
        self.write_connection_header(&mut buf);
        buf
    }

    fn write_connection_header(&self, buf: &mut Vec<u8>) {
        let te = if self.accept_transfer_encoding.trailers() {
            Some(self.original_te_name.as_bytes())
        } else {
            None
        };
        self.connection
            .write_for_req(&self.original_connection_name, self.keep_alive, te, buf);
    }

    fn write_te_header(&self, buf: &mut Vec<u8>) {
        self.transfer_encoding
            .write_chunked(&self.original_transfer_encoding_name, buf);
        self.accept_transfer_encoding
            .write_trailers(&self.original_te_name, buf);
    }

    pub fn serialize_for_adapter(&self) -> Vec<u8> {
        let mut buf = Vec::<u8>::with_capacity(self.origin_header_size);
        if let Some(pa) = self.uri.path_and_query() {
            let _ = write!(buf, "{} {} {:?}\r\n", self.method, pa, self.version);
        } else if self.method.eq(&Method::OPTIONS) {
            let _ = write!(buf, "OPTIONS * {:?}\r\n", self.version);
        } else {
            let _ = write!(buf, "{} / {:?}\r\n", self.method, self.version);
        }
        self.end_to_end_headers
            .for_each(|name, value| value.write_to_buf(name, &mut buf));
        buf.put_slice(b"\r\n");
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    fn parse_more_header(
        req: &mut HttpProxyClientRequest,
        name: HeaderName,
        value: &HttpHeaderLine,
    ) -> Result<(), HttpRequestParseError> {
        req.append_parsed_header(name, value)?;
        Ok(())
    }

    #[tokio::test]
    async fn read_get() {
        let content = b"GET http://example.com/v/a/x HTTP/1.1\r\n\
            Host: example.com\r\n\
            Connection: Keep-Alive\r\n\
            Accept-Language: en-us,en;q=0.5\r\n\
            Accept-Encoding: gzip, deflate\r\n\
            Accept: */*\r\n\
            User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like G\
            ecko) Chrome/72.0.3611.2 Safari/537.36\r\n\
            Accept-Charset: ISO-8859-1,utf-8;q=0.7,*;q=0.7\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut version = Version::HTTP_11;
        let request =
            HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header)
                .await
                .unwrap();
        assert_eq!(request.method, &Method::GET);
        assert!(request.keep_alive());
        assert!(request.body_type().is_none());

        let result =
            HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header)
                .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn connection_close() {
        let content = b"GET http://api.example.com/v1/files?api_key=abcd&ids=xyz HTTP/1.1\r\n\
            Accept: application/json, text/plain, */*\r\n\
            User-Agent: axios/0.21.1\r\n\
            host: api.giphy.com\r\n\
            Connection: close\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut version = Version::HTTP_11;
        let request =
            HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header)
                .await
                .unwrap();
        assert!(!request.keep_alive());
    }

    #[tokio::test]
    async fn read_http11_masque_connect_udp() {
        let content = b"GET /.well-known/masque/udp/target.example.com/443/ HTTP/1.1\r\n\
            Host: proxy.example.com\r\n\
            Connection: Upgrade\r\n\
            Upgrade: connect-udp\r\n\
            Capsule-Protocol: ?1\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut version = Version::HTTP_11;
        let request =
            HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header)
                .await
                .unwrap();

        assert_eq!(request.version, Version::HTTP_11);
        assert_eq!(version, Version::HTTP_11);
        assert_eq!(request.method, Method::GET);
        assert_eq!(
            request.uri,
            Uri::from_static("/.well-known/masque/udp/target.example.com/443/")
        );
        assert!(request.keep_alive());
        assert!(request.body_type().is_none());
        assert_eq!(request.upgrade_token(), Some(&HttpUpgradeToken::ConnectUdp));
        let host = request.host.as_ref().unwrap();
        assert_eq!(host.host_str(), "proxy.example.com");
        assert_eq!(host.port(), 0);
        assert_eq!(
            request
                .hop_by_hop_headers
                .get(header::UPGRADE)
                .map(|v| v.to_str()),
            Some("connect-udp")
        );
        assert_eq!(
            request
                .end_to_end_headers
                .get(HeaderName::from_static("capsule-protocol"))
                .map(|v| v.to_str()),
            Some("?1")
        );
    }

    async fn parse_req(content: &[u8]) -> Result<HttpProxyClientRequest, HttpRequestParseError> {
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut version = Version::HTTP_11;
        HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header).await
    }

    #[tokio::test]
    async fn transfer_encoding_last_coding_must_be_chunked() {
        let ok = parse_req(
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: identity, chunked\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(ok.body_type(), Some(HttpBodyType::Chunked));
        assert!(
            ok.hop_by_hop_headers
                .get(header::TRANSFER_ENCODING)
                .is_none()
        );
        let origin = String::from_utf8(ok.serialize_for_origin()).unwrap();
        assert!(origin.contains("Transfer-Encoding: chunked\r\n"));

        let ok = parse_req(
            b"POST /x HTTP/1.1\r\nHost: example.com\r\ntransfer-encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
        let origin = String::from_utf8(ok.serialize_for_origin()).unwrap();
        assert!(origin.contains("transfer-encoding: chunked\r\n"));

        for te in ["notchunked", "foochunked", "chunked, gzip"] {
            let content =
                format!("POST /x HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: {te}\r\n\r\n");
            match parse_req(content.as_bytes()).await {
                Err(HttpRequestParseError::InvalidTransferEncoding(_)) => {}
                Err(err) => panic!("{te}: unexpected error {err:?}"),
                Ok(_) => panic!("{te}: expected InvalidTransferEncoding"),
            }
        }

        match parse_req(
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: identity\r\n\r\n",
        )
        .await
        {
            Err(HttpRequestParseError::NotChunkedTransferEncoding) => {}
            Err(err) => panic!("identity: unexpected error {err:?}"),
            Ok(_) => panic!("identity: expected NotChunkedTransferEncoding"),
        }

        for te in ["gzip", "gzip, chunked", "deflate, chunked"] {
            let content =
                format!("POST /x HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: {te}\r\n\r\n");
            match parse_req(content.as_bytes()).await {
                Err(HttpRequestParseError::UnsupportedTransferEncoding) => {}
                Err(err) => panic!("{te}: unexpected error {err:?}"),
                Ok(_) => panic!("{te}: expected UnsupportedTransferEncoding"),
            }
        }
    }

    #[tokio::test]
    async fn http10_rejects_chunked_transfer_encoding() {
        match parse_req(
            b"POST /x HTTP/1.0\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
        )
        .await
        {
            Err(HttpRequestParseError::TransferEncodingOnHttp10) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected TransferEncodingOnHttp10"),
        }
    }

    #[tokio::test]
    async fn connect_rejects_body() {
        match parse_req(
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nContent-Length: 5\r\n\r\n",
        )
        .await
        {
            Err(HttpRequestParseError::ConnectRequestWithBody) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected ConnectRequestWithBody"),
        }

        match parse_req(
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        {
            Err(HttpRequestParseError::ConnectRequestWithBody) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected ConnectRequestWithBody"),
        }

        parse_req(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn content_length_rejects_leading_plus() {
        match parse_req(b"POST /x HTTP/1.1\r\nHost: example.com\r\nContent-Length: +5\r\n\r\n")
            .await
        {
            Err(HttpRequestParseError::InvalidContentLength) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected InvalidContentLength"),
        }
    }

    #[tokio::test]
    async fn expect_100_continue_is_case_insensitive() {
        for value in ["100-continue", "100-Continue", "100-CONTINUE"] {
            let content = format!(
                "POST /x HTTP/1.1\r\nHost: example.com\r\nExpect: {value}\r\nContent-Length: 1\r\n\r\n"
            );
            let req = parse_req(content.as_bytes()).await.unwrap();
            assert!(req.expect_100_continue(), "{value}");
        }

        let req = parse_req(
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nExpect: something-else\r\nContent-Length: 1\r\n\r\n",
        )
        .await
        .unwrap();
        assert!(!req.expect_100_continue());
    }

    #[tokio::test]
    async fn multiple_connection_headers_are_merged() {
        let req = parse_req(
            b"GET /x HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\nConnection: keep-alive\r\n\r\n",
        )
        .await
        .unwrap();
        assert!(!req.keep_alive());

        let req = parse_req(
            b"GET /x HTTP/1.0\r\nHost: example.com\r\nConnection: keep-alive\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await
        .unwrap();
        assert!(req.keep_alive());
        assert_eq!(req.upgrade_token(), Some(&HttpUpgradeToken::Websocket));
    }

    #[tokio::test]
    async fn te_and_content_length_closes_after_connection() {
        for content in [
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nContent-Length: 6\r\nTransfer-Encoding: chunked\r\nConnection: Keep-Alive\r\n\r\n".as_slice(),
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\nContent-Length: 6\r\nConnection: Keep-Alive\r\n\r\n".as_slice(),
        ] {
            let req = parse_req(content).await.unwrap();
            assert!(!req.keep_alive());
            assert_eq!(req.body_type(), Some(HttpBodyType::Chunked));
        }
    }

    #[tokio::test]
    async fn te_header_keeps_only_trailers() {
        let req =
            parse_req(b"GET /x HTTP/1.1\r\nHost: example.com\r\nTE: gzip, trailers;q=1.0\r\n\r\n")
                .await
                .unwrap();
        assert!(req.hop_by_hop_headers.get(header::TE).is_none());
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("TE: trailers\r\n"));

        let req = parse_req(b"GET /x HTTP/1.1\r\nHost: example.com\r\nte: gzip, trailers\r\n\r\n")
            .await
            .unwrap();
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("te: trailers\r\n"));

        let req = parse_req(b"GET /x HTTP/1.1\r\nHost: example.com\r\nTE: deflate\r\n\r\n")
            .await
            .unwrap();
        assert!(req.hop_by_hop_headers.get(header::TE).is_none());
        let origin = String::from_utf8(req.serialize_for_origin())
            .unwrap()
            .to_ascii_lowercase();
        assert!(!origin.contains("\nte:"));

        let req = parse_req(
            b"GET /x HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, TE\r\n\r\n",
        )
        .await
        .unwrap();
        let origin = String::from_utf8(req.serialize_for_origin())
            .unwrap()
            .to_ascii_lowercase();
        assert!(origin.contains("connection: keep-alive\r\n"));
        assert!(!origin.contains("\nte:"));

        let req = parse_req(
            b"GET /x HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, TE\r\nTE: trailers\r\n\r\n",
        )
        .await
        .unwrap();
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("TE: trailers\r\n"));
        assert!(origin.contains("Connection: Keep-Alive, TE\r\n"));

        match parse_req(b"GET /x HTTP/1.1\r\nHost: example.com\r\nTE: nottrailers\r\n\r\n").await {
            Err(HttpRequestParseError::InvalidAcceptTransferEncoding(_)) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected InvalidAcceptTransferEncoding"),
        }
    }

    #[tokio::test]
    async fn connection_drops_framing_and_host_tokens() {
        let req = parse_req(
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\nConnection: keep-alive, content-length, host, x-foo\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(req.body_type(), Some(HttpBodyType::ContentLength(5)));
        assert_eq!(
            req.end_to_end_headers
                .get(header::CONTENT_LENGTH)
                .map(|v| v.to_str()),
            Some("5")
        );
        assert_eq!(
            req.end_to_end_headers.get(header::HOST).map(|v| v.to_str()),
            Some("example.com")
        );
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("Content-Length: 5\r\n"));
        assert!(origin.contains("Host: example.com\r\n"));
        assert!(origin.contains("Connection: Keep-Alive, x-foo\r\n"));
        assert!(
            !origin
                .to_ascii_lowercase()
                .contains("connection: keep-alive, content-length")
        );
        assert!(!origin.to_ascii_lowercase().contains(", host"));

        let req = parse_req(
            b"POST /x HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive, transfer-encoding\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(req.body_type(), Some(HttpBodyType::Chunked));
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("Transfer-Encoding: chunked\r\n"));
        assert!(origin.contains("Connection: Keep-Alive\r\n"));
        assert!(
            !origin
                .to_ascii_lowercase()
                .contains("connection: keep-alive, transfer-encoding")
        );
    }

    #[tokio::test]
    async fn keep_alive_header_is_parsed_and_serialized() {
        let req = parse_req(
            b"GET /x HTTP/1.0\r\nHost: example.com\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5, max=1000\r\n\r\n",
        )
        .await
        .unwrap();
        assert!(req.keep_alive());
        assert_eq!(
            req.keep_alive_header().timeout(),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(req.keep_alive_header().max(), Some(1000));
        assert!(
            req.end_to_end_headers
                .get(HeaderName::from_static("keep-alive"))
                .is_none()
        );
        assert!(
            req.hop_by_hop_headers
                .get(HeaderName::from_static("keep-alive"))
                .is_none()
        );
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("Keep-Alive: timeout=5, max=1000\r\n"));

        let req = parse_req(b"GET /x HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .unwrap();
        assert!(req.keep_alive());
        assert!(req.keep_alive_header().is_empty());
        let origin = String::from_utf8(req.serialize_for_origin())
            .unwrap()
            .to_ascii_lowercase();
        assert!(!origin.contains("keep-alive:"));
    }

    #[tokio::test]
    async fn drop_default_port_hostname() {
        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: example.com:80\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "example.com");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHoSt: example.com:80\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "example.com");
        assert_eq!(
            req.end_to_end_headers
                .get(header::HOST)
                .unwrap()
                .original_name(),
            Some("HoSt")
        );

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: 1.2.3.4:80\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "1.2.3.4");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: example.com:8080\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "example.com:8080");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "example.com");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHoSt: example.com\r\n\r\n")
            .await
            .unwrap();
        req.set_host(&UpstreamAddr::from_str("example.com:80").unwrap());
        assert_eq!(host_header(&req), "example.com:80");
        assert_eq!(
            req.end_to_end_headers
                .get(header::HOST)
                .unwrap()
                .original_name(),
            Some("HoSt")
        );
    }

    #[tokio::test]
    async fn drop_default_port_ipv6() {
        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: [2001:db8::1]:80\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "[2001:db8::1]");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: [2001:db8::1]:443\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(443);
        assert_eq!(host_header(&req), "[2001:db8::1]");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: [2001:db8::1]:8080\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "[2001:db8::1]:8080");

        let mut req = parse_req(b"GET /x HTTP/1.1\r\nHost: [2001:db8::1]\r\n\r\n")
            .await
            .unwrap();
        req.drop_default_port_in_host(80);
        assert_eq!(host_header(&req), "[2001:db8::1]");
    }

    fn host_header(req: &HttpProxyClientRequest) -> &str {
        req.end_to_end_headers.get(header::HOST).unwrap().to_str()
    }

    #[tokio::test]
    async fn empty_host_blocks_later_host() {
        let content = b"GET http://example.com/ HTTP/1.1\r\n\
            Host:\r\n\
            Host: app.example\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut version = Version::HTTP_11;
        let result =
            HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header)
                .await;
        assert!(matches!(result, Err(HttpRequestParseError::InvalidHost)));
    }

    #[tokio::test]
    async fn duplicate_non_empty_host_is_rejected() {
        let content = b"GET http://example.com/ HTTP/1.1\r\n\
            Host: example.com\r\n\
            Host: app.example\r\n\r\n";
        let stream = tokio_test::io::Builder::new().read(content).build();
        let mut buf_stream = BufReader::new(stream);
        let mut version = Version::HTTP_11;
        let result =
            HttpProxyClientRequest::parse(&mut buf_stream, 4096, &mut version, parse_more_header)
                .await;
        assert!(matches!(result, Err(HttpRequestParseError::InvalidHost)));
    }

    #[tokio::test]
    async fn adapt_without_body_rewrites_content_length_to_zero() {
        let orig =
            parse_req(b"POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\n")
                .await
                .unwrap();
        let data = b"POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\n";
        let mut reader = BufReader::new(tokio_test::io::Builder::new().read(data).build());
        let adapted = HttpAdaptedRequest::parse(&mut reader, 1024, false)
            .await
            .unwrap();
        let req = orig.adapt_without_body(adapted);

        assert!(req.body_type().is_none());
        assert_eq!(
            req.end_to_end_headers
                .get(header::CONTENT_LENGTH)
                .map(|v| v.to_str()),
            Some("0")
        );
        let origin = String::from_utf8(req.serialize_for_origin()).unwrap();
        assert!(origin.contains("Content-Length: 0\r\n"));
        assert!(!origin.contains("Content-Length: 5\r\n"));
    }
}
