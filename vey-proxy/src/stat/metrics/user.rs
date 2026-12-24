/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::{Arc, Mutex};

use vey_daemon::metrics::{
    MetricTransportType, TAG_KEY_CONNECTION, TAG_KEY_REQUEST, TAG_KEY_SERVER, TAG_KEY_STAT_ID,
    TAG_KEY_TRANSPORT,
};
use vey_statsd_client::{StatsdClient, StatsdTagGroup};
use vey_types::metrics::NodeName;
use vey_types::stats::{GlobalStatsMap, StatId, TcpIoSnapshot, UdpIoSnapshot};

use super::TAG_KEY_ESCAPER;
use super::{MetricUserConnectionType, MetricUserRequestType};
use crate::auth::{
    User, UserForbiddenSnapshot, UserForbiddenStats, UserRequestSnapshot, UserRequestStats,
    UserTrafficSnapshot, UserTrafficStats, UserUpstreamTrafficSnapshot, UserUpstreamTrafficStats,
};
use crate::stat::types::{
    ConnectionSnapshot, ConnectionStats, KeepaliveRequestSnapshot, KeepaliveRequestStats,
    L7ConnectionAliveStats, RequestAliveStats, RequestSnapshot, RequestStats, TrafficSnapshot,
    TrafficStats, UpstreamTrafficSnapshot, UpstreamTrafficStats,
};

const TAG_KEY_USER_GROUP: &str = "user_group";
const TAG_KEY_USER: &str = "user";
const TAG_KEY_USER_TYPE: &str = "user_type";

const METRIC_NAME_FORBIDDEN_CRYPTO_ERROR: &str = "user.forbidden.crypto_error";
const METRIC_NAME_FORBIDDEN_AUTH_FAILED: &str = "user.forbidden.auth_failed";
const METRIC_NAME_FORBIDDEN_USER_EXPIRED: &str = "user.forbidden.user_expired";
const METRIC_NAME_FORBIDDEN_USER_BLOCKED: &str = "user.forbidden.user_blocked";
const METRIC_NAME_FORBIDDEN_FULLY_LOADED: &str = "user.forbidden.fully_loaded";
const METRIC_NAME_FORBIDDEN_RATE_LIMITED: &str = "user.forbidden.rate_limited";
const METRIC_NAME_FORBIDDEN_PROTO_BANNED: &str = "user.forbidden.proto_banned";
const METRIC_NAME_FORBIDDEN_SRC_BLOCKED: &str = "user.forbidden.src_blocked";
const METRIC_NAME_FORBIDDEN_DEST_DENIED: &str = "user.forbidden.dest_denied";
const METRIC_NAME_FORBIDDEN_IP_BLOCKED: &str = "user.forbidden.ip_blocked";
const METRIC_NAME_FORBIDDEN_LOG_SKIPPED: &str = "user.forbidden.log_skipped";
const METRIC_NAME_FORBIDDEN_UA_BLOCKED: &str = "user.forbidden.ua_blocked";

pub(super) struct RequestStatsNamesRef<'a> {
    pub(super) connection_total: &'a str,
    pub(super) request_total: &'a str,
    pub(super) request_alive: &'a str,
    pub(super) request_ready: &'a str,
    pub(super) request_reuse: &'a str,
    pub(super) request_renew: &'a str,
    pub(super) l7_connection_alive: &'a str,
}

pub(super) struct TrafficStatsNamesRef<'a> {
    pub(super) in_bytes: &'a str,
    pub(super) in_packets: &'a str,
    pub(super) out_bytes: &'a str,
    pub(super) out_packets: &'a str,
}

pub(super) struct ForbiddenStatsNamesRef<'a> {
    pub(super) crypto_error: &'a str,
    pub(super) auth_failed: &'a str,
    pub(super) user_expired: &'a str,
    pub(super) user_blocked: &'a str,
    pub(super) fully_loaded: &'a str,
    pub(super) rate_limited: &'a str,
    pub(super) proto_banned: &'a str,
    pub(super) src_blocked: &'a str,
    pub(super) dest_denied: &'a str,
    pub(super) ip_blocked: &'a str,
    pub(super) ua_blocked: &'a str,
    pub(super) log_skipped: &'a str,
}

