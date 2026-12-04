/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::time::Duration;

use anyhow::anyhow;
use bytes::Bytes;
use h2::client::SendRequest;
use h2::server::SendResponse;
use h2::{Reason, RecvStream, StreamId};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri, Version};
use jiff::Timestamp;
use tokio::time::Instant;

use vey_h2::{
    H2ResponseHeaderReceiver, H2StreamBodyTransferError, H2StreamFromChunkedTransferError,
    RequestExt,
};
use vey_icap_client::reqmod::h2::{
    H2ReqAdaptConfig, H2RequestAdapter, HttpAdapterErrorResponse, ReqmodAdaptationEndState,
    ReqmodAdaptationRunState, ReqmodRecvHttpResponseBody,
};
use vey_icap_client::respmod::h2::{
    H2ResponseAdapter, RespmodAdaptationEndState, RespmodAdaptationRunState,
};
use vey_slog_types::{LtDateTime, LtDuration, LtH2StreamId, LtHttpMethod, LtHttpUri, LtUuid};
use vey_types::net::HeaderMapExt;

use super::{H2BodyTransfer, H2StreamTransferError};
use crate::config::server::ServerConfig;
use crate::inspect::StreamInspectContext;
use crate::serve::ServerIdleChecker;

macro_rules! intercept_log {
    ($obj:tt, $($args:tt)+) => {
        if let Some(logger) = $obj.ctx.intercept_logger() {
            slog::info!(logger, $($args)+;
                "intercept_type" => "H2StreamForward",
                "task_id" => LtUuid($obj.ctx.server_task_id()),
                "depth" => $obj.ctx.inspection_depth,
                "clt_stream" => LtH2StreamId(&$obj.clt_stream_id),
                "ups_stream" => $obj.ups_stream_id.as_ref().map(LtH2StreamId),
                "started_at" => LtDateTime(&$obj.http_notes.started_datetime),
                "method" => LtHttpMethod(&$obj.http_notes.method),
                "uri" => LtHttpUri::new(&$obj.http_notes.uri, $obj.ctx.log_uri_max_chars()),
                "ready_time" => LtDuration($obj.http_notes.ready_time),
                "rsp_status" => $obj.http_notes.rsp_status,
                "origin_status" => $obj.http_notes.origin_status,
                "dur_req_send_hdr" => LtDuration($obj.http_notes.dur_req_send_hdr),
                "dur_req_send_all" => LtDuration($obj.http_notes.dur_req_send_all),
                "dur_rsp_recv_hdr" => LtDuration($obj.http_notes.dur_rsp_recv_hdr),
                "dur_rsp_recv_all" => LtDuration($obj.http_notes.dur_rsp_recv_all),
                "clt_req_body_size" => $obj.http_notes.clt_req_body_size,
                "ups_req_body_size" => $obj.http_notes.ups_req_body_size,
                "ups_rsp_body_size" => $obj.http_notes.ups_rsp_body_size,
                "clt_rsp_body_size" => $obj.http_notes.clt_rsp_body_size,
            );
        }
    };
}

struct HttpForwardTaskNotes {
    method: Method,
    uri: Uri,
    ready_time: Duration,
    rsp_status: u16,
    origin_status: u16,
    started_ins: Instant,
    started_datetime: Timestamp,
    dur_req_send_hdr: Duration,
    dur_req_send_all: Duration,
    dur_rsp_recv_hdr: Duration,
    dur_rsp_recv_all: Duration,
    clt_req_body_size: Option<u64>,
    ups_req_body_size: Option<u64>,
    ups_rsp_body_size: Option<u64>,
    clt_rsp_body_size: Option<u64>,
}

impl HttpForwardTaskNotes {
    fn new(method: Method, uri: Uri) -> Self {
        HttpForwardTaskNotes {
            method,
            uri,
            ready_time: Duration::default(),
            rsp_status: 0,
            origin_status: 0,
            started_datetime: Timestamp::now(),
            started_ins: Instant::now(),
            dur_req_send_hdr: Duration::default(),
            dur_req_send_all: Duration::default(),
            dur_rsp_recv_hdr: Duration::default(),
            dur_rsp_recv_all: Duration::default(),
            clt_req_body_size: None,
            ups_req_body_size: None,
            ups_rsp_body_size: None,
            clt_rsp_body_size: None,
        }
    }

