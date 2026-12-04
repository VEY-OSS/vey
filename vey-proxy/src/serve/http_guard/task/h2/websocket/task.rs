/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use bytes::Bytes;
use h2::server::SendResponse;
use h2::{RecvStream, SendStream, StreamId};
use http::{Request, Response, StatusCode, Version};

use vey_h2::{H2BodyTransfer, H2ResponseHeaderReceiver};
use vey_icap_client::reqmod::h2::{
    H2ReqAdaptConfig, H2RequestAdapter, HttpAdapterErrorResponse, ReqmodAdaptationMidState,
    ReqmodAdaptationRunState, ReqmodRecvHttpResponseBody,
};
use vey_types::net::{Host, UpstreamAddr};

use super::{H2TaskContext, OriginH2Sender};
use crate::escape::EgressNotes;
use crate::log::task::websocket::TaskLogForWebSocket;
use crate::module::http_header::ProxyErrorType;
use crate::module::websocket::WebSocketTaskNotes;
use crate::serve::http_guard::H2ForwardTaskAliveGuard;
use crate::serve::{
    ServerTaskError, ServerTaskForbiddenError, ServerTaskNotes, ServerTaskResult, ServerTaskStage,
};
use crate::stat::types::RequestAliveKind;

pub(crate) struct H2WebsocketTask {
    ctx: Arc<H2TaskContext>,
    clt_stream_id: StreamId,
    ups_stream_id: Option<StreamId>,
    task_notes: ServerTaskNotes,
    ws_notes: WebSocketTaskNotes,
    egress_notes: EgressNotes,
    clt_rd_bytes: u64,
    clt_wr_bytes: u64,
    ups_rd_bytes: u64,
    ups_wr_bytes: u64,
    send_error_response: bool,
    upstream: UpstreamAddr,
    req_host: Host,
    _alive_guard: Option<H2ForwardTaskAliveGuard>,
}

impl H2WebsocketTask {
    pub(crate) fn new(
        ctx: Arc<H2TaskContext>,
        clt_stream_id: StreamId,
        req: &Request<()>,
        req_host: Host,
    ) -> Self {
        let uri_log_max_chars = ctx
            .site_ctx
            .log_uri_max_chars()
            .unwrap_or(ctx.server_config.log_uri_max_chars);
        let ws_notes = WebSocketTaskNotes::new(req.version(), req.uri().clone(), uri_log_max_chars);
        let task_notes = ServerTaskNotes::new(ctx.cc_info.clone(), None, Default::default())
            .with_site_ctx(ctx.site_ctx_for_request());
        H2WebsocketTask {
            ctx,
            clt_stream_id,
            ups_stream_id: None,
            task_notes,
            ws_notes,
            egress_notes: EgressNotes::default(),
            clt_rd_bytes: 0,
            clt_wr_bytes: 0,
            ups_rd_bytes: 0,
            ups_wr_bytes: 0,
            send_error_response: true,
            upstream: UpstreamAddr::empty(),
            req_host,
            _alive_guard: None,
        }
    }

    pub(crate) fn task_id(&self) -> &uuid::Uuid {
        &self.task_notes.id
    }