const REQUEST_STATS_NAMES: RequestStatsNamesRef<'static> = RequestStatsNamesRef {
    connection_total: "user.connection.total",
    request_total: "user.request.total",
    request_alive: "user.request.alive",
    request_ready: "user.request.ready",
    request_reuse: "user.request.reuse",
    request_renew: "user.request.renew",
    l7_connection_alive: "user.l7.connection.alive",
};

const TRAFFIC_STATS_NAMES: TrafficStatsNamesRef<'static> = TrafficStatsNamesRef {
    in_bytes: "user.traffic.in.bytes",
    in_packets: "user.traffic.in.packets",
    out_bytes: "user.traffic.out.bytes",
    out_packets: "user.traffic.out.packets",
};

const UPSTREAM_TRAFFIC_STATS_NAMES: TrafficStatsNamesRef<'static> = TrafficStatsNamesRef {
    in_bytes: "user.upstream.traffic.in.bytes",
    in_packets: "user.upstream.traffic.in.packets",
    out_bytes: "user.upstream.traffic.out.bytes",
    out_packets: "user.upstream.traffic.out.packets",
};

const FORBIDDEN_STATS_NAMES: ForbiddenStatsNamesRef<'static> = ForbiddenStatsNamesRef {
    crypto_error: METRIC_NAME_FORBIDDEN_CRYPTO_ERROR,
    auth_failed: METRIC_NAME_FORBIDDEN_AUTH_FAILED,
    user_expired: METRIC_NAME_FORBIDDEN_USER_EXPIRED,
    user_blocked: METRIC_NAME_FORBIDDEN_USER_BLOCKED,
    fully_loaded: METRIC_NAME_FORBIDDEN_FULLY_LOADED,
    rate_limited: METRIC_NAME_FORBIDDEN_RATE_LIMITED,
    proto_banned: METRIC_NAME_FORBIDDEN_PROTO_BANNED,
    src_blocked: METRIC_NAME_FORBIDDEN_SRC_BLOCKED,
    dest_denied: METRIC_NAME_FORBIDDEN_DEST_DENIED,
    ip_blocked: METRIC_NAME_FORBIDDEN_IP_BLOCKED,
    ua_blocked: METRIC_NAME_FORBIDDEN_UA_BLOCKED,
    log_skipped: METRIC_NAME_FORBIDDEN_LOG_SKIPPED,
};

type ForbiddenStatsValue = (Arc<UserForbiddenStats>, UserForbiddenSnapshot);
type RequestStatsValue = (Arc<UserRequestStats>, UserRequestSnapshot);
type TrafficStatsValue = (Arc<UserTrafficStats>, UserTrafficSnapshot);
type UpstreamTrafficStatsValue = (Arc<UserUpstreamTrafficStats>, UserUpstreamTrafficSnapshot);

static USER_FORBIDDEN_STATS_MAP: Mutex<GlobalStatsMap<ForbiddenStatsValue>> =
    Mutex::new(GlobalStatsMap::new());
static USER_REQUEST_STATS_MAP: Mutex<GlobalStatsMap<RequestStatsValue>> =
    Mutex::new(GlobalStatsMap::new());
static USER_TRAFFIC_STATS_MAP: Mutex<GlobalStatsMap<TrafficStatsValue>> =
    Mutex::new(GlobalStatsMap::new());
static USER_UPSTREAM_TRAFFIC_STATS_MAP: Mutex<GlobalStatsMap<UpstreamTrafficStatsValue>> =
    Mutex::new(GlobalStatsMap::new());

pub(super) trait UserMetricExt {
    fn add_user_request_tags(
        &mut self,
        user_group: &NodeName,
        user: &str,
        user_type: &str,
        server: &NodeName,
        stat_id: StatId,
    );
    fn add_user_upstream_traffic_tags(
        &mut self,
        user_group: &NodeName,
        user: &str,
        user_type: &str,
        escaper: &NodeName,
        stat_id: StatId,
    );
}

impl UserMetricExt for StatsdTagGroup {
    fn add_user_request_tags(
        &mut self,
        user_group: &NodeName,
        user: &str,
        user_type: &str,
        server: &NodeName,
        stat_id: StatId,
    ) {
        let mut buffer = std::fmt::NumBuffer::new();
        let stat_id = stat_id.as_u64().format_into(&mut buffer);
        self.add_tag(TAG_KEY_USER_GROUP, user_group);
        add_user_name_tag(self, user);
        self.add_tag(TAG_KEY_USER_TYPE, user_type);
        self.add_tag(TAG_KEY_STAT_ID, stat_id);
        self.add_tag(TAG_KEY_SERVER, server);
    }