    pub(crate) fn mark_stream_ready(&mut self) {
        self.ready_time = self.started_ins.elapsed();
    }

    pub(crate) fn mark_req_send_hdr(&mut self) {
        self.dur_req_send_hdr = self.started_ins.elapsed();
    }

    pub(crate) fn mark_req_no_body(&mut self) {
        self.dur_req_send_all = self.dur_req_send_hdr;
        self.clt_req_body_size = Some(0);
        self.ups_req_body_size = Some(0);
    }

    pub(crate) fn mark_req_send_all(&mut self) {
        self.dur_req_send_all = self.started_ins.elapsed();
    }

    pub(crate) fn mark_rsp_recv_hdr(&mut self) {
        self.dur_rsp_recv_hdr = self.started_ins.elapsed();
    }

    pub(crate) fn mark_rsp_no_body(&mut self) {
        self.dur_rsp_recv_all = self.dur_rsp_recv_hdr;
        self.ups_rsp_body_size = Some(0);
        self.clt_rsp_body_size = Some(0);
    }

    pub(crate) fn mark_rsp_recv_all(&mut self) {
        self.dur_rsp_recv_all = self.started_ins.elapsed();
    }

    fn record_h2_req_body_progress(&mut self, received: u64, sent: u64) {
        self.clt_req_body_size = Some(received);
        self.ups_req_body_size = Some(sent);
    }

    fn record_h2_rsp_body_progress(&mut self, received: u64, sent: u64) {
        self.ups_rsp_body_size = Some(received);
        self.clt_rsp_body_size = Some(sent);
    }
}

pub(crate) struct H2ForwardTask<SC: ServerConfig> {
    ctx: StreamInspectContext<SC>,
    clt_stream_id: StreamId,
    ups_stream_id: Option<StreamId>,
    send_error_response: bool,
    http_notes: HttpForwardTaskNotes,
    allow_continue: bool,
}

