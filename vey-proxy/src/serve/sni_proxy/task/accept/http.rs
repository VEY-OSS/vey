/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt};

use vey_http::server::{HttpTransparentRequestAcceptor, UriExt};
use vey_types::net::UpstreamAddr;

use crate::serve::{ServerTaskError, ServerTaskResult};

pub(super) async fn parse_request<R>(
    clt_r: &mut R,
    clt_r_buf: &mut BytesMut,
    port: u16,
) -> ServerTaskResult<UpstreamAddr>
where
    R: AsyncRead + Unpin,
{
    let mut acceptor = HttpTransparentRequestAcceptor::default();

    let mut read_offset = 0;
    loop {
        let b = &clt_r_buf[read_offset..];
        let nr = acceptor
            .read_http(b)
            .map_err(|_e| ServerTaskError::InvalidClientProtocol("invalid http request"))?;
        read_offset += nr;

        match acceptor.accept() {
            Some(req) => {
                let mut host = req.host.ok_or(ServerTaskError::InvalidClientProtocol(
                    "no host header found in http request",
                ))?;
                if let Some(uri_host) = req
                    .uri
                    .get_optional_http_https_upstream()
                    .map_err(|_| ServerTaskError::InvalidClientProtocol("invalid http request"))?
                    && !host.host_eq(&uri_host)
                {
                    return Err(ServerTaskError::InvalidClientProtocol(
                        "host header doesn't match host in uri",
                    ));
                }
                if host.port() == 0 {
                    host.set_port(port);
                }
                return Ok(host);
            }
            None => match clt_r.read_buf(clt_r_buf).await {
                Ok(0) => return Err(ServerTaskError::ClosedByClient),
                Ok(_) => {}
                Err(e) => return Err(ServerTaskError::ClientTcpReadFailed(e)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parse(req: &[u8], port: u16) -> ServerTaskResult<UpstreamAddr> {
        let mut stream = tokio_test::io::Builder::new().read(b"").build();
        let mut clt_r_buf = BytesMut::from(req);
        parse_request(&mut stream, &mut clt_r_buf, port).await
    }

    #[tokio::test]
    async fn origin_form_uses_host_and_listen_port() {
        let upstream = parse(b"GET /secret HTTP/1.1\r\nHost: allowed.example\r\n\r\n", 80)
            .await
            .unwrap();
        assert_eq!(upstream.host_str(), "allowed.example");
        assert_eq!(upstream.port(), 80);
    }

    #[tokio::test]
    async fn absolute_form_matching_host_is_accepted() {
        let upstream = parse(
            b"GET http://allowed.example/secret HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
            8080,
        )
        .await
        .unwrap();
        assert_eq!(upstream.host_str(), "allowed.example");
        assert_eq!(upstream.port(), 8080);
    }

    #[tokio::test]
    async fn https_absolute_form_matching_host_is_accepted() {
        let upstream = parse(
            b"GET https://allowed.example/secret HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
            443,
        )
        .await
        .unwrap();
        assert_eq!(upstream.host_str(), "allowed.example");
        assert_eq!(upstream.port(), 443);
    }

    #[tokio::test]
    async fn absolute_form_mismatched_host_is_rejected() {
        let err = parse(
            b"GET http://blocked.example/secret HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
            80,
        )
        .await
        .unwrap_err();
        match err {
            ServerTaskError::InvalidClientProtocol(msg) => {
                assert_eq!(msg, "host header doesn't match host in uri");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_host_is_rejected() {
        let err = parse(b"GET /secret HTTP/1.1\r\n\r\n", 80)
            .await
            .unwrap_err();
        match err {
            ServerTaskError::InvalidClientProtocol(msg) => {
                assert_eq!(msg, "no host header found in http request");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
