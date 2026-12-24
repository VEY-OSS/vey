/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io::Write;
use std::str::FromStr;

use bytes::BufMut;
use http::uri::Authority;
use http::{HeaderMap, Method, Request, Uri, header};

use vey_http::server::HttpAdaptedRequest;
use vey_types::net::{Host, UpstreamAddr};

pub trait RequestExt {
    fn serialize_for_adapter(&self) -> Vec<u8>;
    fn adapt_to(self, other: &HttpAdaptedRequest) -> Self;
    fn clone_header(&self) -> Request<()>;
    fn host(&self) -> Option<Host>;
}

impl<T> RequestExt for Request<T> {
    fn serialize_for_adapter(&self) -> Vec<u8> {
        let mut buf = Vec::<u8>::with_capacity(1024);
        let method = self.method();
        let uri = self.uri();
        if method.eq(&Method::CONNECT)
            && uri.path_and_query().is_none()
            && let Some(authority) = uri.authority()
        {
            let _ = write!(buf, "CONNECT {authority} HTTP/1.1\r\n");
        } else if let Some(pa) = uri.path_and_query() {
            let _ = write!(buf, "{method} {pa} HTTP/1.1\r\n");
        } else if method.eq(&Method::OPTIONS) {
            buf.extend_from_slice(b"OPTIONS * HTTP/1.1\r\n");
        } else {
            let _ = write!(buf, "{method} / HTTP/1.1\r\n");
        }
        for (name, value) in self.headers() {
            if matches!(name, &header::TE) {
                // skip hop-by-hop headers
                continue;
            }
            buf.put_slice(name.as_ref());
            buf.put_slice(b": ");
            buf.put_slice(value.as_bytes());
            buf.put_slice(b"\r\n");
        }
        if !self.headers().contains_key(header::HOST)
            && let Some(authority) = uri.authority()
        {
            buf.put_slice(b"Host: ");
            buf.put_slice(authority.as_str().as_bytes());
            buf.put_slice(b"\r\n");
        }
        buf.put_slice(b"\r\n");
        buf
    }

    fn adapt_to(self, other: &HttpAdaptedRequest) -> Self {
        let mut headers = HeaderMap::from(&other.headers);
        vey_http::header::remove_h2_connection_specific_headers(&mut headers);
        // add hop-by-hop headers
        if let Some(v) = self.headers().get(header::TE) {
            headers.insert(header::TE, v.into());
        }
        let (mut parts, body) = self.into_parts();
        parts.method = other.method.clone();
        let mut uri_parts = other.uri.clone().into_parts();
        if uri_parts.scheme.is_none() {
            uri_parts.scheme = parts.uri.scheme().cloned();
        }
        if let Some(host) = headers.remove(header::HOST) {
            // we should always remove the Host header to be compatible with Google,
            // but let's keep the same as client behaviour here
            if parts.headers.contains_key(header::HOST) {
                headers.insert(header::HOST, host.clone());
            }
            if uri_parts.authority.is_none()
                && let Ok(authority) = Authority::from_maybe_shared(host.clone())
            {
                //update the authority field
                uri_parts.authority = Some(authority);
            }
        }
        if uri_parts.authority.is_none() {
            uri_parts.authority = parts.uri.authority().cloned();
        }
        if let Ok(new_uri) = Uri::from_parts(uri_parts) {
            parts.uri = new_uri;
        }
        // keep old version
        parts.headers = headers;
        Request::from_parts(parts, body)
    }

    fn clone_header(&self) -> Request<()> {
        let (mut parts, _) = Request::new(()).into_parts();
        parts.method = self.method().clone();
        parts.uri = self.uri().clone();
        parts.version = self.version();
        parts.headers = self.headers().clone();
        Request::from_parts(parts, ())
    }

