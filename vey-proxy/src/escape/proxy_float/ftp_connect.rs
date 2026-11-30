/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use async_trait::async_trait;

use vey_io_ext::LimitedStream;

use super::{ArcNextProxyPeer, ProxyFloatEscaper};
use crate::escape::EgressNotes;
use crate::module::ftp_over_http::{
    ArcFtpTaskRemoteControlStats, ArcFtpTaskRemoteTransferStats, BoxFtpRemoteConnection,
    FtpConnectContext, FtpControlRemoteWrapperStats, FtpTransferRemoteWrapperStats,
};
use crate::module::tcp_connect::{TcpConnectError, TcpConnectTaskConf};
use crate::serve::ServerTaskNotes;

pub(crate) struct ProxyFloatFtpConnectContext {
    escaper: Arc<ProxyFloatEscaper>,
    peer: ArcNextProxyPeer,
    control_egress_notes: EgressNotes,
    transfer_egress_notes: EgressNotes,
}

impl ProxyFloatFtpConnectContext {
    pub(crate) fn new(escaper: Arc<ProxyFloatEscaper>, peer: ArcNextProxyPeer) -> Self {
        let mut control_egress_notes = EgressNotes::default();
        control_egress_notes
            .escaper
            .clone_from(&escaper.config.name);
        let mut transfer_egress_notes = EgressNotes::default();
        transfer_egress_notes
            .escaper
            .clone_from(&escaper.config.name);
        ProxyFloatFtpConnectContext {
            escaper,
            peer,
            control_egress_notes,
            transfer_egress_notes,
        }
    }
}

#[async_trait]
impl FtpConnectContext for ProxyFloatFtpConnectContext {
    async fn new_control_connection(
        &mut self,
        task_conf: &TcpConnectTaskConf<'_>,
        task_notes: &ServerTaskNotes,
        task_stats: ArcFtpTaskRemoteControlStats,
    ) -> Result<BoxFtpRemoteConnection, TcpConnectError> {
        let stream = self
            .peer
            .nested_tcp_connect(
                &self.escaper,
                task_conf,
                &mut self.control_egress_notes,
                task_notes,
            )
            .await?;

        let mut wrapper_stats = FtpControlRemoteWrapperStats::new(task_stats);
        wrapper_stats.push_user_io_stats(self.escaper.fetch_user_upstream_io_stats(task_notes));
        let wrapper_stats = Arc::new(wrapper_stats);

        let stream = LimitedStream::new(tokio::io::join(stream.0, stream.1), wrapper_stats);
        Ok(Box::new(stream))
    }

    fn fetch_control_egress_notes(&self, egress_notes: &mut EgressNotes) {
        egress_notes.clone_from(&self.control_egress_notes);
    }

    async fn new_transfer_connection(
        &mut self,
        task_conf: &TcpConnectTaskConf<'_>,
        task_notes: &ServerTaskNotes,
        task_stats: ArcFtpTaskRemoteTransferStats,
    ) -> Result<BoxFtpRemoteConnection, TcpConnectError> {
        let stream = self
            .peer
            .nested_tcp_connect(
                &self.escaper,
                task_conf,
                &mut self.transfer_egress_notes,
                task_notes,
            )
            .await?;

        let mut wrapper_stats = FtpTransferRemoteWrapperStats::new(task_stats);
        wrapper_stats.push_user_io_stats(self.escaper.fetch_user_upstream_io_stats(task_notes));
        let wrapper_stats = Arc::new(wrapper_stats);

        let stream = LimitedStream::new(tokio::io::join(stream.0, stream.1), wrapper_stats);
        Ok(Box::new(stream))
    }

    fn fetch_transfer_egress_notes(&self, egress_notes: &mut EgressNotes) {
        egress_notes.clone_from(&self.transfer_egress_notes);
    }
}
