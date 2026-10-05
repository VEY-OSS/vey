/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use arcstr::ArcStr;
use bytes::{BufMut, Bytes};
use h2::client::SendRequest;
use h2::ext::Protocol;
use h2::server::SendResponse;
use h2::{RecvStream, SendStream};
use http::{Extensions, HeaderMap, Request, Response};
use tokio::time::Instant;

use vey_h2::{H2BodyTransfer, H2StreamFromChunkedTransfer, H2StreamToChunkedTransfer};
use vey_http::server::HttpAdaptedRequest;
use vey_io_ext::{IdleCheck, StreamCopyConfig};
use vey_types::net::HeaderMapExt;

use super::IcapReqmodClient;
use crate::{IcapClientConnection, IcapClientReader, IcapServiceClient, IcapServiceOptions};

pub use crate::reqmod::h1::HttpAdapterErrorResponse;

mod error;
pub use error::H2ReqmodAdaptationError;

mod recv_request;
mod recv_response;

mod bidirectional;
use bidirectional::{BidirectionalRecvHttpRequest, BidirectionalRecvIcapResponse};

mod preview;

mod forward_body;
mod forward_header;

impl IcapReqmodClient {
    pub async fn h2_adapter<I: IdleCheck>(
        &self,
        worker_id: Option<usize>,
        copy_config: StreamCopyConfig,
        http_body_line_max_size: usize,
        http_trailer_max_size: usize,
        http_rsp_head_recv_timeout: Duration,
        http_req_add_no_via_header: bool,
        idle_checker: I,
    ) -> anyhow::Result<H2RequestAdapter<I>> {
        let icap_client = self.inner.clone();
        let (icap_connection, icap_options) = icap_client.fetch_connection(worker_id).await?;
        Ok(H2RequestAdapter {
            icap_client,
            icap_connection,
            icap_options,
            copy_config,
            http_body_line_max_size,
            http_trailer_max_size,
            http_rsp_head_recv_timeout,
            http_req_add_no_via_header,
            idle_checker,
            client_addr: None,
            client_username: None,
            tenant_username: None,
            allow_continue: false,
        })
    }
}

pub struct H2RequestAdapter<I: IdleCheck> {
    icap_client: Arc<IcapServiceClient>,
    icap_connection: IcapClientConnection,
    icap_options: Arc<IcapServiceOptions>,
    copy_config: StreamCopyConfig,
    http_body_line_max_size: usize,
    http_trailer_max_size: usize,
    http_rsp_head_recv_timeout: Duration,
    http_req_add_no_via_header: bool,
    idle_checker: I,
    client_addr: Option<SocketAddr>,
    client_username: Option<ArcStr>,
    tenant_username: Option<ArcStr>,
    allow_continue: bool,
}

pub struct ReqmodAdaptationRunState {
    task_create_instant: Instant,
    pub dur_ups_send_header: Option<Duration>,
    pub dur_ups_send_all: Option<Duration>,
    pub dur_ups_recv_header: Option<Duration>,
    pub clt_req_body_size: Option<u64>,
    pub ups_req_body_size: Option<u64>,
    pub(crate) respond_shared_headers: Option<HeaderMap>,
}

impl ReqmodAdaptationRunState {
    pub fn new(task_create_instant: Instant) -> Self {
        ReqmodAdaptationRunState {
            task_create_instant,
            dur_ups_send_header: None,
            dur_ups_send_all: None,
            dur_ups_recv_header: None,
            clt_req_body_size: None,
            ups_req_body_size: None,
            respond_shared_headers: None,
        }
    }

    pub fn take_respond_shared_headers(&mut self) -> Option<HeaderMap> {
        self.respond_shared_headers.take()
    }

    pub(crate) fn mark_ups_send_header(&mut self) {
        self.dur_ups_send_header = Some(self.task_create_instant.elapsed());
    }

    pub(crate) fn mark_ups_send_no_body(&mut self) {
        self.dur_ups_send_all = self.dur_ups_send_header;
        self.ups_req_body_size = Some(0);
    }

    pub(crate) fn mark_ups_send_all(&mut self) {
        self.dur_ups_send_all = Some(self.task_create_instant.elapsed());
    }

    pub(crate) fn mark_ups_recv_header(&mut self) {
        self.dur_ups_recv_header = Some(self.task_create_instant.elapsed());
    }

    pub(crate) fn record_clt_body_progress<W>(
        &mut self,
        body_transfer: &H2StreamToChunkedTransfer<'_, W>,
    ) {
        self.clt_req_body_size = Some(if body_transfer.finished() {
            body_transfer.copied_size()
        } else {
            body_transfer.received_size()
        });
    }

