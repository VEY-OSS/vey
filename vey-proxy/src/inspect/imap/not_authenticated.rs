/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2024-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use anyhow::anyhow;
use tokio::io::{AsyncRead, AsyncWrite};

use vey_imap_proto::command::{Command, ParsedCommand};
use vey_imap_proto::response::{
    BadResponse, ByeResponse, CommandData, CommandResult, Response, ServerStatus,
};
use vey_io_ext::LimitedWriteExt;

use super::{
    Capability, CommandLineReceiveExt, ImapInterceptObject, ImapRelayBuf, ResponseAction,
    ResponseLineReceiveExt,
};
use crate::config::server::ServerConfig;
use crate::serve::{ServerTaskError, ServerTaskResult};

pub(super) enum ClientAction {
    Loop,
    Logout,
    Auth,
    StartTls,
    SendLiteral(u64),
    DiscardLiteral(u64),
}

impl ClientAction {
    /// A local BAD does not ask for a synchronizing literal. A non-synchronizing one is already
    /// on the stream and has to be dropped before the next command.
    fn after_local_reject(cmd: &Command) -> Self {
        match cmd.literal_arg {
            Some(literal) if !literal.wait_continuation => {
                ClientAction::DiscardLiteral(literal.size)
            }
            _ => ClientAction::Loop,
        }
    }
}

pub(super) enum InitiationStatus {
    ServerClose,
    ClientClose,
    StartTls,
    Authenticated,
    LocalClose(ServerTaskError),
}

