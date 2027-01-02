/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026-2027 VEY-OSS Developers.
 */

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use vey_io_ext::{LimitedReaderStats, LimitedRecvStats, LimitedSendStats, LimitedWriterStats};
use vey_statsd_client::StatsdClient;

use crate::module::ssl::SslSessionStats;
use crate::report::{
    JsonObject, connections_object, insert, json_u64, keys, tcp_traffic_stats, udp_traffic_stats,
};
use crate::summary::{KvRow, print_kv_section, print_tcp_traffic, print_udp_traffic};
use crate::target::BenchRuntimeStats;

#[derive(Default)]
struct HttpUdpIoStats {
    send_bytes: AtomicU64,
    send_packets: AtomicU64,
    send_bytes_total: AtomicU64,
    send_packets_total: AtomicU64,
    recv_bytes: AtomicU64,
    recv_packets: AtomicU64,
    recv_bytes_total: AtomicU64,
    recv_packets_total: AtomicU64,
}

#[derive(Default)]
struct HttpTcpIoStats {
    read: AtomicU64,
    write: AtomicU64,
    read_total: AtomicU64,
    write_total: AtomicU64,
}

enum HttpIoStats {
    Tcp(HttpTcpIoStats),
    #[allow(unused)]
    Udp(HttpUdpIoStats),
}

/// HTTP status codes are three digits, so slots cover 0-999.
const HTTP_STATUS_SLOTS: usize = 1000;

struct HttpStatusStats {
    counts: [AtomicU64; HTTP_STATUS_SLOTS],
    totals: [AtomicU64; HTTP_STATUS_SLOTS],
    other: AtomicU64,
    other_total: AtomicU64,
}

impl Default for HttpStatusStats {
    fn default() -> Self {
        HttpStatusStats {
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            totals: std::array::from_fn(|_| AtomicU64::new(0)),
            other: AtomicU64::new(0),
            other_total: AtomicU64::new(0),
        }
    }
}