    fn add_user_upstream_traffic_tags(
        &mut self,
        user_group: &NodeName,
        user: &str,
        user_type: &str,
        escaper: &NodeName,
        stat_id: StatId,
    ) {
        let mut buffer = std::fmt::NumBuffer::new();
        let stat_id = stat_id.as_u64().format_into(&mut buffer);
        self.add_tag(TAG_KEY_USER_GROUP, user_group);
        add_user_name_tag(self, user);
        self.add_tag(TAG_KEY_USER_TYPE, user_type);
        self.add_tag(TAG_KEY_STAT_ID, stat_id);
        self.add_tag(TAG_KEY_ESCAPER, escaper);
    }
}

/// Username allows comma and pipe; those bytes would split StatsD tags or datagrams.
fn add_user_name_tag(tags: &mut StatsdTagGroup, user: &str) {
    if user.as_bytes().iter().any(|&b| b == b',' || b == b'|') {
        let sanitized = user.replace([',', '|'], "_");
        tags.add_tag(TAG_KEY_USER, &sanitized);
    } else {
        tags.add_tag(TAG_KEY_USER, user);
    }
}

pub(in crate::stat) fn sync_stats() {
    let groups = crate::auth::get_all_groups();

    let mut fbd_stats_map = USER_FORBIDDEN_STATS_MAP.lock().unwrap();
    for user_group in groups.iter() {
        user_group.foreach_user(|_, user: &Arc<User>| {
            let all_stats = user.all_forbidden_stats();
            for stats in all_stats {
                fbd_stats_map.get_or_insert_with(stats.stat_id(), || {
                    (stats, UserForbiddenSnapshot::default())
                });
            }
        });
    }
    drop(fbd_stats_map);

    let mut req_stats_map = USER_REQUEST_STATS_MAP.lock().unwrap();
    for user_group in groups.iter() {
        user_group.foreach_user(|_, user: &Arc<User>| {
            let all_stats = user.all_request_stats();
            for stats in all_stats {
                req_stats_map.get_or_insert_with(stats.stat_id(), || {
                    (stats, UserRequestSnapshot::default())
                });
            }
        });
    }
    drop(req_stats_map);

    let mut io_stats_map = USER_TRAFFIC_STATS_MAP.lock().unwrap();
    for user_group in groups.iter() {
        user_group.foreach_user(|_, user: &Arc<User>| {
            let all_stats = user.all_traffic_stats();
            for stats in all_stats {
                io_stats_map.get_or_insert_with(stats.stat_id(), || {
                    (stats, UserTrafficSnapshot::default())
                });
            }
        });
    }
    drop(io_stats_map);

    let mut upstream_io_stats_map = USER_UPSTREAM_TRAFFIC_STATS_MAP.lock().unwrap();
    for user_group in groups.iter() {
        user_group.foreach_user(|_, user: &Arc<User>| {
            let all_stats = user.all_upstream_traffic_stats();
            for stats in all_stats {
                upstream_io_stats_map.get_or_insert_with(stats.stat_id(), || {
                    (stats, UserUpstreamTrafficSnapshot::default())
                });
            }
        });
    }
    drop(upstream_io_stats_map);
}

pub(in crate::stat) fn emit_stats(client: &mut StatsdClient) {
    let mut fbd_stats_map = USER_FORBIDDEN_STATS_MAP.lock().unwrap();
    fbd_stats_map.retain(|(stats, snap)| {
        emit_user_forbidden_stats(client, stats, snap);
        // use Arc instead of Weak here, as we should emit the final metrics before drop it
        Arc::strong_count(stats) > 1
    });
    drop(fbd_stats_map);

    let mut req_stats_map = USER_REQUEST_STATS_MAP.lock().unwrap();
    req_stats_map.retain(|(stats, snap)| {
        emit_user_request_stats(client, stats, snap, &REQUEST_STATS_NAMES);
        // use Arc instead of Weak here, as we should emit the final metrics before drop it
        Arc::strong_count(stats) > 1
    });
    drop(req_stats_map);

    let mut io_stats_map = USER_TRAFFIC_STATS_MAP.lock().unwrap();
    io_stats_map.retain(|(stats, snap)| {
        emit_user_traffic_stats(client, stats, snap, &TRAFFIC_STATS_NAMES);
        // use Arc instead of Weak here, as we should emit the final metrics before drop it
        Arc::strong_count(stats) > 1
    });
    drop(io_stats_map);

    let mut upstream_io_stats_map = USER_UPSTREAM_TRAFFIC_STATS_MAP.lock().unwrap();
    upstream_io_stats_map.retain(|(stats, snap)| {
        emit_user_upstream_traffic_stats(client, stats, snap, &UPSTREAM_TRAFFIC_STATS_NAMES);
        // use Arc instead of Weak here, as we should emit the final metrics before drop it
        Arc::strong_count(stats) > 1
    });
    drop(upstream_io_stats_map);
}

