/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use anyhow::anyhow;
use tokio::time::Instant;

use vey_keyless_protocol::{KeylessRequest, KeylessRequestBuilder};

use super::{
    BenchTaskContext, KeylessCloudflareArgs, KeylessConnectionPool, KeylessHistogramRecorder,
    KeylessRuntimeStats, MultiplexTransfer, SimplexTransfer,
};
use crate::opts::ProcArgs;
use crate::target::BenchError;

pub(super) struct KeylessCloudflareTaskContext {
    args: Arc<KeylessCloudflareArgs>,
    proc_args: Arc<ProcArgs>,

    pool: Option<Arc<KeylessConnectionPool>>,
    multiplex: Option<Arc<MultiplexTransfer>>,
    simplex: Option<SimplexTransfer>,

    conn_used_times: u64,
    request_message: KeylessRequest,

    runtime_stats: Arc<KeylessRuntimeStats>,
    histogram_recorder: KeylessHistogramRecorder,
}

impl Drop for KeylessCloudflareTaskContext {
    fn drop(&mut self) {
        if self.conn_used_times > 0 {
            self.histogram_recorder
                .record_conn_used_times(self.conn_used_times);
            self.conn_used_times = 0;
        }
    }
}

impl KeylessCloudflareTaskContext {
    pub(super) fn new(
        args: &Arc<KeylessCloudflareArgs>,
        proc_args: &Arc<ProcArgs>,
        runtime_stats: &Arc<KeylessRuntimeStats>,
        histogram_recorder: KeylessHistogramRecorder,
        pool: Option<Arc<KeylessConnectionPool>>,
    ) -> anyhow::Result<Self> {
        let opcode = args.global.action.cloudflare_opcode()?;
        let request_builder = KeylessRequestBuilder::with_ski(args.global.subject_key_id(), opcode);
        let request_message = request_builder.build(&args.global.payload)?;
        Ok(KeylessCloudflareTaskContext {
            args: Arc::clone(args),
            proc_args: Arc::clone(proc_args),
            pool,
            multiplex: None,
            simplex: None,
            conn_used_times: 0,
            request_message,
            runtime_stats: Arc::clone(runtime_stats),
            histogram_recorder,
        })
    }

    async fn fetch_multiplex_handle(&mut self) -> anyhow::Result<Arc<MultiplexTransfer>> {
        if let Some(pool) = &self.pool {
            return pool.fetch_handle().await;
        }

        if let Some(handle) = &self.multiplex {
            if !handle.is_closed() {
                self.conn_used_times += 1;
                return Ok(handle.clone());
            }
            self.multiplex = None;
        }

        if self.conn_used_times > 0 {
            self.histogram_recorder
                .record_conn_used_times(self.conn_used_times);
            self.conn_used_times = 0;
        }

        self.runtime_stats.add_conn_attempt();
        let handle = match tokio::time::timeout(
            self.args.connect_timeout,
            self.args
                .new_multiplex_keyless_connection(&self.runtime_stats, &self.proc_args),
        )
        .await
        {
            Ok(Ok(h)) => Arc::new(h),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(anyhow!("timeout to get new connection")),
        };
        self.runtime_stats.add_conn_success();

        self.multiplex = Some(handle.clone());
        self.conn_used_times += 1;
        Ok(handle)
    }

    async fn fetch_simplex_connection(&mut self) -> anyhow::Result<SimplexTransfer> {
        if let Some(mut c) = self.simplex.take()
            && !c.is_closed()
        {
            self.conn_used_times += 1;
            return Ok(c);
        }

        if self.conn_used_times > 0 {
            self.histogram_recorder
                .record_conn_used_times(self.conn_used_times);
            self.conn_used_times = 0;
        }

        self.runtime_stats.add_conn_attempt();
        match tokio::time::timeout(
            self.args.connect_timeout,
            self.args
                .new_simplex_keyless_connection(&self.runtime_stats, &self.proc_args),
        )
        .await
        {
            Ok(Ok(c)) => {
                self.runtime_stats.add_conn_success();
                self.conn_used_times += 1;
                Ok(c)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("timeout to get new connection")),
        }
    }

    async fn do_run_multiplex(&self, handle: &MultiplexTransfer) -> anyhow::Result<Vec<u8>> {
        match tokio::time::timeout(
            self.args.timeout,
            handle.send_request(self.request_message.clone()),
        )
        .await
        {
            Ok(Ok(rsp)) => {
                let id = rsp.id();
                rsp.into_data()
                    .map_err(|e| anyhow!("{}/{id} error: {e}", handle.local_addr()))
            }
            Ok(Err(id)) => match handle.fetch_error() {
                Some(e) => Err(anyhow!("{}/{id} error: {e}", handle.local_addr())),
                None => Err(anyhow!(
                    "{}/{id}: we get no response but no error reported",
                    handle.local_addr()
                )),
            },
            Err(_) => Err(anyhow!("{}: request timed out", handle.local_addr())),
        }
    }

    async fn do_run_simplex(
        &mut self,
        connection: &mut SimplexTransfer,
    ) -> anyhow::Result<Vec<u8>> {
        match tokio::time::timeout(
            self.args.timeout,
            connection.send_request(&mut self.request_message),
        )
        .await
        {
            Ok(Ok(data)) => Ok(data),
            Ok(Err(e)) => Err(anyhow!("{} error: {e}", connection.local_addr())),
            Err(_) => Err(anyhow!("{}: request timed out", connection.local_addr())),
        }
    }
}

impl BenchTaskContext for KeylessCloudflareTaskContext {
    fn mark_task_start(&self) {
        self.runtime_stats.add_task_total();
        self.runtime_stats.inc_task_alive();
    }

    fn mark_task_passed(&self) {
        self.runtime_stats.add_task_passed();
        self.runtime_stats.dec_task_alive();
    }

    fn mark_task_failed(&self) {
        self.runtime_stats.add_task_failed();
        self.runtime_stats.dec_task_alive();
    }

    async fn run(&mut self, task_id: usize, time_started: Instant) -> Result<(), BenchError> {
        if self.args.no_multiplex {
            let mut connection = self
                .fetch_simplex_connection()
                .await
                .map_err(BenchError::Fatal)?;

            match self.do_run_simplex(&mut connection).await {
                Ok(data) => {
                    let total_time = time_started.elapsed();
                    self.simplex = Some(connection);
                    self.histogram_recorder.record_total_time(total_time);
                    self.args
                        .global
                        .check_result(task_id, data, &self.proc_args)
                        .map_err(BenchError::Task)
                }
                Err(e) => Err(BenchError::Task(e)),
            }
        } else {
            let handle = self
                .fetch_multiplex_handle()
                .await
                .map_err(BenchError::Fatal)?;

            match self.do_run_multiplex(&handle).await {
                Ok(data) => {
                    let total_time = time_started.elapsed();
                    self.histogram_recorder.record_total_time(total_time);
                    self.args
                        .global
                        .check_result(task_id, data, &self.proc_args)
                        .map_err(BenchError::Task)
                }
                Err(e) => {
                    self.multiplex = None;
                    Err(BenchError::Task(e))
                }
            }
        }
    }
}