    pub(crate) fn record_h2_body_progress(
        &mut self,
        preview_received: u64,
        body_transfer: &H2BodyTransfer,
    ) {
        self.clt_req_body_size = Some(preview_received + body_transfer.received_size());
        self.ups_req_body_size = Some(preview_received + body_transfer.copied_size());
    }
}

impl<I: IdleCheck> H2RequestAdapter<I> {
    pub fn set_client_addr(&mut self, addr: SocketAddr) {
        self.client_addr = Some(addr);
    }

    pub fn set_client_username(&mut self, user: ArcStr) {
        self.client_username = Some(user);
    }

    pub fn set_tenant_username(&mut self, user: ArcStr) {
        self.tenant_username = Some(user);
    }

    fn push_extended_headers(&self, data: &mut Vec<u8>, extensions: Option<&Extensions>) {
        data.put_slice(b"X-Transformed-From: HTTP/2.0\r\n");
        if let Some(addr) = self.client_addr {
            crate::serialize::add_client_addr(data, addr);
        }
        if let Some(user) = &self.client_username {
            crate::serialize::add_client_username(data, user);
        }
        if let Some(user) = &self.tenant_username {
            crate::serialize::add_tenant_username(data, user);
        }
        if let Some(ext) = extensions
            && let Some(p) = ext.get::<Protocol>()
        {
            data.put_slice(b"X-HTTP-Upgrade: ");
            data.put_slice(p.as_str().as_bytes());
            data.put_slice(b"\r\n");
        }
    }

    fn preview_size(&self) -> Option<usize> {
        if self.icap_client.config.disable_preview {
            return None;
        }
        self.icap_options.preview_size.filter(|&n| n > 0)
    }

    pub async fn xfer(
        mut self,
        state: &mut ReqmodAdaptationRunState,
        http_request: Request<()>,
        clt_body: RecvStream,
        ups_send_req: SendRequest<Bytes>,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> Result<ReqmodAdaptationEndState, H2ReqmodAdaptationError> {
        self.allow_continue = http_request.headers().expect_100_continue();
        if clt_body.is_end_stream() {
            state.clt_req_body_size = Some(0);
            self.xfer_without_body(state, http_request, ups_send_req, clt_send_rsp)
                .await
        } else if let Some(preview_size) = self.preview_size() {
            self.xfer_with_preview(
                state,
                http_request,
                clt_body,
                ups_send_req,
                clt_send_rsp,
                preview_size,
            )
            .await
        } else {
            self.xfer_without_preview(state, http_request, clt_body, ups_send_req, clt_send_rsp)
                .await
        }
    }
}

pub enum ReqmodAdaptationEndState {
    OriginalTransferred(Response<RecvStream>),
    AdaptedTransferred(HttpAdaptedRequest, Response<RecvStream>),
    HttpErrResponse(HttpAdapterErrorResponse, Option<ReqmodRecvHttpResponseBody>),
}

pub enum ReqmodAdaptationMidState {
    OriginalRequest(Request<()>),
    AdaptedRequest(HttpAdaptedRequest, Request<()>),
    HttpErrResponse(HttpAdapterErrorResponse, Option<ReqmodRecvHttpResponseBody>),
}

pub struct ReqmodRecvHttpResponseBody {
    icap_client: Arc<IcapServiceClient>,
    icap_keepalive: bool,
    icap_connection: IcapClientConnection,
    copy_config: StreamCopyConfig,
    http_body_line_max_size: usize,
    http_trailer_max_size: usize,
}

impl ReqmodRecvHttpResponseBody {
    pub(crate) fn from_parts(
        icap_client: Arc<IcapServiceClient>,
        icap_keepalive: bool,
        icap_connection: IcapClientConnection,
        copy_config: StreamCopyConfig,
        http_body_line_max_size: usize,
        http_trailer_max_size: usize,
    ) -> Self {
        ReqmodRecvHttpResponseBody {
            icap_client,
            icap_keepalive,
            icap_connection,
            copy_config,
            http_body_line_max_size,
            http_trailer_max_size,
        }
    }

    pub fn body_transfer<'a>(
        &'a mut self,
        send_stream: &'a mut SendStream<Bytes>,
    ) -> H2StreamFromChunkedTransfer<'a, IcapClientReader> {
        H2StreamFromChunkedTransfer::new(
            &mut self.icap_connection.reader,
            send_stream,
            &self.copy_config,
            self.http_body_line_max_size,
            self.http_trailer_max_size,
        )
    }

    pub async fn save_connection(mut self) {
        self.icap_connection.mark_reader_finished();
        if self.icap_keepalive {
            self.icap_client.save_connection(self.icap_connection);
        }
    }
}