fn emit_user_forbidden_stats(
    client: &mut StatsdClient,
    stats: &UserForbiddenStats,
    snap: &mut UserForbiddenSnapshot,
) {
    let mut common_tags = StatsdTagGroup::default();
    common_tags.add_user_request_tags(
        stats.user_group(),
        stats.user(),
        stats.user_type(),
        stats.server(),
        stats.stat_id(),
    );
    if let Some(server_extra_tags) = stats.server_extra_tags() {
        common_tags.add_static_tags(&server_extra_tags);
    }

    emit_forbidden_stats_with_tags(client, stats, snap, &FORBIDDEN_STATS_NAMES, &common_tags);
}

/// Emit forbidden counters under caller supplied tags.
///
/// Used by both `user.*` and `site.*`, which share the counter layout but not
/// the tag set. Each principal only increments these when its own rule rejects.
pub(super) fn emit_forbidden_stats_with_tags<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserForbiddenStats,
    snap: &'a mut UserForbiddenSnapshot,
    names: &'a ForbiddenStatsNamesRef<'a>,
    common_tags: &'a StatsdTagGroup,
) {
    let stats = stats.snapshot();

    macro_rules! emit_forbid_stats_u64 {
        ($id:ident) => {
            let new_value = stats.$id;
            if new_value != 0 || snap.$id != 0 {
                let diff_value = new_value.wrapping_sub(snap.$id);
                client
                    .count_with_tags(names.$id, diff_value, common_tags)
                    .send();
                snap.$id = new_value;
            }
        };
    }

    emit_forbid_stats_u64!(crypto_error);
    emit_forbid_stats_u64!(auth_failed);
    emit_forbid_stats_u64!(user_expired);
    emit_forbid_stats_u64!(user_blocked);
    emit_forbid_stats_u64!(fully_loaded);
    emit_forbid_stats_u64!(rate_limited);
    emit_forbid_stats_u64!(proto_banned);
    emit_forbid_stats_u64!(src_blocked);
    emit_forbid_stats_u64!(dest_denied);
    emit_forbid_stats_u64!(ip_blocked);
    emit_forbid_stats_u64!(ua_blocked);
    emit_forbid_stats_u64!(log_skipped);
}

pub(super) fn emit_user_request_stats<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserRequestStats,
    snap: &'a mut UserRequestSnapshot,
    names: &'a RequestStatsNamesRef<'a>,
) {
    let mut common_tags = StatsdTagGroup::default();
    common_tags.add_user_request_tags(
        stats.user_group(),
        stats.user(),
        stats.user_type(),
        stats.server(),
        stats.stat_id(),
    );
    if let Some(server_extra_tags) = stats.server_extra_tags() {
        common_tags.add_static_tags(&server_extra_tags);
    }

    emit_request_stats_with_tags(client, stats, snap, names, &common_tags);
}