    fn log_ctx(&self) -> Option<TaskLogForWebSocket<'_>> {
        self.ctx
            .task_logger
            .as_ref()
            .map(|logger| TaskLogForWebSocket {
                logger,
                upstream: &self.upstream,
                task_notes: &self.task_notes,
                ws_notes: &self.ws_notes,
                egress_notes: &self.egress_notes,
                client_rd_bytes: self.clt_rd_bytes,
                client_wr_bytes: self.clt_wr_bytes,
                remote_rd_bytes: self.ups_rd_bytes,
                remote_wr_bytes: self.ups_wr_bytes,
                clt_stream_id: Some(&self.clt_stream_id),
                ups_stream_id: self.ups_stream_id.as_ref(),
                connection_id: Some(&self.ctx.connection_id),
            })
    }

    pub(crate) async fn run(
        mut self,
        req: Request<()>,
        clt_body: RecvStream,
        mut clt_send_rsp: SendResponse<Bytes>,
    ) {
        self._alive_guard = Some(self.ctx.server_stats.add_h2_forward_task());
        self.task_notes.hold_req_alive(RequestAliveKind::Websocket);
        if self.ctx.server_config.flush_task_log_on_created
            && let Some(log) = self.log_ctx()
        {
            log.log_created();
        }

        match self.do_run(req, clt_body, &mut clt_send_rsp).await {
            Ok(()) => {
                if let Some(log) = self.log_ctx() {
                    log.log(&ServerTaskError::Finished);
                }
            }
            Err(e) => {
                self.reply_task_err(&mut clt_send_rsp, &e);
                if let Some(log) = self.log_ctx() {
                    log.log(&e);
                }
            }
        }
    }

    async fn do_run(
        &mut self,
        req: Request<()>,
        clt_r: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> ServerTaskResult<()> {
        let mut audit_task = false;
        if let Some(site_ctx) = self.task_notes.site_ctx() {
            if site_ctx.check_rate_limit().is_err() {
                self.reply_denied(clt_send_rsp, StatusCode::TOO_MANY_REQUESTS);
                return Err(ServerTaskError::ForbiddenByRule(
                    ServerTaskForbiddenError::RateLimited,
                ));
            }
            let site_ctx = site_ctx.clone();
            if self
                .task_notes
                .acquire_site_request_semaphores(&site_ctx)
                .is_err()
            {
                self.reply_denied(clt_send_rsp, StatusCode::TOO_MANY_REQUESTS);
                return Err(ServerTaskError::ForbiddenByRule(
                    ServerTaskForbiddenError::FullyLoaded,
                ));
            }
            if let Some(tenant) = site_ctx.tenant_ctx() {
                if let Some(audit_handle) = self.ctx.audit_handle.as_ref() {
                    audit_task = tenant
                        .user()
                        .audit()
                        .do_task_audit()
                        .unwrap_or_else(|| audit_handle.do_task_audit());
                }
            } else if let Some(audit_handle) = self.ctx.audit_handle.as_ref() {
                audit_task = audit_handle.do_task_audit();
            }
        } else if let Some(audit_handle) = self.ctx.audit_handle.as_ref() {
            audit_task = audit_handle.do_task_audit();
        }
        self.upstream = self
            .ctx
            .site_ctx
            .site()
            .select_upstream(self.ctx.client_ip())
            .map_err(|_| ServerTaskError::InternalServerError("failed to select site upstream"))?;
        let req_host = self.req_host.clone();
        let origin = self
            .ctx
            .checkout_or_connect_h2(&mut self.task_notes, &self.upstream, &req_host)
            .await?;

        if audit_task
            && let Some(audit_handle) = self.ctx.audit_handle.as_ref()
            && let Some(reqmod) = audit_handle.icap_reqmod_client()
        {
            let http_config = H2ReqAdaptConfig {
                body_line_max_size: self.ctx.server_config.h1.body_line_max_len,
                trailer_max_size: self.ctx.server_config.h2.max_header_list_size as usize,
                rsp_head_recv_timeout: self.ctx.rsp_hdr_timeout(),
                req_add_no_via_header: true,
            };
            match reqmod
                .h2_adapter(
                    self.task_notes.worker_id(),
                    self.ctx.server_config.tcp_copy,
                    http_config,
                    self.ctx.idle_checker(&self.task_notes),
                )
                .await
            {
                Ok(mut adapter) => {
                    let mut adaptation_state =
                        ReqmodAdaptationRunState::new(self.task_notes.task_created_instant());
                    adapter.set_client_addr(self.task_notes.client_addr());
                    if let Some(username) = self.task_notes.raw_user_name() {
                        adapter.set_client_username(username.clone());
                    }
                    if let Some(username) = self.task_notes.tenant_user_name() {
                        adapter.set_tenant_username(username.clone());
                    }
                    return self
                        .forward_with_adaptation(
                            origin,
                            &req_host,
                            req,
                            clt_r,
                            clt_send_rsp,
                            adapter,
                            &mut adaptation_state,
                        )
                        .await;
                }
                Err(e) => {
                    if !reqmod.bypass() {
                        return Err(ServerTaskError::InternalAdapterError(e));
                    }
                }
            }
        }

        self.send_connect(origin, &req_host, req, clt_r, clt_send_rsp)
            .await
    }

    fn reply_local_error(
        &mut self,
        clt_send_rsp: &mut SendResponse<Bytes>,
        status: StatusCode,
        error: ProxyErrorType,
    ) {
        if let Some(status) = self.ctx.reply_local_error(clt_send_rsp, status, error) {
            self.ws_notes.rsp_status = status;
            self.send_error_response = false;
        }
    }

    fn reply_task_err(&mut self, clt_send_rsp: &mut SendResponse<Bytes>, e: &ServerTaskError) {
        if self.send_error_response
            && let Some((status, error)) = e.reply_status()
        {
            self.reply_local_error(clt_send_rsp, status, error);
        }
    }

    fn reply_denied(&mut self, clt_send_rsp: &mut SendResponse<Bytes>, status: StatusCode) {
        if self.send_error_response {
            self.reply_local_error(clt_send_rsp, status, ProxyErrorType::HttpRequestDenied);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_with_adaptation(
        &mut self,
        origin: OriginH2Sender,
        req_host: &Host,
        ups_req: Request<()>,
        clt_r: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
        icap_adapter: H2RequestAdapter<crate::serve::ServerIdleChecker>,
        adaptation_state: &mut ReqmodAdaptationRunState,
    ) -> ServerTaskResult<()> {
        match icap_adapter.xfer_connect(adaptation_state, ups_req).await {
            Ok(ReqmodAdaptationMidState::OriginalRequest(orig_req)) => {
                self.send_connect(origin, req_host, orig_req, clt_r, clt_send_rsp)
                    .await
            }
            Ok(ReqmodAdaptationMidState::AdaptedRequest(_, final_req)) => {
                self.send_connect(origin, req_host, final_req, clt_r, clt_send_rsp)
                    .await
            }
            Ok(ReqmodAdaptationMidState::HttpErrResponse(err_rsp, recv_body)) => {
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
    ) -> ServerTaskResult<()> {
        let mut parts = Response::new(()).into_parts().0;
        parts.version = Version::HTTP_2;
        parts.status = rsp.status;
        parts.headers = rsp.to_h2_headers();
        let response = Response::from_parts(parts, ());
        self.send_error_response = false;
        self.ws_notes.rsp_status = response.status().as_u16();
        if let Some(mut recv_body) = rsp_recv_body {
            let mut clt_send_stream = clt_send_rsp.send_response(response, false).map_err(|e| {
                ServerTaskError::ClientAppError(anyhow::anyhow!(
                    "send h2 response to client failed: {e}"
                ))
            })?;
            let mut body_transfer = recv_body.body_transfer(&mut clt_send_stream);
            (&mut body_transfer).await.map_err(|e| {
                ServerTaskError::InternalAdapterError(anyhow::anyhow!(
                    "read http error response from adapter failed: {e:?}"
                ))
            })?;
            self.clt_wr_bytes = body_transfer.copied_size();
            recv_body.save_connection().await;
        } else {
            clt_send_rsp.send_response(response, true).map_err(|e| {
                ServerTaskError::ClientAppError(anyhow::anyhow!(
                    "send h2 response to client failed: {e}"
                ))
            })?;
        }
        Ok(())
    }

    async fn send_connect(
        &mut self,
        origin: OriginH2Sender,
        req_host: &Host,
        ups_req: Request<()>,
        clt_r: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> ServerTaskResult<()> {
        let opened = match self
            .ctx
            .open_h2_stream(
                &mut self.task_notes,
                &self.upstream,
                req_host,
                origin,
                &ups_req,
                false,
            )
            .await
        {
            Ok(opened) => opened,
            Err(e) => {
                H2TaskContext::reset_unopened_stream(clt_send_rsp, &e);
                return Err(e);
            }
        };
        self.egress_notes = opened.egress_notes;
        self.task_notes.stage = ServerTaskStage::Connected;
        if self.ctx.server_config.flush_task_log_on_connected
            && let Some(log) = self.log_ctx()
        {
            log.log_connected();
        }
        self.ups_stream_id = Some(opened.rsp_fut.stream_id());
        let ups_w = opened.send_stream;

        let mut ups_recv_rsp = H2ResponseHeaderReceiver::new(opened.rsp_fut);
        let rsp = tokio::time::timeout(self.ctx.rsp_hdr_timeout(), ups_recv_rsp.recv_header())
            .await
            .map_err(|_| ServerTaskError::UpstreamAppTimeout("timeout to recv response head"))?
            .map_err(|e| {
                ServerTaskError::UpstreamAppError(anyhow::anyhow!(
                    "recv h2 response from upstream failed: {e}"
                ))
            })?;
        self.ws_notes.origin_status = rsp.status().as_u16();
        if rsp.status().is_informational() {
            return Err(ServerTaskError::UpstreamAppError(anyhow::anyhow!(
                "unsupported h2 informational response {}",
                rsp.status()
            )));
        }
        let body = ups_recv_rsp.take_body().ok_or_else(|| {
            ServerTaskError::UpstreamAppError(anyhow::anyhow!(
                "unsupported h2 informational response {}",
                rsp.status()
            ))
        })?;
        self.send_error_response = false;

        if !rsp.status().is_success() {
            return self.send_err_response(rsp, body, clt_send_rsp).await;
        }

        self.task_notes.stage = ServerTaskStage::Replying;
        if body.is_end_stream() {
            clt_send_rsp.send_response(rsp, true).map_err(|e| {
                ServerTaskError::ClientAppError(anyhow::anyhow!(
                    "send h2 response to client failed: {e}"
                ))
            })?;
            self.ws_notes.rsp_status = self.ws_notes.origin_status;
            return Ok(());
        }
        let clt_w = clt_send_rsp.send_response(rsp, false).map_err(|e| {
            ServerTaskError::ClientAppError(anyhow::anyhow!(
                "send h2 response to client failed: {e}"
            ))
        })?;
        self.ws_notes.rsp_status = self.ws_notes.origin_status;
        self.task_notes.mark_relaying();
        self.task_notes
            .foreach_req_stats(|s| s.req_ready.add_websocket());
        self.relay_streams(clt_r, clt_w, body, ups_w).await
    }

    async fn send_err_response(
        &mut self,
        rsp: Response<()>,
        ups_r: RecvStream,
        clt_send_rsp: &mut SendResponse<Bytes>,
    ) -> ServerTaskResult<()> {
        if ups_r.is_end_stream() {
            clt_send_rsp.send_response(rsp, true).map_err(|e| {
                ServerTaskError::ClientAppError(anyhow::anyhow!(
                    "send h2 response to client failed: {e}"
                ))
            })?;
            self.ws_notes.rsp_status = self.ws_notes.origin_status;
            return Ok(());
        }

        let clt_w = clt_send_rsp.send_response(rsp, false).map_err(|e| {
            ServerTaskError::ClientAppError(anyhow::anyhow!(
                "send h2 response to client failed: {e}"
            ))
        })?;
        self.ws_notes.rsp_status = self.ws_notes.origin_status;

        let mut rsp_body_transfer =
            H2BodyTransfer::new(ups_r, clt_w, self.ctx.server_config.tcp_copy.yield_size());
        let mut idle_interval = self.ctx.idle_wheel.register();
        let mut idle_count = 0;

        macro_rules! record_progress {
            () => {
                self.ups_rd_bytes = rsp_body_transfer.received_size();
                self.clt_wr_bytes = rsp_body_transfer.copied_size();
            };
        }

        loop {
            tokio::select! {
                biased;
                r = &mut rsp_body_transfer => {
                    record_progress!();
                    return r.map_err(ServerTaskError::response_h2_body_error);
                }
                n = idle_interval.tick() => {
                    if rsp_body_transfer.is_idle() {
                        idle_count += n;
                        if idle_count > self.task_notes.task_max_idle_count(self.ctx.server_config.task_idle_max_count) {
                            record_progress!();
                            return Err(ServerTaskError::Idle(idle_interval.period(), idle_count));
                        }
                    } else {
                        idle_count = 0;
                        rsp_body_transfer.reset_active();
                    }
                    if self.ctx.server_quit_policy.force_quit() {
                        record_progress!();
                        return Err(ServerTaskError::CanceledAsServerQuit);
                    }
                }
            }
        }
    }

    async fn relay_streams(
        &mut self,
        clt_r: RecvStream,
        clt_w: SendStream<Bytes>,
        ups_r: RecvStream,
        ups_w: SendStream<Bytes>,
    ) -> ServerTaskResult<()> {
        let yield_size = self.ctx.server_config.tcp_copy.yield_size();
        let mut c2u = H2BodyTransfer::new(clt_r, ups_w, yield_size);
        let mut u2c = H2BodyTransfer::new(ups_r, clt_w, yield_size);
        let mut idle_interval = self.ctx.idle_wheel.register();
        let mut log_interval = self.ctx.get_log_interval();
        let mut idle_count = 0;
        let mut c2u_done = false;
        let mut u2c_done = false;
        loop {
            tokio::select! {
                biased;
                r = &mut c2u, if !c2u_done => {
                    self.note_relay_copy(&c2u, &u2c);
                    r.map_err(ServerTaskError::request_h2_body_error)?;
                    c2u_done = true;
                    if !u2c_done
                        && let Some(log) = self.log_ctx()
                    {
                        log.log_client_shutdown();
                    }
                    if u2c_done {
                        return Ok(());
                    }
                }
                r = &mut u2c, if !u2c_done => {
                    self.note_relay_copy(&c2u, &u2c);
                    r.map_err(ServerTaskError::response_h2_body_error)?;
                    u2c_done = true;
                    if !c2u_done
                        && let Some(log) = self.log_ctx()
                    {
                        log.log_upstream_shutdown();
                    }
                    if c2u_done {
                        return Ok(());
                    }
                }
                n = idle_interval.tick() => {
                    self.note_relay_copy(&c2u, &u2c);
                    let idle = (c2u_done || c2u.is_idle()) && (u2c_done || u2c.is_idle());
                    if idle {
                        idle_count += n;
                        if idle_count > self.task_notes.task_max_idle_count(self.ctx.server_config.task_idle_max_count) {
                            return Err(ServerTaskError::Idle(idle_interval.period(), idle_count));
                        }
                    } else {
                        idle_count = 0;
                        c2u.reset_active();
                        u2c.reset_active();
                    }
                    if self.ctx.server_quit_policy.force_quit() {
                        return Err(ServerTaskError::CanceledAsServerQuit);
                    }
                }
                _ = log_interval.tick() => {
                    self.note_relay_copy(&c2u, &u2c);
                    if let Some(log) = self.log_ctx() {
                        log.log_periodic();
                    }
                }
            }
        }
    }

    fn note_relay_copy(&mut self, c2u: &H2BodyTransfer, u2c: &H2BodyTransfer) {
        self.clt_rd_bytes = c2u.received_size();
        self.ups_wr_bytes = c2u.copied_size();
        self.ups_rd_bytes = u2c.received_size();
        self.clt_wr_bytes = u2c.copied_size();
    }
}