impl HttpStatusStats {
    fn add(&self, code: u16) {
        if let Some(slot) = self.counts.get(code as usize) {
            slot.fetch_add(1, Ordering::Relaxed);
        } else {
            self.other.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> Vec<(u16, u64)> {
        let mut rows = Vec::new();
        for (code, (count, total)) in self.counts.iter().zip(self.totals.iter()).enumerate() {
            let n = total.load(Ordering::Relaxed) + count.load(Ordering::Relaxed);
            if n > 0 {
                rows.push((code as u16, n));
            }
        }
        rows
    }

    fn other_count(&self) -> u64 {
        self.other_total.load(Ordering::Relaxed) + self.other.load(Ordering::Relaxed)
    }

    fn emit(&self, client: &mut StatsdClient, target: &'static str) {
        const TAG_NAME_TARGET: &str = "target";
        const TAG_NAME_CODE: &str = "code";

        for (code, (count, total)) in self.counts.iter().zip(self.totals.iter()).enumerate() {
            let n = count.swap(0, Ordering::Relaxed);
            if n == 0 {
                continue;
            }
            total.fetch_add(n, Ordering::Relaxed);
            client
                .count("http.status", n)
                .with_tag(TAG_NAME_TARGET, target)
                .with_tag(TAG_NAME_CODE, code.to_string())
                .send();
        }

        let other = self.other.swap(0, Ordering::Relaxed);
        if other > 0 {
            self.other_total.fetch_add(other, Ordering::Relaxed);
            client
                .count("http.status", other)
                .with_tag(TAG_NAME_TARGET, target)
                .with_tag(TAG_NAME_CODE, "other")
                .send();
        }
    }
}

pub(crate) struct HttpRuntimeStats {
    target: &'static str,
    task_total: AtomicU64,
    task_alive: AtomicI64,
    task_passed: AtomicU64,
    task_failed: AtomicU64,
    conn_attempt: AtomicU64,
    conn_attempt_total: AtomicU64,
    conn_success: AtomicU64,
    conn_success_total: AtomicU64,

    pub(crate) target_ssl_session: SslSessionStats,
    pub(crate) proxy_ssl_session: SslSessionStats,

    conn_close_error: AtomicU64,
    conn_close_timeout: AtomicU64,

    status: HttpStatusStats,

    io: HttpIoStats,
}

impl HttpRuntimeStats {
    pub(crate) fn new_tcp(target: &'static str) -> Self {
        HttpRuntimeStats::with_io(target, HttpIoStats::Tcp(HttpTcpIoStats::default()))
    }

    #[cfg(feature = "quic")]
    pub(crate) fn new_udp(target: &'static str) -> Self {
        HttpRuntimeStats::with_io(target, HttpIoStats::Udp(HttpUdpIoStats::default()))
    }

    fn with_io(target: &'static str, io: HttpIoStats) -> Self {
        HttpRuntimeStats {
            target,
            task_total: AtomicU64::new(0),
            task_alive: AtomicI64::new(0),
            task_passed: AtomicU64::new(0),
            task_failed: AtomicU64::new(0),
            conn_attempt: AtomicU64::new(0),
            conn_attempt_total: AtomicU64::new(0),
            conn_success: AtomicU64::new(0),
            conn_success_total: AtomicU64::new(0),
            target_ssl_session: Default::default(),
            proxy_ssl_session: Default::default(),
            conn_close_error: AtomicU64::new(0),
            conn_close_timeout: AtomicU64::new(0),
            status: HttpStatusStats::default(),
            io,
        }
    }

    pub(crate) fn add_status(&self, code: u16) {
        self.status.add(code);
    }

    pub(crate) fn add_task_total(&self) {
        self.task_total.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_task_alive(&self) {
        self.task_alive.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn dec_task_alive(&self) {
        self.task_alive.fetch_sub(1, Ordering::Relaxed);
    }

    pub(crate) fn add_task_passed(&self) {
        self.task_passed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_task_failed(&self) {
        self.task_failed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_conn_attempt(&self) {
        self.conn_attempt.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_conn_success(&self) {
        self.conn_success.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_conn_close_fail(&self) {
        self.conn_close_error.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_conn_close_timeout(&self) {
        self.conn_close_timeout.fetch_add(1, Ordering::Relaxed);
    }
}

impl LimitedReaderStats for HttpRuntimeStats {
    fn add_read_bytes(&self, size: usize) {
        if let HttpIoStats::Tcp(tcp) = &self.io {
            tcp.read.fetch_add(size as u64, Ordering::Relaxed);
        }
    }
}

impl LimitedWriterStats for HttpRuntimeStats {
    fn add_write_bytes(&self, size: usize) {
        if let HttpIoStats::Tcp(tcp) = &self.io {
            tcp.write.fetch_add(size as u64, Ordering::Relaxed);
        }
    }
}

impl LimitedSendStats for HttpRuntimeStats {
    fn add_send_bytes(&self, size: usize) {
        if let HttpIoStats::Udp(udp) = &self.io {
            udp.send_bytes.fetch_add(size as u64, Ordering::Relaxed);
        }
    }

    fn add_send_packets(&self, n: usize) {
        if let HttpIoStats::Udp(udp) = &self.io {
            udp.send_packets.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
}

impl LimitedRecvStats for HttpRuntimeStats {
    fn add_recv_bytes(&self, size: usize) {
        if let HttpIoStats::Udp(udp) = &self.io {
            udp.recv_bytes.fetch_add(size as u64, Ordering::Relaxed);
        }
    }

    fn add_recv_packets(&self, n: usize) {
        if let HttpIoStats::Udp(udp) = &self.io {
            udp.recv_packets.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
}

impl BenchRuntimeStats for HttpRuntimeStats {
    fn emit(&self, client: &mut StatsdClient) {
        const TAG_NAME_TARGET: &str = "target";

        macro_rules! emit_count {
            ($field:ident, $name:literal) => {
                let $field = self.$field.swap(0, Ordering::Relaxed);
                client
                    .count(concat!("http.", $name), $field)
                    .with_tag(TAG_NAME_TARGET, self.target)
                    .send();
            };
        }

        let task_alive = self.task_alive.load(Ordering::Relaxed);
        client
            .gauge("http.task.alive", task_alive)
            .with_tag(TAG_NAME_TARGET, self.target)
            .send();

        emit_count!(task_total, "task.total");
        emit_count!(task_passed, "task.passed");
        emit_count!(task_failed, "task.failed");
        emit_count!(conn_attempt, "connection.attempt");
        self.conn_attempt_total
            .fetch_add(conn_attempt, Ordering::Relaxed);
        emit_count!(conn_success, "connection.success");
        self.conn_success_total
            .fetch_add(conn_success, Ordering::Relaxed);

        macro_rules! emit_io_count {
            ($obj:ident, $field:ident, $name:literal) => {
                let $field = $obj.$field.swap(0, Ordering::Relaxed);
                client
                    .count(concat!("http.", $name), $field)
                    .with_tag(TAG_NAME_TARGET, self.target)
                    .send();
            };
        }

        match &self.io {
            HttpIoStats::Tcp(tcp) => {
                emit_io_count!(tcp, write, "io.tcp.write");
                tcp.write_total.fetch_add(write, Ordering::Relaxed);
                emit_io_count!(tcp, read, "io.tcp.read");
                tcp.read_total.fetch_add(read, Ordering::Relaxed);
            }
            HttpIoStats::Udp(udp) => {
                emit_io_count!(udp, send_bytes, "io.udp.send_bytes");
                udp.send_bytes_total
                    .fetch_add(send_bytes, Ordering::Relaxed);
                emit_io_count!(udp, send_packets, "io.udp.send_packets");
                udp.send_packets_total
                    .fetch_add(send_packets, Ordering::Relaxed);
                emit_io_count!(udp, recv_bytes, "io.udp.recv_bytes");
                udp.recv_bytes_total
                    .fetch_add(recv_bytes, Ordering::Relaxed);
                emit_io_count!(udp, recv_packets, "io.udp.recv_packets");
                udp.recv_packets_total
                    .fetch_add(recv_packets, Ordering::Relaxed);
            }
        }

        self.status.emit(client, self.target);
    }

    fn summary(&self, total_time: Duration) {
        let total_secs = total_time.as_secs_f64();

        let total_attempt = self.conn_attempt_total.load(Ordering::Relaxed)
            + self.conn_attempt.load(Ordering::Relaxed);
        let total_success = self.conn_success_total.load(Ordering::Relaxed)
            + self.conn_success.load(Ordering::Relaxed);
        let mut conn_rows = vec![
            KvRow::new("Attempt count", total_attempt),
            KvRow::new("Success count", total_success),
            KvRow::new(
                "Success ratio",
                format!(
                    "{:.2}%",
                    (total_success as f64 / total_attempt as f64) * 100.0
                ),
            ),
            KvRow::new(
                "Success rate",
                format!("{:.3}/s", total_success as f64 / total_secs),
            ),
        ];
        let close_error = self.conn_close_error.load(Ordering::Relaxed);
        if close_error > 0 {
            conn_rows.push(KvRow::new("Close error", close_error));
        }
        let close_timeout = self.conn_close_timeout.load(Ordering::Relaxed);
        if close_timeout > 0 {
            conn_rows.push(KvRow::new("Close timeout", close_timeout));
        }
        print_kv_section("# Connections", &conn_rows);

        let mut status_rows: Vec<KvRow> = self
            .status
            .snapshot()
            .into_iter()
            .map(|(code, count)| KvRow::new(code.to_string(), count))
            .collect();
        let other = self.status.other_count();
        if other > 0 {
            status_rows.push(KvRow::new("other", other));
        }
        print_kv_section("# Status Codes", &status_rows);

        self.proxy_ssl_session.summary("PROXY TLS");
        self.target_ssl_session.summary("TARGET TLS");

        match &self.io {
            HttpIoStats::Tcp(tcp) => {
                let send_bytes =
                    tcp.write_total.load(Ordering::Relaxed) + tcp.write.load(Ordering::Relaxed);
                let recv_bytes =
                    tcp.read_total.load(Ordering::Relaxed) + tcp.read.load(Ordering::Relaxed);
                print_tcp_traffic(send_bytes, recv_bytes, total_secs);
            }
            HttpIoStats::Udp(udp) => {
                let send_bytes = udp.send_bytes_total.load(Ordering::Relaxed)
                    + udp.send_bytes.load(Ordering::Relaxed);
                let send_packets = udp.send_packets_total.load(Ordering::Relaxed)
                    + udp.send_packets.load(Ordering::Relaxed);
                let recv_bytes = udp.recv_bytes_total.load(Ordering::Relaxed)
                    + udp.recv_bytes.load(Ordering::Relaxed);
                let recv_packets = udp.recv_packets_total.load(Ordering::Relaxed)
                    + udp.recv_packets.load(Ordering::Relaxed);
                print_udp_traffic(
                    send_bytes,
                    send_packets,
                    recv_bytes,
                    recv_packets,
                    total_secs,
                );
            }
        }
    }

    fn json_report(&self, total_time: Duration) -> JsonObject {
        let total_secs = total_time.as_secs_f64();
        let total_attempt = self.conn_attempt_total.load(Ordering::Relaxed)
            + self.conn_attempt.load(Ordering::Relaxed);
        let total_success = self.conn_success_total.load(Ordering::Relaxed)
            + self.conn_success.load(Ordering::Relaxed);
        let close_error = self.conn_close_error.load(Ordering::Relaxed);
        let close_timeout = self.conn_close_timeout.load(Ordering::Relaxed);

        let mut obj = JsonObject::new();
        insert(
            &mut obj,
            keys::CONNECTIONS,
            connections_object(
                total_attempt,
                total_success,
                total_secs,
                close_error,
                close_timeout,
            ),
        );

        let mut tls = JsonObject::new();
        if let Some(proxy) = self.proxy_ssl_session.json_report() {
            insert(&mut tls, keys::PROXY, proxy);
        }
        if let Some(target) = self.target_ssl_session.json_report() {
            insert(&mut tls, keys::TARGET, target);
        }
        if !tls.is_empty() {
            insert(&mut obj, keys::TLS, serde_json::Value::Object(tls));
        }

        let mut traffic = JsonObject::new();
        match &self.io {
            HttpIoStats::Tcp(tcp) => {
                let send_bytes =
                    tcp.write_total.load(Ordering::Relaxed) + tcp.write.load(Ordering::Relaxed);
                let recv_bytes =
                    tcp.read_total.load(Ordering::Relaxed) + tcp.read.load(Ordering::Relaxed);
                insert(
                    &mut traffic,
                    keys::TCP,
                    tcp_traffic_stats(send_bytes, recv_bytes, total_secs),
                );
            }
            HttpIoStats::Udp(udp) => {
                let send_bytes = udp.send_bytes_total.load(Ordering::Relaxed)
                    + udp.send_bytes.load(Ordering::Relaxed);
                let send_packets = udp.send_packets_total.load(Ordering::Relaxed)
                    + udp.send_packets.load(Ordering::Relaxed);
                let recv_bytes = udp.recv_bytes_total.load(Ordering::Relaxed)
                    + udp.recv_bytes.load(Ordering::Relaxed);
                let recv_packets = udp.recv_packets_total.load(Ordering::Relaxed)
                    + udp.recv_packets.load(Ordering::Relaxed);
                insert(
                    &mut traffic,
                    keys::UDP,
                    udp_traffic_stats(
                        send_bytes,
                        send_packets,
                        recv_bytes,
                        recv_packets,
                        total_secs,
                    ),
                );
            }
        }
        insert(&mut obj, keys::TRAFFIC, serde_json::Value::Object(traffic));

        let mut status_codes = JsonObject::new();
        for (code, count) in self.status.snapshot() {
            insert(&mut status_codes, &code.to_string(), json_u64(count));
        }
        let other = self.status.other_count();
        if other > 0 {
            insert(&mut status_codes, "other", json_u64(other));
        }
        if !status_codes.is_empty() {
            insert(
                &mut obj,
                keys::STATUS_CODES,
                serde_json::Value::Object(status_codes),
            );
        }
        obj
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::BenchRuntimeStats;

    #[test]
    fn counts_all_status_codes() {
        let stats = HttpRuntimeStats::new_tcp("h1");
        stats.add_status(200);
        stats.add_status(200);
        stats.add_status(404);
        stats.add_status(1000);

        let report = stats.json_report(Duration::from_secs(1));
        let codes = report
            .get(keys::STATUS_CODES)
            .and_then(|v| v.as_object())
            .expect("status_codes");
        assert_eq!(codes.get("200").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(codes.get("404").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(codes.get("other").and_then(|v| v.as_u64()), Some(1));
        assert!(codes.get("201").is_none());
    }
}