/// Emit request counters under caller supplied tags.
///
/// Used by both `user.*` and `site.*`, which share the counter layout but not
/// the tag set.
pub(super) fn emit_request_stats_with_tags<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserRequestStats,
    snap: &'a mut UserRequestSnapshot,
    names: &'a RequestStatsNamesRef<'a>,
    common_tags: &'a StatsdTagGroup,
) {
    find_conn_stat(
        &stats.conn_total,
        &mut snap.conn_total,
        |value, conn_type| {
            client
                .count_with_tags(names.connection_total, value, common_tags)
                .with_tag(TAG_KEY_CONNECTION, conn_type)
                .send();
        },
    );

    find_l7conn_alive_stat(&stats.l7_conn_alive, |value, conn_type| {
        client
            .gauge_with_tags(names.l7_connection_alive, value, common_tags)
            .with_tag(TAG_KEY_CONNECTION, conn_type)
            .send();
    });

    find_req_stat(&stats.req_total, &mut snap.req_total, |value, req_type| {
        client
            .count_with_tags(names.request_total, value, common_tags)
            .with_tag(TAG_KEY_REQUEST, req_type)
            .send();
    });

    find_req_alive_stat(&stats.req_alive, |value, req_type| {
        client
            .gauge_with_tags(names.request_alive, value, common_tags)
            .with_tag(TAG_KEY_REQUEST, req_type)
            .send();
    });

    find_req_stat(&stats.req_ready, &mut snap.req_ready, |value, req_type| {
        client
            .count_with_tags(names.request_ready, value, common_tags)
            .with_tag(TAG_KEY_REQUEST, req_type)
            .send();
    });

    find_keepalive_req_stat(&stats.req_reuse, &mut snap.req_reuse, |value, req_type| {
        client
            .count_with_tags(names.request_reuse, value, common_tags)
            .with_tag(TAG_KEY_REQUEST, req_type)
            .send();
    });

    find_keepalive_req_stat(&stats.req_renew, &mut snap.req_renew, |value, req_type| {
        client
            .count_with_tags(names.request_renew, value, common_tags)
            .with_tag(TAG_KEY_REQUEST, req_type)
            .send();
    });
}

pub(super) fn emit_user_traffic_stats<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserTrafficStats,
    snap: &'a mut UserTrafficSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
) {
    let mut common_tags = StatsdTagGroup::default();
    common_tags.add_user_request_tags(
        stats.user_group(),
        stats.user(),
        stats.user_type(),
        stats.server(),
        stats.stat_id(),
    );
    if let Some(server_extra_tags) = stats.server_extra_tags() {
        common_tags.add_static_tags(&server_extra_tags);
    }

    emit_traffic_stats_with_tags(client, stats, snap, names, &common_tags);
}

/// Emit client side traffic counters under caller supplied tags.
pub(super) fn emit_traffic_stats_with_tags<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserTrafficStats,
    snap: &'a mut UserTrafficSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    common_tags: &'a StatsdTagGroup,
) {
    find_io_stat(&stats.io, &mut snap.io, names, |key, value, req_type| {
        client
            .count_with_tags(key, value, common_tags)
            .with_tag(TAG_KEY_REQUEST, req_type)
            .send();
    });
}

pub(super) fn emit_user_upstream_traffic_stats<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserUpstreamTrafficStats,
    snap: &'a mut UserUpstreamTrafficSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
) {
    let mut common_tags = StatsdTagGroup::default();
    common_tags.add_user_upstream_traffic_tags(
        stats.user_group(),
        stats.user(),
        stats.user_type(),
        stats.escaper(),
        stats.stat_id(),
    );
    if let Some(escaper_extra_tags) = stats.escaper_extra_tags() {
        common_tags.add_static_tags(&escaper_extra_tags);
    }

    emit_upstream_traffic_stats_with_tags(client, stats, snap, names, &common_tags);
}

/// Emit upstream traffic counters under caller supplied tags.
pub(super) fn emit_upstream_traffic_stats_with_tags<'a>(
    client: &'a mut StatsdClient,
    stats: &'a UserUpstreamTrafficStats,
    snap: &'a mut UserUpstreamTrafficSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    common_tags: &'a StatsdTagGroup,
) {
    find_ups_io_stat(&stats.io, &mut snap.io, names, |key, value, trans_type| {
        client
            .count_with_tags(key, value, common_tags)
            .with_tag(TAG_KEY_TRANSPORT, trans_type)
            .send();
    });
}

fn find_conn_stat<F>(stats: &ConnectionStats, snap: &mut ConnectionSnapshot, mut emit: F)
where
    F: FnMut(u64, MetricUserConnectionType),
{
    let new_value = stats.get_http();
    if new_value != 0 || snap.http != 0 {
        let diff_value = new_value.wrapping_sub(snap.http);
        emit(diff_value, MetricUserConnectionType::Http);
        snap.http = new_value;
    }

    let new_value = stats.get_socks();
    if new_value != 0 || snap.socks != 0 {
        let diff_value = new_value.wrapping_sub(snap.socks);
        emit(diff_value, MetricUserConnectionType::Socks);
        snap.socks = new_value;
    }
}