impl<SC> ImapInterceptObject<SC>
where
    SC: ServerConfig + Send + Sync + 'static,
{
    pub(super) async fn relay_not_authenticated<CR, CW, UR, UW>(
        &mut self,
        clt_r: &mut CR,
        clt_w: &mut CW,
        ups_r: &mut UR,
        ups_w: &mut UW,
        relay_buf: &mut ImapRelayBuf,
    ) -> ServerTaskResult<InitiationStatus>
    where
        CR: AsyncRead + Unpin,
        CW: AsyncWrite + Unpin,
        UR: AsyncRead + Unpin,
        UW: AsyncWrite + Unpin,
    {
        match tokio::time::timeout(
            self.ctx.imap_interception().authenticate_timeout,
            self.do_relay_not_authenticated(clt_r, clt_w, ups_r, ups_w, relay_buf),
        )
        .await
        {
            Ok(v) => v,
            Err(_) => {
                let _ = ByeResponse::reply_blocked(clt_w).await;
                Ok(InitiationStatus::LocalClose(
                    ServerTaskError::ClientAppTimeout("timeout to enter IMAP authenticated state"),
                ))
            }
        }
    }

    pub(super) async fn do_relay_not_authenticated<CR, CW, UR, UW>(
        &mut self,
        clt_r: &mut CR,
        clt_w: &mut CW,
        ups_r: &mut UR,
        ups_w: &mut UW,
        relay_buf: &mut ImapRelayBuf,
    ) -> ServerTaskResult<InitiationStatus>
    where
        CR: AsyncRead + Unpin,
        CW: AsyncWrite + Unpin,
        UR: AsyncRead + Unpin,
        UW: AsyncWrite + Unpin,
    {
        loop {
            relay_buf.cmd_recv_buf.consume_line();
            relay_buf.rsp_recv_buf.consume_line();
            tokio::select! {
                r = relay_buf.cmd_recv_buf.recv_cmd_line(clt_r) => {
                    let line = r?;
                    if let Some(mut cmd) = self.cmd_pipeline.take_ongoing_command() {
                        self.handle_cmd_continue_line(line, &mut cmd, clt_w, ups_w).await?;
                        if let Some(literal) = cmd.literal_arg {
                            self.cmd_pipeline.set_ongoing_command(cmd);
                            if !literal.wait_continuation {
                                self.relay_client_literal(literal.size, clt_r, clt_w, ups_w, relay_buf).await?;
                            }
                        } else {
                            let is_auth = cmd.parsed == ParsedCommand::Auth;
                            self.cmd_pipeline.insert_completed(cmd);
                            if is_auth
                                && let Some(status) = self
                                    .wait_relay_authenticate_response(
                                        clt_r, clt_w, ups_r, ups_w, relay_buf,
                                    )
                                    .await?
                            {
                                return Ok(status);
                            }
                        }
                    } else {
                        match self.handle_not_authenticated_cmd_line(line, clt_w, ups_w).await? {
                            ClientAction::Auth => {
                                if let Some(status) = self.wait_relay_authenticate_response(
                                    clt_r,
                                    clt_w,
                                    ups_r,
                                    ups_w,
                                    relay_buf,
                                ).await? {
                                    return Ok(status);
                                }
                            }
                            ClientAction::StartTls => {
                                if let Some(status) = self.wait_relay_starttls_response(
                                    clt_w,
                                    ups_r,
                                    relay_buf,
                                ).await? {
                                    return Ok(status);
                                }
                            }
                            ClientAction::Logout => {
                                return Ok(InitiationStatus::ClientClose);
                            }
                            ClientAction::SendLiteral(size) => {
                                self.relay_client_literal(size, clt_r, clt_w, ups_w, relay_buf).await?;
                            }
                            ClientAction::DiscardLiteral(size) => {
                                self.discard_client_literal(size, clt_r, relay_buf).await?;
                            }
                            ClientAction::Loop => {}
                        }
                    }
                }
                r = relay_buf.rsp_recv_buf.recv_rsp_line(ups_r) => {
                    let line = r?;
                    if let Some(mut rsp) = self.cmd_pipeline.take_ongoing_response() {
                        self.handle_rsp_continue_line(line, &mut rsp, clt_w).await?;
                        if let Some(size) = rsp.literal_data {
                            self.cmd_pipeline.set_ongoing_response(rsp);
                            self.relay_server_literal(size, clt_w, ups_r, relay_buf).await?;
                        }
                    } else {
                        match self.handle_rsp_line(line, clt_w).await? {
                            ResponseAction::Loop => {
                                if self.authenticated {
                                    return Ok(InitiationStatus::Authenticated);
                                }
                            }
                            ResponseAction::Close => return Ok(InitiationStatus::ServerClose),
                            ResponseAction::SendLiteral(size) => {
                                self.relay_server_literal(size, clt_w, ups_r,  relay_buf).await?;
                            }
                            ResponseAction::RecvClientLiteral(size) => {
                                 self.relay_client_literal(size, clt_r, clt_w, ups_w, relay_buf).await?;
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn handle_not_authenticated_cmd_line<CW, UW>(
        &mut self,
        line: &[u8],
        clt_w: &mut CW,
        ups_w: &mut UW,
    ) -> ServerTaskResult<ClientAction>
    where
        CW: AsyncWrite + Unpin,
        UW: AsyncWrite + Unpin,
    {
        match Command::parse_line(line) {
            Ok(cmd) => {
                let mut action = ClientAction::Loop;
                match cmd.parsed {
                    ParsedCommand::Capability | ParsedCommand::NoOperation | ParsedCommand::Id => {
                        self.cmd_pipeline.insert_completed(cmd);
                    }
                    ParsedCommand::Logout => {
                        self.cmd_pipeline.insert_completed(cmd);
                        action = ClientAction::Logout;
                    }
                    ParsedCommand::StartTls => {
                        if self.from_starttls {
                            BadResponse::reply_invalid_command(clt_w, cmd.tag.as_str())
                                .await
                                .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                            return Ok(ClientAction::after_local_reject(&cmd));
                        } else {
                            self.cmd_pipeline.insert_completed(cmd);
                        }
                        action = ClientAction::StartTls;
                    }
                    ParsedCommand::Auth => {
                        if let Some(literal) = cmd.literal_arg {
                            if !literal.wait_continuation {
                                action = ClientAction::SendLiteral(literal.size);
                            }
                            self.cmd_pipeline.set_ongoing_command(cmd);
                        } else {
                            self.cmd_pipeline.insert_completed(cmd);
                            action = ClientAction::Auth;
                        }
                    }
                    ParsedCommand::Login => {
                        if let Some(literal) = cmd.literal_arg {
                            if !literal.wait_continuation {
                                action = ClientAction::SendLiteral(literal.size);
                            }
                            self.cmd_pipeline.set_ongoing_command(cmd);
                        } else {
                            self.cmd_pipeline.insert_completed(cmd);
                        }
                    }
                    _ => {
                        BadResponse::reply_invalid_command(clt_w, cmd.tag.as_str())
                            .await
                            .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                        return Ok(ClientAction::after_local_reject(&cmd));
                    }
                }

                ups_w
                    .write_all_flush(line)
                    .await
                    .map_err(ServerTaskError::UpstreamWriteFailed)?;
                Ok(action)
            }
            Err(e) => {
                let _ = ByeResponse::reply_client_protocol_error(clt_w).await;
                Err(ServerTaskError::ClientAppError(anyhow!(
                    "invalid IMAP command line: {e}"
                )))
            }
        }
    }

    async fn wait_relay_starttls_response<CW, UR>(
        &mut self,
        clt_w: &mut CW,
        ups_r: &mut UR,
        relay_buf: &mut ImapRelayBuf,
    ) -> ServerTaskResult<Option<InitiationStatus>>
    where
        CW: AsyncWrite + Unpin,
        UR: AsyncRead + Unpin,
    {
        loop {
            relay_buf.rsp_recv_buf.consume_line();
            let line = relay_buf.rsp_recv_buf.recv_rsp_line(ups_r).await?;
            if let Some(mut rsp) = self.cmd_pipeline.take_ongoing_response() {
                self.handle_rsp_continue_line(line, &mut rsp, clt_w).await?;
                if let Some(size) = rsp.literal_data {
                    self.cmd_pipeline.set_ongoing_response(rsp);
                    self.relay_server_literal(size, clt_w, ups_r, relay_buf)
                        .await?;
                }
                continue;
            }
            let rsp = match Response::parse_line(line) {
                Ok(rsp) => rsp,
                Err(e) => {
                    let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                    return Err(ServerTaskError::UpstreamAppError(anyhow!(
                        "invalid IMAP STARTTLS response line: {e}"
                    )));
                }
            };

            match rsp {
                Response::CommandResult(r) => {
                    let Some(cmd) = self.cmd_pipeline.remove(&r.tag) else {
                        let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                        return Err(ServerTaskError::UpstreamAppError(anyhow!(
                            "unexpected IMAP command result for tag {}",
                            r.tag
                        )));
                    };
                    if cmd.parsed != ParsedCommand::StartTls {
                        let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                        return Err(ServerTaskError::UpstreamAppError(anyhow!(
                            "unexpected IMAP command result for STARTTLS command"
                        )));
                    }

                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                    return match r.result {
                        CommandResult::Success => Ok(Some(InitiationStatus::StartTls)),
                        CommandResult::Fail => Ok(None),
                        CommandResult::ProtocolError => Ok(None),
                    };
                }
                Response::ServerStatus(ServerStatus::Close) => {
                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                    return Ok(Some(InitiationStatus::ServerClose));
                }
                Response::ServerStatus(_s) => {
                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                }
                Response::CommandData(d) => {
                    if d.command_data == CommandData::Capability {
                        self.write_capability_response(line, clt_w).await?;
                    } else {
                        clt_w
                            .write_all_flush(line)
                            .await
                            .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                    }
                    if let Some(size) = d.literal_data {
                        self.cmd_pipeline.set_ongoing_response(d);
                        self.relay_server_literal(size, clt_w, ups_r, relay_buf)
                            .await?;
                    }
                }
                Response::ContinuationRequest => {
                    let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                    return Err(ServerTaskError::UpstreamAppError(anyhow!(
                        "unexpected IMAP continuation request response for STARTTLS command",
                    )));
                }
            }
        }
    }

    async fn wait_relay_authenticate_response<CR, CW, UR, UW>(
        &mut self,
        clt_r: &mut CR,
        clt_w: &mut CW,
        ups_r: &mut UR,
        ups_w: &mut UW,
        relay_buf: &mut ImapRelayBuf,
    ) -> ServerTaskResult<Option<InitiationStatus>>
    where
        CR: AsyncRead + Unpin,
        CW: AsyncWrite + Unpin,
        UR: AsyncRead + Unpin,
        UW: AsyncWrite + Unpin,
    {
        loop {
            relay_buf.rsp_recv_buf.consume_line();
            let line = relay_buf.rsp_recv_buf.recv_rsp_line(ups_r).await?;
            if let Some(mut rsp) = self.cmd_pipeline.take_ongoing_response() {
                self.handle_rsp_continue_line(line, &mut rsp, clt_w).await?;
                if let Some(size) = rsp.literal_data {
                    self.cmd_pipeline.set_ongoing_response(rsp);
                    self.relay_server_literal(size, clt_w, ups_r, relay_buf)
                        .await?;
                }
                continue;
            }
            let rsp = match Response::parse_line(line) {
                Ok(rsp) => rsp,
                Err(e) => {
                    let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                    return Err(ServerTaskError::UpstreamAppError(anyhow!(
                        "invalid IMAP AUTHENTICATE response line: {e}"
                    )));
                }
            };

            match rsp {
                Response::CommandResult(r) => {
                    let Some(cmd) = self.cmd_pipeline.remove(&r.tag) else {
                        let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                        return Err(ServerTaskError::UpstreamAppError(anyhow!(
                            "unexpected IMAP command result for tag {}",
                            r.tag
                        )));
                    };
                    if cmd.parsed != ParsedCommand::Auth {
                        let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                        return Err(ServerTaskError::UpstreamAppError(anyhow!(
                            "unexpected IMAP command result for command {}",
                            cmd
                        )));
                    }

                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                    return match r.result {
                        CommandResult::Success => {
                            self.authenticated = true;
                            Ok(Some(InitiationStatus::Authenticated))
                        }
                        CommandResult::Fail => Ok(None),
                        CommandResult::ProtocolError => Ok(None),
                    };
                }
                Response::ServerStatus(ServerStatus::Close) => {
                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                    return Ok(Some(InitiationStatus::ServerClose));
                }
                Response::ServerStatus(_s) => {
                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                }
                Response::CommandData(d) => {
                    if d.command_data == CommandData::Capability {
                        self.write_capability_response(line, clt_w).await?;
                    } else {
                        clt_w
                            .write_all_flush(line)
                            .await
                            .map_err(ServerTaskError::ClientTcpWriteFailed)?;
                    }
                    if let Some(size) = d.literal_data {
                        self.cmd_pipeline.set_ongoing_response(d);
                        self.relay_server_literal(size, clt_w, ups_r, relay_buf)
                            .await?;
                    }
                }
                Response::ContinuationRequest => {
                    clt_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::ClientTcpWriteFailed)?;

                    relay_buf.cmd_recv_buf.consume_line();
                    let line = relay_buf.cmd_recv_buf.recv_cmd_line(clt_r).await?;
                    // the client may send a single "*\r\n" to cancel,
                    // but the server is always required to send final response
                    ups_w
                        .write_all_flush(line)
                        .await
                        .map_err(ServerTaskError::UpstreamWriteFailed)?;
                }
            }
        }
    }

    pub(super) async fn write_capability_response<CW>(
        &mut self,
        line: &[u8],
        clt_w: &mut CW,
    ) -> ServerTaskResult<()>
    where
        CW: AsyncWrite + Unpin,
    {
        let orig = match std::str::from_utf8(line) {
            Ok(s) => s.trim_end(),
            Err(e) => {
                let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
                return Err(ServerTaskError::UpstreamAppError(anyhow!(
                    "invalid IMAP response line: {e}"
                )));
            }
        };

        const PREFIX: &str = "* CAPABILITY ";
        if orig.len() < PREFIX.len()
            || !orig.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
        {
            let _ = ByeResponse::reply_upstream_protocol_error(clt_w).await;
            return Err(ServerTaskError::UpstreamAppError(anyhow!(
                "invalid IMAP CAPABILITY response line prefix"
            )));
        }
        let list = &orig[PREFIX.len()..];

        let mut new_cap = Capability::default();

        let mut new_line = Vec::with_capacity(line.len());
        new_line.extend_from_slice(b"* CAPABILITY");
        for item in list.split(' ') {
            if item.is_empty() {
                continue;
            }
            if let Some(cap) = new_cap.check_supported(item, false) {
                new_line.push(b' ');
                new_line.extend_from_slice(cap.as_bytes());
            }
        }
        self.capability = new_cap;

        new_line.extend_from_slice(b"\r\n");
        clt_w
            .write_all_flush(&new_line)
            .await
            .map_err(ServerTaskError::ClientTcpWriteFailed)
    }
}