impl<SC> H2ForwardTask<SC>
where
    SC: ServerConfig + Send + Sync + 'static,
{
    pub(crate) fn new(
        ctx: StreamInspectContext<SC>,
        clt_stream_id: StreamId,
        req: &Request<RecvStream>,
    ) -> Self {
        let http_notes = HttpForwardTaskNotes::new(req.method().clone(), req.uri().clone());
        let allow_continue = req.headers().expect_100_continue();
        H2ForwardTask {
            ctx,
            clt_stream_id,
            ups_stream_id: None,
            send_error_response: false,
            http_notes,
            allow_continue,
        }
    }

    fn reply_task_err(&mut self, mut clt_send_rsp: SendResponse<Bytes>, e: &H2StreamTransferError) {
        if let Some((status, error)) = e.status_and_error()
            && let Some(rsp) = self.ctx.h2_local_error_response(status, error)
        {
            let rsp_status = rsp.status().as_u16();
            if clt_send_rsp.send_response(rsp, true).is_ok() {
                self.http_notes.rsp_status = rsp_status;
            }
        }
    }

    pub(crate) async fn forward(
        mut self,
        clt_req: Request<RecvStream>,
        mut clt_send_rsp: SendResponse<Bytes>,
        h2s: SendRequest<Bytes>,
    ) {
        if let Err(e) = self.do_forward(clt_req, &mut clt_send_rsp, h2s).await {
            if self.send_error_response {
                self.reply_task_err(clt_send_rsp, &e);
            }
            intercept_log!(self, "{e}");
        } else {
            intercept_log!(self, "finished");
        }
    }

    async fn do_forward(
        &mut self,
        clt_req: Request<RecvStream>,
        clt_send_rsp: &mut SendResponse<Bytes>,
        h2s: SendRequest<Bytes>,
    ) -> Result<(), H2StreamTransferError> {
        let (parts, clt_body) = clt_req.into_parts();

        let ups_send_req = match tokio::time::timeout(
            self.ctx.h2_interception().upstream_stream_open_timeout,
            h2s.ready(),
        )
        .await
        {
            Ok(Ok(d)) => {
                self.http_notes.mark_stream_ready();
                d
            }
            Ok(Err(e)) => {
                let reason = e.reason().unwrap_or(Reason::REFUSED_STREAM);
                clt_send_rsp.send_reset(reason);
                return Err(H2StreamTransferError::UpstreamStreamOpenFailed(e));
            }
            Err(_) => {
                clt_send_rsp.send_reset(Reason::REFUSED_STREAM);
                return Err(H2StreamTransferError::UpstreamStreamOpenTimeout);
            }
        };

        self.send_error_response = true;
        let ups_req = Request::from_parts(parts, ());

        if let Some(reqmod) = self.ctx.audit_handle.icap_reqmod_client() {
            let http_config = H2ReqAdaptConfig {
                body_line_max_size: self.ctx.h1_interception().body_line_max_len,
                trailer_max_size: self.ctx.h2_interception().max_header_list_size as usize,
                rsp_head_recv_timeout: self.ctx.h2_rsp_hdr_recv_timeout(),
                req_add_no_via_header: true,
            };
            match reqmod
                .h2_adapter(
                    self.ctx.worker_id(),
                    self.ctx.server_config.limited_copy_config(),
                    http_config,
                    self.ctx.idle_checker(),
                )
                .await
            {
                Ok(mut adapter) => {
                    let mut adaptation_state =
                        ReqmodAdaptationRunState::new(self.http_notes.started_ins);
                    adapter.set_client_addr(self.ctx.task_notes.client_addr);
                    if let Some(username) = self.ctx.raw_user_name() {
                        adapter.set_client_username(username.clone());
                    }
                    if let Some(username) = self.ctx.tenant_user_name() {
                        adapter.set_tenant_username(username.clone());
                    }
                    let r = self
                        .forward_with_adaptation(
                            ups_send_req,
                            ups_req,
                            clt_body,
                            clt_send_rsp,
                            adapter,
                            &mut adaptation_state,
                        )
                        .await;
                    if let Some(dur) = adaptation_state.dur_ups_send_header {
                        self.http_notes.dur_req_send_hdr = dur;
                    }
                    if let Some(dur) = adaptation_state.dur_ups_send_all {
                        self.http_notes.dur_req_send_all = dur;
                    }
                    if let Some(dur) = adaptation_state.dur_ups_recv_header {
                        self.http_notes.dur_rsp_recv_hdr = dur;
                    }
                    self.http_notes.clt_req_body_size = adaptation_state.clt_req_body_size;
                    self.http_notes.ups_req_body_size = adaptation_state.ups_req_body_size;
                    return r;
                }
                Err(e) => {
                    if !reqmod.bypass() {
                        return Err(H2StreamTransferError::InternalAdapterError(e));
                    }
                }
            }
        }

        self.forward_without_adaptation(ups_send_req, ups_req, clt_body, clt_send_rsp)
            .await
    }

    async fn forward_with_adaptation(
        &mut self,
        ups_send_req: SendRequest<Bytes>,
        ups_req: Request<()>,
        clt_body: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
        icap_adapter: H2RequestAdapter<ServerIdleChecker>,
        adaptation_state: &mut ReqmodAdaptationRunState,
    ) -> Result<(), H2StreamTransferError> {
        let orig_req = ups_req.clone_header();

        match icap_adapter
            .xfer(
                adaptation_state,
                ups_req,
                clt_body,
                ups_send_req,
                clt_send_rsp,
            )
            .await
        {
            Ok(ReqmodAdaptationEndState::OriginalTransferred(ups_rsp)) => {
                self.send_response(
                    orig_req,
                    ups_rsp,
                    clt_send_rsp,
                    adaptation_state.take_respond_shared_headers(),
                )
                .await
            }
            Ok(ReqmodAdaptationEndState::AdaptedTransferred(_http_req, ups_rsp)) => {
                self.send_response(
                    orig_req,
                    ups_rsp,
                    clt_send_rsp,
                    adaptation_state.take_respond_shared_headers(),
                )
                .await
            }
            Ok(ReqmodAdaptationEndState::HttpErrResponse(err_rsp, recv_body)) => {
                self.send_adaptation_error_response(clt_send_rsp, err_rsp, recv_body)
                    .await
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn send_adaptation_error_response(
        &mut self,
        clt_send_rsp: &mut SendResponse<Bytes>,
        rsp: HttpAdapterErrorResponse,
        rsp_recv_body: Option<ReqmodRecvHttpResponseBody>,
    ) -> Result<(), H2StreamTransferError> {
        let response = Response::new(());
        let (mut parts, _) = response.into_parts();
        parts.version = Version::HTTP_2;
        parts.status = rsp.status;
        parts.headers = rsp.to_h2_headers();
        let response = Response::from_parts(parts, ());

        self.send_error_response = false;
        let rsp_status = response.status().as_u16();
        if let Some(mut recv_body) = rsp_recv_body {
            let mut clt_send_stream = clt_send_rsp
                .send_response(response, false)
                .map_err(H2StreamTransferError::ResponseHeadSendFailed)?;
            self.http_notes.rsp_status = rsp_status;

            let mut body_transfer = recv_body.body_transfer(&mut clt_send_stream);
            (&mut body_transfer).await.map_err(|e| match e {
                H2StreamFromChunkedTransferError::ReadError(e) => {
                    H2StreamTransferError::InternalAdapterError(anyhow!(
                        "read http error response from adapter failed: {e:?}"
                    ))
                }
                H2StreamFromChunkedTransferError::SendDataFailed(e) => {
                    H2StreamTransferError::ResponseBodyTransferFailed(
                        H2StreamBodyTransferError::SendDataFailed(e),
                    )
                }
                H2StreamFromChunkedTransferError::SendTrailerFailed(e) => {
                    H2StreamTransferError::ResponseBodyTransferFailed(
                        H2StreamBodyTransferError::SendTrailersFailed(e),
                    )
                }
                H2StreamFromChunkedTransferError::SenderNotInSendState => {
                    H2StreamTransferError::ResponseBodyTransferFailed(
                        H2StreamBodyTransferError::SenderNotInSendState,
                    )
                }
            })?;
            self.http_notes.clt_rsp_body_size = Some(body_transfer.copied_size());

            recv_body.save_connection().await;
        } else {
            self.http_notes.clt_rsp_body_size = Some(0);
            clt_send_rsp
                .send_response(response, true)
                .map_err(H2StreamTransferError::ResponseHeadSendFailed)?;
            self.http_notes.rsp_status = rsp_status;
        }

        Ok(())
    }

    async fn forward_without_adaptation(
        &mut self,
        ups_send_req: SendRequest<Bytes>,
        ups_req: Request<()>,
        clt_body: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> Result<(), H2StreamTransferError> {
        if clt_body.is_end_stream() {
            self.forward_without_body(ups_send_req, ups_req, clt_send_rsp)
                .await
        } else {
            self.forward_with_body(ups_send_req, ups_req, clt_body, clt_send_rsp)
                .await
        }
    }

    async fn forward_without_body(
        &mut self,
        mut ups_send_req: SendRequest<Bytes>,
        ups_req: Request<()>,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> Result<(), H2StreamTransferError> {
        let orig_req = ups_req.clone_header();

        let (ups_rsp_fut, _) = ups_send_req
            .send_request(ups_req, true)
            .map_err(H2StreamTransferError::RequestHeadSendFailed)?; // do not send REFUSED_STREAM, use the default rst in h2
        self.ups_stream_id = Some(ups_rsp_fut.stream_id());
        self.ctx
            .wait_h2_ups_stream_open(&mut ups_send_req, clt_send_rsp)
            .await?;
        self.http_notes.mark_stream_ready();
        self.http_notes.mark_req_send_hdr();
        self.http_notes.mark_req_no_body();

        let mut ups_recv_rsp = H2ResponseHeaderReceiver::new(ups_rsp_fut);
        let ups_rsp = tokio::time::timeout(
            self.ctx.h2_rsp_hdr_recv_timeout(),
            self.recv_final_response(&mut ups_recv_rsp, clt_send_rsp),
        )
        .await
        .map_err(|_| H2StreamTransferError::ResponseHeadRecvTimeout)??;

        self.send_response(orig_req, ups_rsp, clt_send_rsp, None)
            .await
    }

    async fn forward_with_body(
        &mut self,
        mut ups_send_req: SendRequest<Bytes>,
        ups_req: Request<()>,
        clt_body: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> Result<(), H2StreamTransferError> {
        let orig_req = ups_req.clone_header();

        let (ups_rsp_fut, ups_send_stream) = ups_send_req
            .send_request(ups_req, false)
            .map_err(H2StreamTransferError::RequestHeadSendFailed)?; // do not send REFUSED_STREAM, use the default rst in h2
        self.ups_stream_id = Some(ups_rsp_fut.stream_id());
        self.ctx
            .wait_h2_ups_stream_open(&mut ups_send_req, clt_send_rsp)
            .await?;
        self.http_notes.mark_stream_ready();
        self.http_notes.mark_req_send_hdr();

        let mut req_body_transfer = H2BodyTransfer::new(
            clt_body,
            ups_send_stream,
            self.ctx.server_config.limited_copy_config().yield_size(),
        );

        let mut idle_interval = self.ctx.idle_wheel.register();
        let mut idle_count = 0;

        let mut ups_rsp: Option<Response<RecvStream>> = None;
        let mut ups_recv_rsp = H2ResponseHeaderReceiver::new(ups_rsp_fut);

        macro_rules! record_progress {
            () => {
                self.http_notes.record_h2_req_body_progress(
                    req_body_transfer.received_size(),
                    req_body_transfer.copied_size(),
                )
            };
        }

        loop {
            tokio::select! {
                biased;

                r = &mut req_body_transfer => {
                    match r {
                        Ok(_) => {
                            self.http_notes.mark_req_send_all();
                            let n = req_body_transfer.copied_size();
                            self.http_notes.clt_req_body_size = Some(n);
                            self.http_notes.ups_req_body_size = Some(n);
                            break;
                        }
                        Err(e) => {
                            record_progress!();
                            return Err(H2StreamTransferError::RequestBodyTransferFailed(e));
                        }
                    }
                }
                r = ups_recv_rsp.recv_header() => {
                    match r {
                        Ok(rsp) => {
                            if let Some(final_rsp) = self.check_out_final_response(rsp, clt_send_rsp, &mut ups_recv_rsp)? {
                                record_progress!();
                                ups_rsp = Some(final_rsp);
                                break;
                            }
                        }
                        Err(e) => {
                            record_progress!();
                            return Err(H2StreamTransferError::ResponseHeadRecvFailed(e));
                        }
                    }
                }
                n = idle_interval.tick() => {
                    if req_body_transfer.is_idle() {
                        idle_count += n;

                        if idle_count > self.ctx.max_idle_count() {
                            record_progress!();
                            return Err(H2StreamTransferError::Idle(idle_interval.period(), idle_count));
                        }
                    } else {
                        idle_count = 0;

                        req_body_transfer.reset_active();
                    }

                    if self.ctx.belongs_to_blocked_user() {
                        record_progress!();
                        return Err(H2StreamTransferError::CanceledAsUserBlocked);
                    }

                    if self.ctx.server_force_quit() {
                        record_progress!();
                        return Err(H2StreamTransferError::CanceledAsServerQuit)
                    }
                }
            }
        }

        if let Some(ups_rsp) = ups_rsp {
            self.send_response(orig_req, ups_rsp, clt_send_rsp, None)
                .await
        } else {
            let ups_rsp = tokio::time::timeout(
                self.ctx.h2_rsp_hdr_recv_timeout(),
                self.recv_final_response(&mut ups_recv_rsp, clt_send_rsp),
            )
            .await
            .map_err(|_| H2StreamTransferError::ResponseHeadRecvTimeout)??;

            self.send_response(orig_req, ups_rsp, clt_send_rsp, None)
                .await
        }
    }

    async fn recv_final_response(
        &mut self,
        ups_recv_rsp: &mut H2ResponseHeaderReceiver,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> Result<Response<RecvStream>, H2StreamTransferError> {
        loop {
            let rsp = ups_recv_rsp
                .recv_header()
                .await
                .map_err(H2StreamTransferError::ResponseHeadRecvFailed)?;
            if let Some(final_rsp) =
                self.check_out_final_response(rsp, clt_send_rsp, ups_recv_rsp)?
            {
                return Ok(final_rsp);
            }
        }
    }

    fn check_out_final_response(
        &mut self,
        rsp: Response<()>,
        clt_send_rsp: &mut SendResponse<Bytes>,
        ups_recv_rsp: &mut H2ResponseHeaderReceiver,
    ) -> Result<Option<Response<RecvStream>>, H2StreamTransferError> {
        match rsp.status() {
            StatusCode::CONTINUE => {
                if self.allow_continue {
                    clt_send_rsp
                        .send_informational(rsp)
                        .map_err(H2StreamTransferError::ResponseHeadSendFailed)?;
                    self.allow_continue = false;
                } else {
                    return Err(H2StreamTransferError::InvalidContinueResponse);
                }
            }
            StatusCode::PROCESSING | StatusCode::EARLY_HINTS => {
                clt_send_rsp
                    .send_informational(rsp)
                    .map_err(H2StreamTransferError::ResponseHeadSendFailed)?;
            }
            status if status.is_informational() => {
                return Err(H2StreamTransferError::UnsupportedInformationalResponse(
                    status,
                ));
            }
            status => {
                self.http_notes.mark_rsp_recv_hdr();
                return if let Some(body) = ups_recv_rsp.take_body() {
                    let (headers, _) = rsp.into_parts();
                    Ok(Some(Response::from_parts(headers, body)))
                } else {
                    Err(H2StreamTransferError::UnsupportedInformationalResponse(
                        status,
                    ))
                };
            }
        }
        Ok(None)
    }

    async fn send_response(
        &mut self,
        ups_req: Request<()>,
        ups_rsp: Response<RecvStream>,
        clt_send_rsp: &mut SendResponse<Bytes>,
        adaptation_respond_shared_headers: Option<HeaderMap>,
    ) -> Result<(), H2StreamTransferError> {
        let (parts, ups_body) = ups_rsp.into_parts();
        let clt_rsp = Response::from_parts(parts, ());
        self.http_notes.origin_status = clt_rsp.status().as_u16();

        if let Some(respmod) = self.ctx.audit_handle.icap_respmod_client() {
            match respmod
                .h2_adapter(
                    self.ctx.worker_id(),
                    self.ctx.server_config.limited_copy_config(),
                    self.ctx.h1_interception().body_line_max_len,
                    self.ctx.h2_interception().max_header_list_size as usize,
                    self.ctx.idle_checker(),
                )
                .await
            {
                Ok(mut adapter) => {
                    let mut adaptation_state = RespmodAdaptationRunState::new(
                        self.http_notes.started_ins,
                        self.http_notes.dur_rsp_recv_hdr,
                    );
                    adapter.set_client_addr(self.ctx.task_notes.client_addr);
                    if let Some(username) = self.ctx.raw_user_name() {
                        adapter.set_client_username(username);
                    }
                    if let Some(username) = self.ctx.tenant_user_name() {
                        adapter.set_tenant_username(username);
                    }
                    adapter.set_respond_shared_headers(adaptation_respond_shared_headers);
                    let r = self
                        .send_response_with_adaptation(
                            &ups_req,
                            clt_rsp,
                            ups_body,
                            clt_send_rsp,
                            adapter,
                            &mut adaptation_state,
                        )
                        .await;
                    if let Some(dur) = adaptation_state.dur_ups_recv_all {
                        self.http_notes.dur_rsp_recv_all = dur;
                    }
                    self.http_notes.ups_rsp_body_size = adaptation_state.ups_rsp_body_size;
                    self.http_notes.clt_rsp_body_size = adaptation_state.clt_rsp_body_size;
                    if adaptation_state.clt_write_started {
                        self.send_error_response = false;
                    }
                    return r;
                }
                Err(e) => {
                    if !respmod.bypass() {
                        return Err(H2StreamTransferError::InternalAdapterError(e));
                    }
                }
            }
        }

        self.send_response_without_adaptation(clt_rsp, ups_body, clt_send_rsp)
            .await
    }

    async fn send_response_with_adaptation(
        &mut self,
        ups_req: &Request<()>,
        clt_rsp: Response<()>,
        ups_body: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
        icap_adapter: H2ResponseAdapter<ServerIdleChecker>,
        adaptation_state: &mut RespmodAdaptationRunState,
    ) -> Result<(), H2StreamTransferError> {
        let rsp_code = clt_rsp.status().as_u16();
        match icap_adapter
            .xfer(adaptation_state, ups_req, clt_rsp, ups_body, clt_send_rsp)
            .await
        {
            Ok(RespmodAdaptationEndState::OriginalTransferred) => {
                self.http_notes.rsp_status = rsp_code;
                Ok(())
            }
            Ok(RespmodAdaptationEndState::AdaptedTransferred(_rsp)) => {
                self.http_notes.rsp_status = rsp_code;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn send_response_without_adaptation(
        &mut self,
        clt_rsp: Response<()>,
        ups_body: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> Result<(), H2StreamTransferError> {
        self.send_error_response = false;

        if ups_body.is_end_stream() {
            self.http_notes.mark_rsp_no_body();
            let _ = clt_send_rsp
                .send_response(clt_rsp, true)
                .map_err(H2StreamTransferError::ResponseHeadSendFailed)?;
            self.http_notes.rsp_status = self.http_notes.origin_status;
        } else {
            let clt_send_stream = clt_send_rsp
                .send_response(clt_rsp, false)
                .map_err(H2StreamTransferError::ResponseHeadSendFailed)?;
            self.http_notes.rsp_status = self.http_notes.origin_status;

            let mut rsp_body_transfer = H2BodyTransfer::new(
                ups_body,
                clt_send_stream,
                self.ctx.server_config.limited_copy_config().yield_size(),
            );

            let mut idle_interval = self.ctx.idle_wheel.register();
            let mut idle_count = 0;

            macro_rules! record_progress {
                () => {
                    self.http_notes.record_h2_rsp_body_progress(
                        rsp_body_transfer.received_size(),
                        rsp_body_transfer.copied_size(),
                    )
                };
            }

            loop {
                tokio::select! {
                    biased;

                    r = &mut rsp_body_transfer => {
                        match r {
                            Ok(_) => {
                                self.http_notes.mark_rsp_recv_all();
                                let n = rsp_body_transfer.copied_size();
                                self.http_notes.ups_rsp_body_size = Some(n);
                                self.http_notes.clt_rsp_body_size = Some(n);
                                break;
                            },
                            Err(e) => {
                                record_progress!();
                                return Err(H2StreamTransferError::ResponseBodyTransferFailed(e));
                            }
                        }
                    }
                    n = idle_interval.tick() => {
                        if rsp_body_transfer.is_idle() {
                            idle_count += n;

                            if idle_count > self.ctx.max_idle_count() {
                                record_progress!();
                                return Err(H2StreamTransferError::Idle(idle_interval.period(), idle_count));
                            }
                        } else {
                            idle_count = 0;

                            rsp_body_transfer.reset_active();
                        }

                        if self.ctx.belongs_to_blocked_user() {
                            record_progress!();
                            return Err(H2StreamTransferError::CanceledAsUserBlocked);
                        }

                        if self.ctx.server_force_quit() {
                            record_progress!();
                            return Err(H2StreamTransferError::CanceledAsServerQuit)
                        }
                    }
                }
            }
        }

        Ok(())
    }
}