fn find_l7conn_alive_stat<F>(stats: &L7ConnectionAliveStats, mut emit: F)
where
    F: FnMut(i32, MetricUserConnectionType),
{
    emit(stats.get_http(), MetricUserConnectionType::Http);
}

fn find_req_stat<F>(stats: &RequestStats, snap: &mut RequestSnapshot, mut emit: F)
where
    F: FnMut(u64, MetricUserRequestType),
{
    macro_rules! emit_field {
        ($field:ident, $request:expr) => {
            let new_value = stats.$field();
            if new_value != 0 || snap.$field != 0 {
                let diff_value = new_value.wrapping_sub(snap.$field);
                emit(diff_value, $request);
                snap.$field = new_value;
            }
        };
    }

    emit_field!(tcp_connect, MetricUserRequestType::TcpConnect);
    emit_field!(udp_connect, MetricUserRequestType::UdpConnect);
    emit_field!(http_forward, MetricUserRequestType::HttpForward);
    emit_field!(https_forward, MetricUserRequestType::HttpsForward);
    emit_field!(websocket, MetricUserRequestType::Websocket);
    emit_field!(http_connect, MetricUserRequestType::HttpConnect);
    emit_field!(http_connect_udp, MetricUserRequestType::HttpConnectUdp);
    emit_field!(ftp_over_http, MetricUserRequestType::FtpOverHttp);
    emit_field!(socks_tcp_connect, MetricUserRequestType::SocksTcpConnect);
    emit_field!(socks_udp_connect, MetricUserRequestType::SocksUdpConnect);
    emit_field!(
        socks_udp_associate,
        MetricUserRequestType::SocksUdpAssociate
    );
}

fn find_req_alive_stat<F>(stats: &RequestAliveStats, mut emit: F)
where
    F: FnMut(i32, MetricUserRequestType),
{
    emit(stats.tcp_connect(), MetricUserRequestType::TcpConnect);
    emit(stats.udp_connect(), MetricUserRequestType::UdpConnect);
    emit(stats.http_forward(), MetricUserRequestType::HttpForward);
    emit(stats.https_forward(), MetricUserRequestType::HttpsForward);
    emit(stats.websocket(), MetricUserRequestType::Websocket);
    emit(stats.http_connect(), MetricUserRequestType::HttpConnect);
    emit(
        stats.http_connect_udp(),
        MetricUserRequestType::HttpConnectUdp,
    );
    emit(stats.ftp_over_http(), MetricUserRequestType::FtpOverHttp);
    emit(
        stats.socks_tcp_connect(),
        MetricUserRequestType::SocksTcpConnect,
    );
    emit(
        stats.socks_udp_connect(),
        MetricUserRequestType::SocksUdpConnect,
    );
    emit(
        stats.socks_udp_associate(),
        MetricUserRequestType::SocksUdpAssociate,
    );
}

fn find_keepalive_req_stat<F>(
    stats: &KeepaliveRequestStats,
    snap: &mut KeepaliveRequestSnapshot,
    mut emit: F,
) where
    F: FnMut(u64, MetricUserRequestType),
{
    macro_rules! emit_field {
        ($field:ident, $request:expr) => {
            let new_value = stats.$field();
            if new_value != 0 || snap.$field != 0 {
                let diff_value = new_value.wrapping_sub(snap.$field);
                emit(diff_value, $request);
                snap.$field = new_value;
            }
        };
    }

    emit_field!(http_forward, MetricUserRequestType::HttpForward);
    emit_field!(https_forward, MetricUserRequestType::HttpsForward);
}

