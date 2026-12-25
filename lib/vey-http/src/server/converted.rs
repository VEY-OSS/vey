/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io::Write;
use std::str::FromStr;

use bytes::BufMut;
use http::{HeaderMap, HeaderValue, Method, Request, Uri, Version, header};

use vey_types::net::{AcceptTransferEncodingValue, UpstreamAddr};

use super::{HttpAdaptedRequest, HttpRequestParseError};
use crate::HttpBodyType;

/// HTTP/2 or HTTP/3 request converted to an HTTP/1.1 hop for origin / ICAP.
///
/// Header names stay lowercase. Hop-by-hop headers that HTTP/2 and HTTP/3
/// do not send (`connection`, and `transfer-encoding` when the body is
/// chunked) are synthesized on serialize. A request with no body is
/// header-only: a `trailer` header is ignored and does not select chunked
/// encoding. A body whose length is unknown, or that carries a `trailer`
/// header, is announced as chunked so those trailer fields can be forwarded.
/// Otherwise a body keeps `content-length`.
pub struct HttpConvertedRequest {
    pub version: Version,
    pub method: Method,
    pub uri: Uri,
    pub end_to_end_headers: HeaderMap,
    pub host: UpstreamAddr,
    chunked: bool,
    /// Set when the body is framed by `content-length` rather than chunked.
    content_length: Option<u64>,
    trailers: bool,
    expect_100_continue: bool,
}

impl HttpConvertedRequest {
    /// Convert an HTTP/2 or HTTP/3 request into an HTTP/1.1 hop.
    ///
    /// Pseudo-headers are already in `method` / `uri`. Header names stay
    /// lowercase. `Host` is taken from the header or URI `:authority`. H2/H3
    /// `te` is kept (typically `trailers`) and listed on `connection`.
    /// A request with no body is header-only; its `trailer` header is
    /// ignored. A body is sent as chunked when `content-length` is absent or
    /// a `trailer` header is present, so those trailer fields can be
    /// forwarded. Otherwise `content-length` is kept. `te: trailers` only
    /// means the client accepts response trailers and does not by itself
    /// drop `content-length`.
    pub fn from_request<T>(
        req: &Request<T>,
        has_body: bool,
    ) -> Result<Self, HttpRequestParseError> {
        let mut headers = HeaderMap::new();
        let mut host = None;
        let mut host_received = false;
        let mut trailers = false;
        let mut has_trailer_header = false;
        let mut content_length = None;
        let mut expect_100_continue = false;

        for (name, value) in req.headers() {
            match name.as_str() {
                "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding"
                | "upgrade" | "http2-settings" => continue,
                "content-length" => {
                    let text = value
                        .to_str()
                        .map_err(|_| HttpRequestParseError::InvalidContentLength)?;
                    let parsed = crate::header::parse_content_length(text)
                        .ok_or(HttpRequestParseError::InvalidContentLength)?;
                    if let Some(existing) = content_length {
                        if existing != parsed {
                            return Err(HttpRequestParseError::InvalidContentLength);
                        }
                    } else {
                        content_length = Some(parsed);
                    }
                }
                "te" => {
                    let mut te = AcceptTransferEncodingValue::default();
                    te.parse(value.as_bytes())
                        .map_err(HttpRequestParseError::InvalidAcceptTransferEncoding)?;
                    trailers = te.trailers();
                    continue;
                }
                "trailer" => {
                    has_trailer_header = true;
                }
                "host" => {
                    if host_received {
                        return Err(HttpRequestParseError::InvalidHost);
                    }
                    host_received = true;
                    let host_str = value
                        .to_str()
                        .map_err(|_| HttpRequestParseError::InvalidHost)?;
                    if host_str.is_empty() {
                        continue;
                    }
                    host = Some(
                        UpstreamAddr::from_str(host_str)
                            .map_err(|_| HttpRequestParseError::InvalidHost)?,
                    );
                }
                "expect" if value.as_bytes().eq_ignore_ascii_case(b"100-continue") => {
                    expect_100_continue = true;
                }
                _ => {}
            }

            headers.append(name, value.clone());
        }

        let host = if let Some(host) = host {
            host
        } else if let Some(authority) = req.uri().authority() {
            let host = UpstreamAddr::from_str(authority.as_str())
                .map_err(|_| HttpRequestParseError::InvalidHost)?;
            let hv = HeaderValue::from_str(authority.as_str())
                .map_err(|_| HttpRequestParseError::InvalidHost)?;
            headers.insert(header::HOST, hv);
            host
        } else {
            return Err(HttpRequestParseError::MissedHost);
        };

        if req.method() == Method::CONNECT && has_body {
            return Err(HttpRequestParseError::ConnectRequestWithBody);
        }

        // No body is header-only: Trailer does not select chunked encoding.
        // A body is chunked when its length is unknown, or when a Trailer
        // header is present so those fields can be forwarded.
        // Content-Length and Trailer are copied with the other headers and
        // removed when this request does not use them.
        let chunked = has_body && (has_trailer_header || content_length.is_none());
        if !has_body {
            headers.remove(header::TRAILER);
        }
        let content_length = if chunked || !has_body {
            headers.remove(header::CONTENT_LENGTH);
            None
        } else {
            content_length
        };

        Ok(HttpConvertedRequest {
            version: Version::HTTP_11,
            method: req.method().clone(),
            uri: req.uri().clone(),
            end_to_end_headers: headers,
            host,
            chunked,
            content_length,
            trailers,
            expect_100_continue,
        })
    }