    fn host(&self) -> Option<Host> {
        // :authority is carried on the URI. Host is only a fallback when that is absent.
        if let Some(host) = self.uri().host().and_then(|h| Host::from_str(h).ok()) {
            return Some(host);
        }
        if let Some(value) = self.headers().get(header::HOST)
            && let Ok(s) = std::str::from_utf8(value.as_bytes())
            && let Ok(addr) = UpstreamAddr::from_str(s)
        {
            return Some(addr.host().clone());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Method, Version};

    #[test]
    fn serialize_for_adapter_includes_method_and_path() {
        let req = Request::builder()
            .method(Method::GET)
            .uri("http://example.com/foo?bar=1")
            .header("X-Test", "value")
            .body(())
            .unwrap();

        let serialized = req.serialize_for_adapter();
        let text = String::from_utf8(serialized).unwrap();

        assert!(text.starts_with("GET /foo?bar=1 HTTP/1.1\r\n"));
        assert!(text.to_ascii_lowercase().contains("x-test: value\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
    }

    #[test]
    fn serialize_for_adapter_options_star() {
        let req = Request::builder()
            .method(Method::OPTIONS)
            .uri("*")
            .body(())
            .unwrap();

        let serialized = req.serialize_for_adapter();
        assert_eq!(
            String::from_utf8(serialized).unwrap(),
            "OPTIONS * HTTP/1.1\r\n\r\n"
        );
    }

    #[test]
    fn serialize_for_adapter_skips_te_and_injects_host() {
        let req = Request::builder()
            .method(Method::POST)
            .uri("http://example.com/submit")
            .header(header::TE, "trailers")
            .header("X-Keep", "yes")
            .body(())
            .unwrap();

        let text = String::from_utf8(req.serialize_for_adapter()).unwrap();

        assert!(!text.contains("te:"));
        assert!(!text.contains("TE:"));
        assert!(text.to_ascii_lowercase().contains("x-keep: yes\r\n"));
        assert!(text.to_ascii_lowercase().contains("host: example.com\r\n"));
    }

    #[test]
    fn host_prefers_uri_authority_then_host_header() {
        let req = Request::builder()
            .uri("https://uri.example/x")
            .header(header::HOST, "header.example:8080")
            .body(())
            .unwrap();
        assert_eq!(req.host().unwrap(), Host::from_str("uri.example").unwrap());

        let req = Request::builder()
            .uri("https://uri.example/x")
            .body(())
            .unwrap();
        assert_eq!(req.host().unwrap(), Host::from_str("uri.example").unwrap());

        let req = Request::builder()
            .uri("/x")
            .header(header::HOST, "header.example:8080")
            .body(())
            .unwrap();
        assert_eq!(
            req.host().unwrap(),
            Host::from_str("header.example").unwrap()
        );

        let req = Request::builder().uri("/x").body(()).unwrap();
        assert_eq!(req.host(), None);
    }

    #[test]
    fn clone_header_copies_parts_without_body() {
        let req = Request::builder()
            .method(Method::PUT)
            .uri("https://example.com/a")
            .version(Version::HTTP_2)
            .header("X-Test", "1")
            .body("body")
            .unwrap();

        let header_only = req.clone_header();
        assert_eq!(header_only.method(), Method::PUT);
        assert_eq!(header_only.uri(), req.uri());
        assert_eq!(header_only.version(), Version::HTTP_2);
        assert_eq!(header_only.headers().get("X-Test").unwrap(), "1");
    }

    #[test]
    fn serialize_for_adapter_default_path_without_query() {
        let req = Request::builder()
            .method(Method::GET)
            .uri("http://example.com")
            .body(())
            .unwrap();

        let text = String::from_utf8(req.serialize_for_adapter()).unwrap();
        assert!(text.starts_with("GET / HTTP/1.1\r\n"));
        assert!(text.to_ascii_lowercase().contains("host: example.com\r\n"));
    }

    #[test]
    fn serialize_for_adapter_connect_keeps_authority_and_port() {
        let req = Request::builder()
            .method(Method::CONNECT)
            .uri("example.com:8443")
            .body(())
            .unwrap();

        let text = String::from_utf8(req.serialize_for_adapter()).unwrap();
        assert!(text.starts_with("CONNECT example.com:8443 HTTP/1.1\r\n"));
        assert!(
            text.to_ascii_lowercase()
                .contains("host: example.com:8443\r\n")
        );
    }

    #[tokio::test]
    async fn adapt_to_replaces_method_and_uri() {
        use tokio::io::BufReader;
        use vey_http::server::HttpAdaptedRequest;

        let mut reader = BufReader::new(&b"POST /new HTTP/1.1\r\n\r\n"[..]);
        let adapted = HttpAdaptedRequest::parse(&mut reader, 4096, false)
            .await
            .unwrap();

        let req = Request::builder()
            .method(Method::GET)
            .uri("https://old.example/path?x=1")
            .header(header::HOST, "old.example")
            .header(header::TE, "trailers")
            .body("body")
            .unwrap();

        let adapted_req = req.adapt_to(&adapted);
        assert_eq!(adapted_req.method(), Method::POST);
        assert_eq!(adapted_req.uri().path(), "/new");
        assert_eq!(adapted_req.uri().scheme().unwrap().as_str(), "https");
        assert_eq!(adapted_req.headers().get(header::TE).unwrap(), "trailers");
    }

    #[tokio::test]
    async fn adapt_to_drops_connection_specific_headers() {
        use tokio::io::BufReader;
        use vey_http::server::HttpAdaptedRequest;

        let mut reader = BufReader::new(
            &b"GET /new HTTP/1.1\r\nX-New: 1\r\nUpgrade: h2c\r\nProxy-Connection: close\r\n\r\n"[..],
        );
        let adapted = HttpAdaptedRequest::parse(&mut reader, 4096, false)
            .await
            .unwrap();

        let req = Request::builder()
            .method(Method::GET)
            .uri("https://old.example/path")
            .body(())
            .unwrap();

        let adapted_req = req.adapt_to(&adapted);
        assert_eq!(adapted_req.headers().len(), 1);
        assert_eq!(adapted_req.headers().get("X-New").unwrap(), "1");
    }

    #[tokio::test]
    async fn adapt_to_keeps_connect_authority_from_adapter() {
        use tokio::io::BufReader;
        use vey_http::server::HttpAdaptedRequest;

        let mut reader = BufReader::new(
            &b"CONNECT other.example:443 HTTP/1.1\r\nHost: other.example:443\r\n\r\n"[..],
        );
        let adapted = HttpAdaptedRequest::parse(&mut reader, 4096, false)
            .await
            .unwrap();

        let req = Request::builder()
            .method(Method::CONNECT)
            .uri("example.com:8443")
            .body(())
            .unwrap();

        let adapted_req = req.adapt_to(&adapted);
        assert_eq!(adapted_req.method(), Method::CONNECT);
        assert_eq!(
            adapted_req.uri().authority().unwrap().as_str(),
            "other.example:443"
        );
    }

    #[tokio::test]
    async fn adapt_to_updates_authority_from_host_header() {
        use tokio::io::BufReader;
        use vey_http::server::HttpAdaptedRequest;

        let mut reader =
            BufReader::new(&b"GET /updated HTTP/1.1\r\nHost: new.example:8443\r\n\r\n"[..]);
        let adapted = HttpAdaptedRequest::parse(&mut reader, 4096, false)
            .await
            .unwrap();

        let req = Request::builder()
            .method(Method::GET)
            .uri("https://old.example/path")
            .body(())
            .unwrap();

        let adapted_req = req.adapt_to(&adapted);
        assert_eq!(adapted_req.uri().scheme().unwrap().as_str(), "https");
        assert_eq!(
            adapted_req.uri().authority().unwrap().as_str(),
            "new.example:8443"
        );
        assert_eq!(adapted_req.uri().path(), "/updated");
    }
}