fn find_io_stat<'a, F>(
    stats: &'a TrafficStats,
    snap: &'a mut TrafficSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    mut emit: F,
) where
    F: FnMut(&'a str, u64, MetricUserRequestType),
{
    macro_rules! emit_tcp_field {
        ($field:ident, $request:expr) => {
            find_tcp_io_stat(
                stats.$field.snapshot(),
                &mut snap.$field,
                names,
                $request,
                &mut emit,
            );
        };
    }

    emit_tcp_field!(tcp_connect, MetricUserRequestType::TcpConnect);
    emit_tcp_field!(http_forward, MetricUserRequestType::HttpForward);
    emit_tcp_field!(https_forward, MetricUserRequestType::HttpsForward);
    emit_tcp_field!(websocket, MetricUserRequestType::Websocket);
    emit_tcp_field!(h2_connection, MetricUserRequestType::H2Connection);
    emit_tcp_field!(http_connect, MetricUserRequestType::HttpConnect);
    emit_tcp_field!(ftp_over_http, MetricUserRequestType::FtpOverHttp);
    emit_tcp_field!(socks_tcp_connect, MetricUserRequestType::SocksTcpConnect);

    macro_rules! emit_udp_field {
        ($field:ident, $request:expr) => {
            find_udp_io_stat(
                stats.$field.snapshot(),
                &mut snap.$field,
                names,
                $request,
                &mut emit,
            );
        };
    }

    emit_udp_field!(udp_connect, MetricUserRequestType::UdpConnect);
    emit_udp_field!(http_connect_udp, MetricUserRequestType::HttpConnectUdp);
    emit_udp_field!(socks_udp_connect, MetricUserRequestType::SocksUdpConnect);
    emit_udp_field!(
        socks_udp_associate,
        MetricUserRequestType::SocksUdpAssociate
    );
}

fn find_tcp_io_stat<'a, F>(
    stats: TcpIoSnapshot,
    snap: &'a mut TcpIoSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    req_type: MetricUserRequestType,
    mut emit: F,
) where
    F: FnMut(&'a str, u64, MetricUserRequestType),
{
    if stats.in_bytes == 0 && snap.in_bytes == 0 {
        return;
    }

    macro_rules! emit_field {
        ($field:ident) => {
            let new_value = stats.$field;
            let diff_value = new_value.wrapping_sub(snap.$field);
            emit(names.$field, diff_value, req_type);
            snap.$field = new_value;
        };
    }

    emit_field!(in_bytes);
    emit_field!(out_bytes);
}

fn find_udp_io_stat<'a, F>(
    stats: UdpIoSnapshot,
    snap: &'a mut UdpIoSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    req_type: MetricUserRequestType,
    mut emit: F,
) where
    F: FnMut(&'a str, u64, MetricUserRequestType),
{
    if stats.in_packets == 0 && snap.in_packets == 0 {
        return;
    }

    macro_rules! emit_field {
        ($field:ident) => {
            let new_value = stats.$field;
            let diff_value = new_value.wrapping_sub(snap.$field);
            emit(names.$field, diff_value, req_type);
            snap.$field = new_value;
        };
    }

    emit_field!(in_packets);
    emit_field!(in_bytes);
    emit_field!(out_packets);
    emit_field!(out_bytes);
}

fn find_ups_io_stat<'a, F>(
    stats: &UpstreamTrafficStats,
    snap: &'a mut UpstreamTrafficSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    mut emit: F,
) where
    F: FnMut(&'a str, u64, MetricTransportType),
{
    find_ups_tcp_io_stat(stats.tcp.snapshot(), &mut snap.tcp, names, &mut emit);
    find_ups_udp_io_stat(stats.udp.snapshot(), &mut snap.udp, names, &mut emit);
}

fn find_ups_tcp_io_stat<'a, F>(
    stats: TcpIoSnapshot,
    snap: &'a mut TcpIoSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    mut emit: F,
) where
    F: FnMut(&'a str, u64, MetricTransportType),
{
    if stats.out_bytes == 0 && snap.out_bytes == 0 {
        return;
    }

    macro_rules! emit_field {
        ($field:ident) => {
            let new_value = stats.$field;
            let diff_value = new_value.wrapping_sub(snap.$field);
            emit(names.$field, diff_value, MetricTransportType::Tcp);
            snap.$field = new_value;
        };
    }

    emit_field!(out_bytes);
    emit_field!(in_bytes);
}

fn find_ups_udp_io_stat<'a, F>(
    stats: UdpIoSnapshot,
    snap: &'a mut UdpIoSnapshot,
    names: &'a TrafficStatsNamesRef<'a>,
    mut emit: F,
) where
    F: FnMut(&'a str, u64, MetricTransportType),
{
    if stats.out_packets == 0 && snap.out_packets == 0 {
        return;
    }

    macro_rules! emit_field {
        ($field:ident) => {
            let new_value = stats.$field;
            let diff_value = new_value.wrapping_sub(snap.$field);
            emit(names.$field, diff_value, MetricTransportType::Udp);
            snap.$field = new_value;
        };
    }

    emit_field!(out_packets);
    emit_field!(out_bytes);
    emit_field!(in_packets);
    emit_field!(in_bytes);
}