    pub fn adapt_with_body(&self, adapted: HttpAdaptedRequest) -> Self {
        let chunked = adapted.content_length.is_none();
        HttpConvertedRequest {
            version: Version::HTTP_11,
            method: adapted.method,
            uri: adapted.uri,
            end_to_end_headers: HeaderMap::from(adapted.headers),
            host: self.host.clone(),
            chunked,
            content_length: if chunked {
                None
            } else {
                adapted.content_length
            },
            trailers: self.trailers,
            expect_100_continue: self.expect_100_continue,
        }
    }

    pub fn adapt_without_body(&self, adapted: HttpAdaptedRequest) -> Self {
        let mut end_to_end_headers = HeaderMap::from(adapted.headers);
        end_to_end_headers.remove(header::CONTENT_LENGTH);
        HttpConvertedRequest {
            version: Version::HTTP_11,
            method: adapted.method,
            uri: adapted.uri,
            end_to_end_headers,
            host: self.host.clone(),
            chunked: false,
            content_length: None,
            trailers: false,
            expect_100_continue: self.expect_100_continue,
        }
    }

    #[inline]
    pub fn keep_alive(&self) -> bool {
        true
    }

    #[inline]
    pub fn expect_100_continue(&self) -> bool {
        self.expect_100_continue
    }

    #[inline]
    pub fn is_chunked(&self) -> bool {
        self.chunked
    }

    /// The body presence is decided by the HTTP/2 or HTTP/3 stream,
    /// so session based auth does not suppress it as in HTTP/1.
    pub fn body_type(&self) -> Option<HttpBodyType> {
        if self.chunked {
            Some(HttpBodyType::Chunked)
        } else {
            self.content_length.map(HttpBodyType::ContentLength)
        }
    }

    pub fn serialize_for_origin(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256);
        self.write_request_line(&mut buf);
        write_headers(&self.end_to_end_headers, &mut buf);
        if self.chunked {
            buf.put_slice(b"transfer-encoding: chunked\r\n");
        }
        if self.trailers {
            buf.put_slice(b"te: trailers\r\n");
            buf.put_slice(b"connection: keep-alive, te\r\n");
        } else {
            buf.put_slice(b"connection: keep-alive\r\n");
        }
        buf.put_slice(b"\r\n");
        buf
    }

    pub fn serialize_for_adapter(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256);
        self.write_request_line(&mut buf);
        write_headers(&self.end_to_end_headers, &mut buf);
        buf.put_slice(b"\r\n");
        buf
    }

    fn write_request_line(&self, buf: &mut Vec<u8>) {
        if let Some(pa) = self.uri.path_and_query() {
            let _ = write!(buf, "{} {} {:?}\r\n", self.method, pa, self.version);
        } else if self.method == Method::OPTIONS {
            let _ = write!(buf, "OPTIONS * {:?}\r\n", self.version);
        } else {
            let _ = write!(buf, "{} / {:?}\r\n", self.method, self.version);
        }
    }
}

fn write_headers(headers: &HeaderMap, buf: &mut Vec<u8>) {
    for (name, value) in headers {
        buf.put_slice(name.as_ref());
        buf.put_slice(b": ");
        buf.put_slice(value.as_bytes());
        buf.put_slice(b"\r\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_request_synthesizes_connection_and_host() {
        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/v/a")
            .version(Version::HTTP_2)
            .header("accept", "*/*")
            .header("user-agent", "test")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, false).unwrap();
        assert_eq!(converted.version, Version::HTTP_11);
        assert_eq!(converted.method, Method::GET);
        assert!(converted.keep_alive());
        assert!(converted.body_type().is_none());

        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.starts_with("GET /v/a HTTP/1.1\r\n"));
        assert!(origin.contains("host: example.com\r\n"));
        assert!(origin.contains("connection: keep-alive\r\n"));
        assert!(!origin.contains("transfer-encoding"));
        assert!(origin.contains("accept: */*\r\n"));

        let adapter = String::from_utf8(converted.serialize_for_adapter()).unwrap();
        assert!(!adapter.to_ascii_lowercase().contains("connection:"));
        assert!(!adapter.to_ascii_lowercase().contains("transfer-encoding"));
    }

    #[test]
    fn from_request_with_content_length_keeps_it_and_is_not_chunked() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .version(Version::HTTP_2)
            .header("content-length", "6")
            .header("content-type", "text/plain")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, true).unwrap();
        assert_eq!(converted.body_type(), Some(HttpBodyType::ContentLength(6)));

        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("content-length: 6\r\n"));
        assert!(origin.contains("connection: keep-alive\r\n"));
        assert!(!origin.contains("transfer-encoding"));
        assert!(origin.contains("content-type: text/plain\r\n"));

        let adapter = String::from_utf8(converted.serialize_for_adapter()).unwrap();
        assert!(adapter.contains("content-length: 6\r\n"));
        assert!(!adapter.contains("transfer-encoding"));
    }

    #[test]
    fn from_request_without_body_ignores_trailer_and_content_length() {
        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/x")
            .version(Version::HTTP_2)
            .header("content-length", "6")
            .header("trailer", "checksum")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, false).unwrap();
        assert!(converted.body_type().is_none());

        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("connection: keep-alive\r\n"));
        assert!(!origin.contains("transfer-encoding"));
        assert!(!origin.contains("content-length"));
        assert!(!origin.contains("trailer:"));
    }

    #[test]
    fn from_request_content_length_with_trailer_header_is_chunked() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .version(Version::HTTP_2)
            .header("content-length", "6")
            .header("trailer", "checksum")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, true).unwrap();
        assert_eq!(converted.body_type(), Some(HttpBodyType::Chunked));

        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("transfer-encoding: chunked\r\n"));
        assert!(origin.contains("trailer: checksum\r\n"));
        assert!(!origin.contains("content-length"));
    }

    #[test]
    fn from_request_content_length_with_te_trailers_is_not_chunked() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .version(Version::HTTP_2)
            .header("content-length", "6")
            .header("te", "trailers")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, true).unwrap();
        assert_eq!(converted.body_type(), Some(HttpBodyType::ContentLength(6)));

        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("content-length: 6\r\n"));
        assert!(origin.contains("te: trailers\r\n"));
        assert!(!origin.contains("transfer-encoding"));
    }

    #[test]
    fn from_request_rejects_connect_with_body() {
        let req = Request::builder()
            .method("CONNECT")
            .uri("example.com:443")
            .header("content-length", "5")
            .body(())
            .unwrap();
        assert!(matches!(
            HttpConvertedRequest::from_request(&req, true),
            Err(HttpRequestParseError::ConnectRequestWithBody)
        ));
        HttpConvertedRequest::from_request(&req, false).unwrap();
    }

    #[test]
    fn from_request_rejects_invalid_or_mismatched_content_length() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .header("content-length", "nope")
            .body(())
            .unwrap();
        assert!(matches!(
            HttpConvertedRequest::from_request(&req, true),
            Err(HttpRequestParseError::InvalidContentLength)
        ));

        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .header("content-length", "+5")
            .body(())
            .unwrap();
        assert!(matches!(
            HttpConvertedRequest::from_request(&req, true),
            Err(HttpRequestParseError::InvalidContentLength)
        ));

        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .header("content-length", "1")
            .header("content-length", "2")
            .body(())
            .unwrap();
        assert!(matches!(
            HttpConvertedRequest::from_request(&req, true),
            Err(HttpRequestParseError::InvalidContentLength)
        ));
    }

    #[test]
    fn from_request_with_body_and_negotiate_auth_is_chunked() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .version(Version::HTTP_2)
            .header("authorization", "Negotiate YIIB")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, true).unwrap();
        assert_eq!(converted.body_type(), Some(HttpBodyType::Chunked));

        let converted = HttpConvertedRequest::from_request(&req, false).unwrap();
        assert_eq!(converted.body_type(), None);
    }

    #[test]
    fn from_request_te_trailers_listed_on_connection() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/x")
            .version(Version::HTTP_2)
            .header("te", "trailers")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, true).unwrap();
        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("te: trailers\r\n"));
        assert!(origin.contains("transfer-encoding: chunked\r\n"));
        assert!(origin.contains("connection: keep-alive, te\r\n"));
    }

    #[test]
    fn from_request_prefers_host_header() {
        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/x")
            .header("host", "other.example:8080")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, false).unwrap();
        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("host: other.example:8080\r\n"));
        assert!(!origin.contains("host: example.com\r\n"));
    }

    #[test]
    fn from_request_skips_forbidden_hop_by_hop() {
        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/x")
            .header("connection", "close")
            .header("keep-alive", "timeout=5")
            .header("transfer-encoding", "chunked")
            .header("upgrade", "websocket")
            .header("http2-settings", "AAMAAABkAARAAAAAAAIAAAAA")
            .body(())
            .unwrap();
        let converted = HttpConvertedRequest::from_request(&req, false).unwrap();
        assert!(converted.keep_alive());
        assert!(converted.body_type().is_none());

        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(origin.contains("connection: keep-alive\r\n"));
        assert!(!origin.contains("upgrade:"));
        assert!(!origin.contains("transfer-encoding"));
        assert!(!origin.contains("http2-settings"));
        assert!(!origin.contains("keep-alive:"));
    }

    #[test]
    fn from_request_missed_host() {
        let req = Request::builder().method("GET").uri("/x").body(()).unwrap();
        match HttpConvertedRequest::from_request(&req, false) {
            Err(HttpRequestParseError::MissedHost) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected MissedHost"),
        }
    }

    #[test]
    fn from_request_empty_host_blocks_later_host() {
        let req = Request::builder()
            .method("GET")
            .uri("/x")
            .header("host", "")
            .header("host", "app.example")
            .body(())
            .unwrap();
        match HttpConvertedRequest::from_request(&req, false) {
            Err(HttpRequestParseError::InvalidHost) => {}
            Err(err) => panic!("unexpected error {err:?}"),
            Ok(_) => panic!("expected InvalidHost"),
        }
    }

    #[tokio::test]
    async fn adapt_without_body_drops_content_length() {
        let req = Request::builder()
            .method("POST")
            .uri("https://example.com/upload")
            .version(Version::HTTP_2)
            .header("content-length", "5")
            .body(())
            .unwrap();
        let orig = HttpConvertedRequest::from_request(&req, true).unwrap();
        let data = b"POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\n";
        let mut reader =
            tokio::io::BufReader::new(tokio_test::io::Builder::new().read(data).build());
        let adapted = HttpAdaptedRequest::parse(&mut reader, 1024, false)
            .await
            .unwrap();
        let converted = orig.adapt_without_body(adapted);

        assert!(converted.body_type().is_none());
        let origin = String::from_utf8(converted.serialize_for_origin()).unwrap();
        assert!(!origin.contains("content-length"));
    }
}
