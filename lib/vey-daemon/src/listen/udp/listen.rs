/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "macos",
    target_os = "solaris",
))]
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::{self, IoSlice, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

#[cfg(feature = "ebpf")]
use anyhow::anyhow;
use async_trait::async_trait;
use bytes::Bytes;
use foldhash::fast::FixedState;
use log::{info, warn};
use lru::LruCache;
use smallvec::SmallVec;
use tokio::net::UdpSocket;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc};
#[cfg(feature = "ebpf")]
use tokio::time::Instant;

use vey_io_ext::{UdpMoveRecv, UdpMoveSend, UdpSocketExt};
use vey_io_sys::udp::{RecvMsgHdr, SendMsgHdr};
#[cfg(feature = "ebpf")]
use vey_reuseport::udp::{UdpSocketSelectGuard, UdpSocketSelector};
use vey_socket::RawSocket;
use vey_socket::util::AddressFamily;
use vey_std_ext::net::SocketAddrExt;
use vey_types::acl::{AclAction, AclNetworkRule};
use vey_types::net::{UdpConnectionTrackConfig, UdpListenConfig};

use crate::listen::{ListenAliveGuard, ListenStats};
use crate::server::{
    BaseServer, ClientConnectionInfo, ClientConnectionKey, ReloadServer, ServerReloadCommand,
};

const EVENT_RECV_BATCH_SIZE: usize = 16;

#[derive(Clone)]
pub enum ListenUdpInPlaceConfig {
    ListenConfig(UdpListenConfig),
    IngressAcl(Option<Arc<AclNetworkRule>>),
}

#[derive(Default)]
struct StreamState {
    recv_dropped: AtomicUsize,
    send_dropped: AtomicUsize,
}

impl StreamState {
    fn add_recv_dropped(&self) {
        self.recv_dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn add_send_dropped(&self) {
        self.send_dropped.fetch_add(1, Ordering::Relaxed);
    }
}

struct StreamDispatcher {
    state: Arc<StreamState>,
    sender: mpsc::Sender<Bytes>,
}

pub struct AcceptedUdpPacketReceiver {
    packet_max_size: u16,
    inner: mpsc::Receiver<Bytes>,
}

impl AcceptedUdpPacketReceiver {
    pub async fn recv_packet(&mut self) -> io::Result<Bytes> {
        poll_fn(|cx| self.poll_recv_packet(cx)).await
    }
}

impl UdpMoveRecv for AcceptedUdpPacketReceiver {
    type RecvError = io::Error;

    fn packet_max_size(&self) -> u16 {
        self.packet_max_size
    }

    fn poll_recv_packet(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes, Self::RecvError>> {
        match self.inner.poll_recv(cx) {
            Poll::Ready(Some(packet)) => Poll::Ready(Ok(packet)),
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "packet receiver closed",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_recv_packets(
        &mut self,
        cx: &mut Context<'_>,
        packets: &mut Vec<Bytes>,
        max_count: usize,
    ) -> Poll<Result<usize, Self::RecvError>> {
        match self.inner.poll_recv_many(cx, packets, max_count) {
            Poll::Ready(nr) => Poll::Ready(Ok(nr)),
            Poll::Pending => Poll::Pending,
        }
    }
}

enum Event {
    Packet(ClientConnectionKey, Bytes),
    Drop(ClientConnectionKey),
    Close(ClientConnectionKey),
}

type WaitPermitFuture = dyn Future<Output = Result<mpsc::OwnedPermit<Event>, mpsc::error::SendError<()>>>
    + Send
    + Sync
    + 'static;

pub struct AcceptedUdpPacketSender {
    connection_key: ClientConnectionKey,
    inner: mpsc::Sender<Event>,
    wait_permit: Option<Pin<Box<WaitPermitFuture>>>,
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    batch_queue: VecDeque<Bytes>,
}

impl AcceptedUdpPacketSender {
    fn new(connection_key: ClientConnectionKey, event_sender: mpsc::Sender<Event>) -> Self {
        AcceptedUdpPacketSender {
            connection_key,
            inner: event_sender,
            wait_permit: None,
            #[cfg(any(
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "macos",
                target_os = "solaris",
            ))]
            batch_queue: VecDeque::new(),
        }
    }

    pub async fn send_packet(&mut self, packet: Bytes) -> io::Result<()> {
        self.inner
            .send(Event::Packet(self.connection_key, packet))
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))
    }

    pub async fn close(&mut self) {
        let _ = self.inner.send(Event::Close(self.connection_key)).await;
    }
}

impl UdpMoveSend for AcceptedUdpPacketSender {
    type SendError = !;

    fn poll_send_packet(
        &mut self,
        cx: &mut Context<'_>,
        packet: &mut Option<Bytes>,
    ) -> Poll<Result<usize, Self::SendError>> {
        if packet.is_none() {
            return Poll::Ready(Ok(0));
        };

        let mut wait_permit = self
            .wait_permit
            .take()
            .unwrap_or_else(|| Box::pin(self.inner.clone().reserve_owned()));
        match wait_permit.as_mut().poll(cx) {
            Poll::Ready(Ok(permit)) => {
                let data = packet.take().unwrap();
                let data_len = data.len();
                permit.send(Event::Packet(self.connection_key, data));
                Poll::Ready(Ok(data_len))
            }
            Poll::Ready(Err(_)) => Poll::Ready(Ok(0)),
            Poll::Pending => {
                self.wait_permit = Some(wait_permit);
                Poll::Pending
            }
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn poll_send_packets(
        &mut self,
        cx: &mut Context<'_>,
        packets: &mut Vec<Bytes>,
    ) -> Poll<Result<usize, Self::SendError>> {
        use mpsc::error::TrySendError;

        let total_sent = packets.len();

        self.batch_queue.clear();
        self.batch_queue.reserve(packets.len());
        self.batch_queue.extend(packets.drain(..));

        let Some(first) = self.batch_queue.pop_front() else {
            return Poll::Ready(Ok(0));
        };

        let mut to_send = Some(first);
        match self.poll_send_packet(cx, &mut to_send) {
            Poll::Ready(Ok(_)) => {}
            Poll::Pending => {
                if let Some(packet) = to_send {
                    packets.push(packet);
                }
                packets.extend(self.batch_queue.drain(..));
                return Poll::Pending;
            }
        }

        while let Some(packet) = self.batch_queue.pop_front() {
            match self
                .inner
                .try_send(Event::Packet(self.connection_key, packet))
            {
                Ok(_) => {}
                Err(TrySendError::Closed(Event::Packet(_, packet))) => {
                    packets.push(packet);
                    packets.extend(self.batch_queue.drain(..));
                    return Poll::Ready(Ok(total_sent - packets.len()));
                }
                Err(TrySendError::Closed(_)) => unreachable!(),
                Err(TrySendError::Full(Event::Packet(_, packet))) => {
                    packets.push(packet);
                    packets.extend(self.batch_queue.drain(..));
                    return Poll::Ready(Ok(total_sent - packets.len()));
                }
                Err(TrySendError::Full(_)) => unreachable!(),
            }
        }

        Poll::Ready(Ok(total_sent))
    }
}

#[async_trait]
pub trait AcceptUdpServer: BaseServer {
    async fn run_udp_task(
        &self,
        cc_info: ClientConnectionInfo,
        packet_receiver: AcceptedUdpPacketReceiver,
        packet_sender: AcceptedUdpPacketSender,
    );
}

struct PacketRecvSender {
    socket: Arc<UdpSocket>,
    event_receiver: mpsc::Receiver<Event>,
    global_event_sender: mpsc::Sender<Event>,
    set_src_addr: bool,
    listen_stats: Arc<ListenStats>,
}

impl PacketRecvSender {
    fn reply_hdr<'a>(&self, data: &'a [u8], key: ClientConnectionKey) -> SendMsgHdr<'a, 1> {
        let mut hdr = SendMsgHdr::new([IoSlice::new(data)], Some(key.sock_peer_addr));
        if self.set_src_addr {
            let ancillary = hdr.bind_ancillary();
            ancillary.push_src_ip(key.sock_local_addr.ip());
            let _ = ancillary.finalize();
        }
        hdr
    }

    async fn run_to_end(mut self) {
        let mut event_recv_buf: Vec<Event> = Vec::with_capacity(EVENT_RECV_BATCH_SIZE);

        loop {
            let limit = EVENT_RECV_BATCH_SIZE - event_recv_buf.len();
            self.event_receiver
                .recv_many(&mut event_recv_buf, limit)
                .await;
            if event_recv_buf.is_empty() {
                break;
            }
            self.handle_events(&mut event_recv_buf).await;
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "solaris",
    )))]
    async fn handle_events(&self, events: &mut Vec<Event>) {
        for event in events.drain(..) {
            let global_event = if let Event::Packet(key, data) = event {
                self.listen_stats.add_datagram_send_queued(1);
                match poll_fn(|cx| {
                    let hdr = self.reply_hdr(&data, key);
                    self.socket.poll_sendmsg(cx, &hdr)
                })
                .await
                {
                    Ok(_nw) => {
                        self.listen_stats.add_datagram_send_ok(1);
                        continue;
                    }
                    Err(_e) => {
                        self.listen_stats.add_datagram_send_failed(1);
                        Event::Drop(key)
                    }
                }
            } else {
                event
            };
            if self.global_event_sender.send(global_event).await.is_err() {
                break;
            }
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "solaris",
    ))]
    async fn handle_events(&self, events: &mut Vec<Event>) {
        let mut data_events: SmallVec<(ClientConnectionKey, Bytes), EVENT_RECV_BATCH_SIZE> =
            SmallVec::new();
        let mut other_events: SmallVec<Event, EVENT_RECV_BATCH_SIZE> = SmallVec::new();

        for event in events.drain(..) {
            if let Event::Packet(key, data) = event {
                data_events.push((key, data));
            } else {
                other_events.push(event);
            }
        }
        self.listen_stats
            .add_datagram_send_queued(data_events.len() as u64);

        while !data_events.is_empty() {
            let consumed = match poll_fn(|cx| {
                let mut headers: SmallVec<SendMsgHdr<1>, EVENT_RECV_BATCH_SIZE> = SmallVec::new();
                for (key, data) in &data_events {
                    headers.push(self.reply_hdr(data, *key))
                }
                self.socket.poll_batch_sendmsg(cx, &mut headers)
            })
            .await
            {
                Ok(n) => {
                    self.listen_stats.add_datagram_send_ok(n as u64);
                    n
                }
                Err(_e) => {
                    self.listen_stats.add_datagram_send_failed(1);
                    if let Some((key, _data)) = data_events.first() {
                        let _ = self.global_event_sender.send(Event::Drop(*key)).await;
                    } else {
                        break;
                    }
                    1
                }
            };
            let _ = data_events.drain(0..consumed);
        }

        for event in other_events {
            if self.global_event_sender.send(event).await.is_err() {
                break;
            }
        }
    }
}

struct RuntimeState {
    socket: Arc<UdpSocket>,
    event_sender: mpsc::Sender<Event>,
    event_receiver: mpsc::Receiver<Event>,
}

impl RuntimeState {
    fn new(
        socket: UdpSocket,
        send_queue_size: usize,
        set_src_addr: bool,
        listen_stats: Arc<ListenStats>,
    ) -> Self {
        let socket = Arc::new(socket);
        let (global_event_sender, global_event_receiver) = mpsc::channel(send_queue_size);
        let (event_sender, event_receiver) = mpsc::channel(send_queue_size);
        let packet_recv_sender = PacketRecvSender {
            socket: socket.clone(),
            event_receiver,
            global_event_sender,
            set_src_addr,
            listen_stats,
        };
        tokio::spawn(packet_recv_sender.run_to_end());
        RuntimeState {
            socket,
            event_sender,
            event_receiver: global_event_receiver,
        }
    }
}

pub struct ListenUdpRuntime<S> {
    server: S,
    listen_config: UdpListenConfig,
    conn_track: UdpConnectionTrackConfig,
    packet_max_size: u16,
    listen_stats: Arc<ListenStats>,
    #[cfg(feature = "ebpf")]
    socket_selector: Option<UdpSocketSelector>,
}

impl<S> ListenUdpRuntime<S>
where
    S: AcceptUdpServer + ReloadServer + Clone + Send + Sync + 'static,
{
    pub fn new(
        server: S,
        listen_config: UdpListenConfig,
        listen_stats: Arc<ListenStats>,
        conn_track: UdpConnectionTrackConfig,
        packet_max_size: u16,
    ) -> Self {
        ListenUdpRuntime {
            server,
            listen_config,
            conn_track,
            packet_max_size,
            listen_stats,
            #[cfg(feature = "ebpf")]
            socket_selector: None,
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    )))]
    fn create_instance(
        &self,
        id: usize,
        listen_addr: SocketAddr,
        listen_in_worker: bool,
    ) -> ListenUdpRuntimeInstance<S> {
        let server_type = self.server.r#type();
        let server_version = self.server.version();
        ListenUdpRuntimeInstance {
            server: self.server.clone(),
            server_type,
            server_version,
            worker_id: None,
            conn_track: self.conn_track,
            packet_max_size: self.packet_max_size,
            listen_config: self.listen_config.clone(),
            listen_stats: self.listen_stats.clone(),
            listen_addr,
            listen_in_worker,
            instance_id: id,
            ingress_net_filter: None,
            _alive_guard: None,

            // SAFETY: only `packet_buf[..nr]` is copied after recv fills it.
            packet_buf: {
                let n = self.packet_max_size as usize;
                Vec::from(unsafe { Box::<[u8]>::new_uninit_slice(n).assume_init() })
            },
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    fn create_instance(
        &self,
        id: usize,
        listen_addr: SocketAddr,
        listen_in_worker: bool,
    ) -> ListenUdpRuntimeInstance<S> {
        let server_type = self.server.r#type();
        let server_version = self.server.version();

        let mut packets_buf = Vec::with_capacity(self.conn_track.batch_recv_size());
        for _i in 0..self.conn_track.batch_recv_size() {
            // SAFETY: only `packets_buf[i][..nr]` is copied after recv fills it.
            let n = self.packet_max_size as usize;
            packets_buf.push(Vec::from(unsafe {
                Box::<[u8]>::new_uninit_slice(n).assume_init()
            }));
        }

        ListenUdpRuntimeInstance {
            server: self.server.clone(),
            server_type,
            server_version,
            worker_id: None,
            conn_track: self.conn_track,
            packet_max_size: self.packet_max_size,
            listen_config: self.listen_config.clone(),
            listen_stats: self.listen_stats.clone(),
            listen_addr,
            listen_in_worker,
            instance_id: id,
            ingress_net_filter: None,
            #[cfg(feature = "ebpf")]
            _bpf_guard: None,
            _alive_guard: None,

            packets_buf,
        }
    }

    pub fn run_all_instances(
        &mut self,
        listen_in_worker: bool,
        ingress_net_filter: Option<&Arc<AclNetworkRule>>,
        server_reload_sender: &broadcast::Sender<ServerReloadCommand<ListenUdpInPlaceConfig>>,
    ) -> anyhow::Result<()> {
        let mut instance_count = self.listen_config.instance();
        if listen_in_worker {
            let worker_count = crate::runtime::worker::worker_count();
            if worker_count > 0 {
                instance_count = worker_count;
            }
        }

        #[cfg(feature = "ebpf")]
        if self
            .listen_config
            .use_ebpf(rustix::process::getuid().as_raw())
        {
            match UdpSocketSelector::new(
                rustix::process::getpid().as_raw_pid(),
                self.server.version() as u16,
                self.listen_config.address(),
                self.conn_track.ebpf_conn_track_size(),
            ) {
                Ok(selector) => {
                    self.socket_selector = Some(selector);
                }
                Err(e) => {
                    if self.listen_config.fail_on_ebpf_error() {
                        return Err(anyhow!(
                            "UDP {} ebpf reuseport socket selector create failed: {e}",
                            self.listen_config.address()
                        ));
                    }
                    warn!(
                        "reuseport ebpf on UDP socket {} disabled due to create error {e}",
                        self.listen_config.address()
                    );
                }
            }
        }

        for i in 0..instance_count {
            let socket = vey_socket::udp::new_std_bind_listen(&self.listen_config)?;
            let listen_addr = socket.local_addr()?;

            let mut runtime = self.create_instance(i, listen_addr, listen_in_worker);
            runtime.ingress_net_filter = ingress_net_filter.cloned();
            #[cfg(feature = "ebpf")]
            if let Some(selector) = &mut self.socket_selector {
                let guard = selector.add_socket(RawSocket::from(&socket));
                runtime._bpf_guard = Some(guard);
            }
            runtime.into_running(socket, server_reload_sender.subscribe());
        }

        #[cfg(feature = "ebpf")]
        if let Some(mut selector) = self.socket_selector.take() {
            if let Err(e) = selector.load_and_attach() {
                if self.listen_config.fail_on_ebpf_error() {
                    return Err(anyhow!(
                        "UDP {} ebpf reuseport socket selector attach failed: {e}",
                        self.listen_config.address()
                    ));
                }
                warn!(
                    "reuseport ebpf on UDP socket {} disabled due to attach error {e}",
                    self.listen_config.address()
                );
            }
            let mut server_reload_receiver = server_reload_sender.subscribe();
            tokio::spawn(async move {
                while let Ok(cmd) = server_reload_receiver.recv().await {
                    if matches!(cmd, ServerReloadCommand::QuitRuntime) {
                        break;
                    }
                }
                selector.unregister_proc();
            });
        }

        Ok(())
    }
}

struct ListenUdpRuntimeInstance<S> {
    server: S,
    server_type: &'static str,
    server_version: usize,
    worker_id: Option<usize>,
    conn_track: UdpConnectionTrackConfig,
    packet_max_size: u16,
    listen_config: UdpListenConfig,
    listen_stats: Arc<ListenStats>,
    listen_addr: SocketAddr,
    listen_in_worker: bool,
    instance_id: usize,
    ingress_net_filter: Option<Arc<AclNetworkRule>>,
    #[cfg(feature = "ebpf")]
    _bpf_guard: Option<UdpSocketSelectGuard>,
    _alive_guard: Option<ListenAliveGuard>,

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    )))]
    packet_buf: Vec<u8>,
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    packets_buf: Vec<Vec<u8>>,
}

impl<S> ListenUdpRuntimeInstance<S>
where
    S: AcceptUdpServer + ReloadServer + Clone + Send + Sync + 'static,
{
    fn pre_start(&mut self) {
        info!(
            "started {} SRT[{}_v{}#{}]",
            self.server_type,
            self.server.name(),
            self.server_version,
            self.instance_id,
        );
        self._alive_guard = Some(self.listen_stats.add_running_runtime());
    }

    fn pre_stop(&self) {
        info!(
            "stopping {} SRT[{}_v{}#{}]",
            self.server_type,
            self.server.name(),
            self.server_version,
            self.instance_id,
        );
    }

    fn post_stop(&self) {
        info!(
            "stopped {} SRT[{}_v{}#{}]",
            self.server_type,
            self.server.name(),
            self.server_version,
            self.instance_id,
        );
    }

    async fn run(
        mut self,
        socket: UdpSocket,
        mut server_reload_channel: broadcast::Receiver<ServerReloadCommand<ListenUdpInPlaceConfig>>,
    ) {
        use broadcast::error::RecvError;

        let raw_socket = RawSocket::from(&socket);
        let mut ct_table =
            LruCache::with_hasher(self.conn_track.max_sessions(), FixedState::with_seed(0));
        let set_src_addr = self.listen_config.reply_src_addr();
        let mut rt_state = RuntimeState::new(
            socket,
            self.conn_track.send_queue_size(),
            set_src_addr,
            Arc::clone(&self.listen_stats),
        );

        let mut event_recv_buf: Vec<Event> = Vec::with_capacity(EVENT_RECV_BATCH_SIZE);

        loop {
            tokio::select! {
                biased;

                ev = server_reload_channel.recv() => {
                    match ev {
                        Ok(ServerReloadCommand::ReloadVersion(version)) => {
                            info!("SRT[{}_v{}#{}] received reload request from v{version}",
                                self.server.name(), self.server_version, self.instance_id);
                            let new_server = self.server.reload();
                            self.server_version = new_server.version();
                            self.server = new_server;
                            continue;
                        }
                        Ok(ServerReloadCommand::UpdateInPlace(ListenUdpInPlaceConfig::ListenConfig(config))) => {
                            self.update_socket_opts(&raw_socket, config);
                            continue;
                        }
                        Ok(ServerReloadCommand::UpdateInPlace(ListenUdpInPlaceConfig::IngressAcl(ingress_net_filter))) => {
                            self.ingress_net_filter = ingress_net_filter;
                            continue;
                        }
                        Ok(ServerReloadCommand::QuitRuntime) => {},
                        Err(RecvError::Closed) => {},
                        Err(RecvError::Lagged(dropped)) => {
                            warn!("SRT[{}_v{}#{}] server {} reload notify channel overflowed, {dropped} msg dropped",
                                self.server.name(), self.server_version, self.instance_id, self.server.name());
                            continue;
                        }
                    }

                    info!("SRT[{}_v{}#{}] will go offline",
                        self.server.name(), self.server_version, self.instance_id);
                    self.pre_stop();
                    break;
                }
                _ = rt_state.event_receiver.recv_many(&mut event_recv_buf, EVENT_RECV_BATCH_SIZE) => {
                    // the recv number won't be zero here
                    self.handle_events(&mut event_recv_buf, &mut ct_table).await;
                    event_recv_buf.clear();
                }
                r = self.recv_packets(&rt_state.socket) => {
                    match r {
                        Ok(packets) => {
                            for (cc_info, data) in packets {
                                self.handle_packet(cc_info, data, &rt_state, &mut ct_table);
                            }
                        }
                        Err(e) => {
                            warn!("SRT[{}_v{}#{}] error receiving data from socket, error: {e}",
                                self.server.name(), self.server_version, self.instance_id);
                        }
                    }
                }
            }
        }

        #[cfg(feature = "ebpf")]
        self.run_wait_all(event_recv_buf, rt_state, ct_table).await;

        self.post_stop();
    }

    fn update_socket_opts(&mut self, raw_socket: &RawSocket, config: UdpListenConfig) {
        if self.listen_config.socket_misc_opts() != config.socket_misc_opts() {
            match raw_socket.set_udp_misc_opts(
                AddressFamily::from(&self.listen_addr),
                self.listen_addr.ip().is_unspecified(),
                config.socket_misc_opts(),
            ) {
                Ok(_) => {
                    self.listen_config
                        .set_socket_misc_opts(config.socket_misc_opts());
                }
                Err(e) => {
                    warn!(
                        "SRT[{}_v{}#{}] update socket misc opts failed: {e}",
                        self.server.name(),
                        self.server_version,
                        self.instance_id,
                    );
                }
            }
        }

        if self.listen_config.socket_buffer() != config.socket_buffer() {
            match raw_socket.set_buf_opts(config.socket_buffer()) {
                Ok(_) => {
                    self.listen_config.set_socket_buffer(config.socket_buffer());
                }
                Err(e) => {
                    warn!(
                        "SRT[{}_v{}#{}] update socket buf opts failed: {e}",
                        self.server.name(),
                        self.server_version,
                        self.instance_id,
                    );
                }
            }
        }
    }

    #[cfg(feature = "ebpf")]
    async fn run_wait_all(
        &mut self,
        mut event_recv_buf: Vec<Event>,
        mut rt_state: RuntimeState,
        mut ct_table: LruCache<ClientConnectionKey, StreamDispatcher, FixedState>,
    ) {
        let mut wait_sleep = Box::pin(tokio::time::sleep(self.conn_track.offline_wait_time()));
        let mut allow_new = true;

        info!(
            "SRT[{}_v{}#{}] enters offline-wait mode",
            self.server.name(),
            self.server_version,
            self.instance_id
        );

        loop {
            tokio::select! {
                biased;

                _ = rt_state.event_receiver.recv_many(&mut event_recv_buf, EVENT_RECV_BATCH_SIZE) => {
                    // the recv number won't be zero here
                    self.handle_events(&mut event_recv_buf, &mut ct_table).await;
                    event_recv_buf.clear();
                    if ct_table.is_empty() {
                        return;
                    }
                }
                r = self.recv_packets(&rt_state.socket) => {
                    match r {
                        Ok(packets) => {
                            for (cc_info, data) in packets {
                                if allow_new {
                                    self.handle_packet(cc_info, data, &rt_state, &mut ct_table);
                                } else {
                                    let key = cc_info.connection_key();
                                    if let Some(dispatcher) = ct_table.get(&key) {
                                        match dispatcher.sender.try_send(data) {
                                            Ok(_) => {}
                                            Err(mpsc::error::TrySendError::Full(_)) => {
                                                dispatcher.state.add_recv_dropped();
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                dispatcher.state.add_recv_dropped();
                                                ct_table.pop(&key);
                                            }
                                        }
                                    } else {
                                        self.listen_stats.add_dropped();
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!("SRT[{}_v{}#{}] error receiving data from socket, error: {e}",
                                self.server.name(), self.server_version, self.instance_id);
                            break;
                        }
                    }
                }
                _ = &mut wait_sleep => {
                    if !allow_new {
                        break;
                    }
                    info!("SRT[{}_v{}#{}] enters offline-quit mode", self.server.name(), self.server_version, self.instance_id);
                    allow_new = false;
                    wait_sleep.as_mut().reset(Instant::now() + self.conn_track.offline_quit_time());
                }
            }
        }
    }

    async fn recv_packets(
        &mut self,
        socket: &UdpSocket,
    ) -> io::Result<SmallVec<(ClientConnectionInfo, Bytes), EVENT_RECV_BATCH_SIZE>> {
        poll_fn(|cx| self.poll_recv_packets(cx, socket)).await
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    )))]
    #[allow(clippy::type_complexity)]
    fn poll_recv_packets(
        &mut self,
        cx: &mut Context,
        socket: &UdpSocket,
    ) -> Poll<io::Result<SmallVec<(ClientConnectionInfo, Bytes), EVENT_RECV_BATCH_SIZE>>> {
        let mut nr = 0usize;
        let mut packets = SmallVec::<(ClientConnectionInfo, Bytes), EVENT_RECV_BATCH_SIZE>::new();

        while nr < self.conn_track.batch_recv_size() {
            let mut hdr = RecvMsgHdr::new([IoSliceMut::new(&mut self.packet_buf)]);
            match socket.poll_recvmsg(cx, &mut hdr) {
                Poll::Ready(Ok(_)) => {
                    nr += 1;
                    self.listen_stats.add_datagram_recv_total(1);
                    let Some(peer_addr) = hdr.src_addr() else {
                        self.listen_stats.add_datagram_recv_dropped(1);
                        continue;
                    };
                    if let Some(filter) = &self.ingress_net_filter {
                        let (_, action) = filter.check(peer_addr.to_canonical().ip());
                        match action {
                            AclAction::Permit | AclAction::PermitAndLog => {}
                            AclAction::Forbid | AclAction::ForbidAndLog => {
                                self.listen_stats.add_datagram_recv_dropped(1);
                                continue;
                            }
                        }
                    }
                    let local_addr = hdr.dst_addr(self.listen_addr);

                    let cc_info = ClientConnectionInfo::from_udp_addrs(peer_addr, local_addr);
                    let nr = hdr.n_recv;
                    let data = Bytes::copy_from_slice(&self.packet_buf[..nr]);

                    packets.push((cc_info, data));
                }
                Poll::Ready(Err(e)) => {
                    if nr == 0 {
                        return Poll::Ready(Err(e));
                    }
                    break;
                }
                Poll::Pending => {
                    if nr == 0 {
                        return Poll::Pending;
                    }
                    break;
                }
            }
        }
        Poll::Ready(Ok(packets))
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "solaris",
    ))]
    #[allow(clippy::type_complexity)]
    fn poll_recv_packets(
        &mut self,
        cx: &mut Context,
        socket: &UdpSocket,
    ) -> Poll<io::Result<SmallVec<(ClientConnectionInfo, Bytes), EVENT_RECV_BATCH_SIZE>>> {
        let listen_stats = &self.listen_stats;
        let mut packets = SmallVec::<(ClientConnectionInfo, Bytes), EVENT_RECV_BATCH_SIZE>::new();

        let mut hdr_v = SmallVec::<RecvMsgHdr<1>, EVENT_RECV_BATCH_SIZE>::new();
        for p in &mut self.packets_buf {
            hdr_v.push(RecvMsgHdr::new([IoSliceMut::new(p)]))
        }

        let nr = std::task::ready!(socket.poll_batch_recvmsg(cx, &mut hdr_v))?;
        listen_stats.add_datagram_recv_total(nr as u64);
        for hdr in hdr_v.iter().take(nr) {
            let Some(peer_addr) = hdr.src_addr() else {
                listen_stats.add_datagram_recv_dropped(1);
                continue;
            };
            if let Some(filter) = &self.ingress_net_filter {
                let (_, action) = filter.check(peer_addr.to_canonical().ip());
                match action {
                    AclAction::Permit | AclAction::PermitAndLog => {}
                    AclAction::Forbid | AclAction::ForbidAndLog => {
                        listen_stats.add_datagram_recv_dropped(1);
                        continue;
                    }
                }
            }
            let local_addr = hdr.dst_addr(self.listen_addr);

            let cc_info = ClientConnectionInfo::from_udp_addrs(peer_addr, local_addr);
            let nr = hdr.n_recv;
            let data = Bytes::copy_from_slice(&hdr.iov[0][..nr]);

            packets.push((cc_info, data));
        }
        Poll::Ready(Ok(packets))
    }

    fn handle_packet(
        &self,
        cc_info: ClientConnectionInfo,
        data: Bytes,
        rt_state: &RuntimeState,
        ct_table: &mut LruCache<ClientConnectionKey, StreamDispatcher, FixedState>,
    ) {
        let key = cc_info.connection_key();
        let dispatcher = ct_table.get_or_insert_ref(&key, || {
            let state = Arc::new(StreamState::default());
            let (data_sender, data_receiver) = mpsc::channel(self.conn_track.dispatch_queue_size());
            let packet_receiver = AcceptedUdpPacketReceiver {
                packet_max_size: self.packet_max_size,
                inner: data_receiver,
            };
            let packet_sender = AcceptedUdpPacketSender::new(key, rt_state.event_sender.clone());
            self.listen_stats.add_accepted();
            self.run_task(cc_info, packet_receiver, packet_sender);
            StreamDispatcher {
                state,
                sender: data_sender,
            }
        });
        match dispatcher.sender.try_send(data) {
            Ok(_) => self.listen_stats.add_datagram_recv_ok(1),
            Err(mpsc::error::TrySendError::Full(_)) => {
                dispatcher.state.add_recv_dropped();
                self.listen_stats.add_datagram_recv_dropped(1);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                dispatcher.state.add_recv_dropped();
                self.listen_stats.add_datagram_recv_dropped(1);
                ct_table.pop(&key);
            }
        }
    }

    fn run_task(
        &self,
        mut cc_info: ClientConnectionInfo,
        packet_receiver: AcceptedUdpPacketReceiver,
        packet_sender: AcceptedUdpPacketSender,
    ) {
        let server = self.server.clone();

        if let Some(worker_id) = self.worker_id {
            cc_info.set_worker_id(Some(worker_id));
            tokio::spawn(async move {
                server
                    .run_udp_task(cc_info, packet_receiver, packet_sender)
                    .await;
            });
            return;
        }

        if let Some(rt) = crate::runtime::worker::select_handle() {
            cc_info.set_worker_id(Some(rt.id));
            rt.handle.spawn(async move {
                server
                    .run_udp_task(cc_info, packet_receiver, packet_sender)
                    .await;
            });
        } else {
            tokio::spawn(async move {
                server
                    .run_udp_task(cc_info, packet_receiver, packet_sender)
                    .await;
            });
        }
    }

    async fn handle_events(
        &self,
        events: &mut Vec<Event>,
        ct_table: &mut LruCache<ClientConnectionKey, StreamDispatcher, FixedState>,
    ) {
        for event in events.drain(..) {
            match event {
                Event::Packet(_key, _data) => {
                    unreachable!()
                }
                Event::Drop(key) => {
                    if let Some(dispatcher) = ct_table.get(&key) {
                        dispatcher.state.add_send_dropped();
                    }
                }
                Event::Close(key) => {
                    ct_table.pop(&key);
                }
            }
        }
    }

    fn get_rt_handle(&mut self) -> Handle {
        if self.listen_in_worker
            && let Some(rt) = crate::runtime::worker::select_listen_handle()
        {
            self.worker_id = Some(rt.id);
            return rt.handle;
        }
        Handle::current()
    }

    fn into_running(
        mut self,
        socket: std::net::UdpSocket,
        server_reload_channel: broadcast::Receiver<ServerReloadCommand<ListenUdpInPlaceConfig>>,
    ) {
        let handle = self.get_rt_handle();
        handle.spawn(async move {
            // make sure the listen socket associated with the correct reactor
            match UdpSocket::from_std(socket) {
                Ok(socket) => {
                    self.pre_start();
                    self.run(socket, server_reload_channel).await;
                }
                Err(e) => {
                    warn!(
                        "SRT[{}_v{}#{}] udp listen async: {e:?}",
                        self.server.name(),
                        self.server_version,
                        self.instance_id
                    );
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::SocketAddr;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::time::timeout;
    use vey_types::metrics::NodeName;

    #[derive(Debug, Clone)]
    struct SessionStart {
        session_id: usize,
        cc_info: ClientConnectionInfo,
    }

    #[derive(Debug, Clone)]
    struct ReceivedPacket {
        session_id: usize,
        data: Bytes,
    }

    #[derive(Clone)]
    struct TestServer {
        name: NodeName,
        version: usize,
        next_session_id: Arc<AtomicUsize>,
        session_starts: mpsc::UnboundedSender<SessionStart>,
        packets: mpsc::UnboundedSender<ReceivedPacket>,
        close_after_first_packet: bool,
    }

    impl BaseServer for TestServer {
        fn name(&self) -> &NodeName {
            &self.name
        }

        fn r#type(&self) -> &'static str {
            "test-udp"
        }

        fn version(&self) -> usize {
            self.version
        }
    }

    impl ReloadServer for TestServer {
        fn reload(&self) -> Self {
            let mut new_server = self.clone();
            new_server.version += 1;
            new_server
        }
    }

    #[async_trait]
    impl AcceptUdpServer for TestServer {
        async fn run_udp_task(
            &self,
            cc_info: ClientConnectionInfo,
            mut packet_receiver: AcceptedUdpPacketReceiver,
            mut packet_sender: AcceptedUdpPacketSender,
        ) {
            let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
            let _ = self.session_starts.send(SessionStart {
                session_id,
                cc_info: cc_info.clone(),
            });

            let mut seen_packets = 0usize;
            loop {
                match packet_receiver.recv_packet().await {
                    Ok(packet) if packet.is_empty() => break,
                    Ok(packet) => {
                        seen_packets += 1;
                        let _ = self.packets.send(ReceivedPacket {
                            session_id,
                            data: packet.clone(),
                        });
                        if self.close_after_first_packet && seen_packets == 1 {
                            packet_sender.close().await;
                            break;
                        } else {
                            let _ = packet_sender.send_packet(packet).await;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }

    struct RuntimeHarness {
        listen_addr: SocketAddr,
        reload_sender: broadcast::Sender<ServerReloadCommand<ListenUdpInPlaceConfig>>,
        session_starts: mpsc::UnboundedReceiver<SessionStart>,
        packets: mpsc::UnboundedReceiver<ReceivedPacket>,
        runtime_task: tokio::task::JoinHandle<()>,
    }

    impl RuntimeHarness {
        async fn new(close_after_first_packet: bool) -> Self {
            let (session_starts_tx, session_starts) = mpsc::unbounded_channel();
            let (packets_tx, packets) = mpsc::unbounded_channel();

            let server = TestServer {
                name: NodeName::from_str("udp-test").unwrap(),
                version: 1,
                next_session_id: Arc::new(AtomicUsize::new(1)),
                session_starts: session_starts_tx,
                packets: packets_tx,
                close_after_first_packet,
            };

            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            let listen_addr = socket.local_addr().unwrap();
            let socket = UdpSocket::from_std(socket).unwrap();

            let (reload_sender, reload_receiver) = broadcast::channel(4);

            let listen_config = UdpListenConfig::new(listen_addr);
            let listen_stats = ListenStats::new(Default::default());
            let runtime = ListenUdpRuntime::new(
                server,
                listen_config,
                Arc::new(listen_stats),
                UdpConnectionTrackConfig::default(),
                4096,
            )
            .create_instance(0, listen_addr, false);

            let runtime_task = tokio::spawn(runtime.run(socket, reload_receiver));

            RuntimeHarness {
                listen_addr,
                reload_sender,
                session_starts,
                packets,
                runtime_task,
            }
        }

        async fn shutdown(self) {
            let _ = self.reload_sender.send(ServerReloadCommand::QuitRuntime);
            let _ = timeout(Duration::from_secs(1), self.runtime_task).await;
        }
    }

    async fn recv_packet(socket: &UdpSocket) -> Bytes {
        let mut buf = [0u8; 64];
        let n = timeout(Duration::from_secs(1), socket.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        Bytes::copy_from_slice(&buf[..n])
    }

    async fn recv_session_start(rx: &mut mpsc::UnboundedReceiver<SessionStart>) -> SessionStart {
        timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn recv_received_packet(
        rx: &mut mpsc::UnboundedReceiver<ReceivedPacket>,
    ) -> ReceivedPacket {
        timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn routes_packets_per_connection_and_forwards_responses() {
        let mut harness = RuntimeHarness::new(false).await;

        let client_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        client_a
            .send_to(b"alpha-1", harness.listen_addr)
            .await
            .unwrap();
        let start_a = recv_session_start(&mut harness.session_starts).await;
        let packet_a1 = recv_received_packet(&mut harness.packets).await;
        assert_eq!(packet_a1.session_id, start_a.session_id);
        assert_eq!(packet_a1.data, Bytes::from_static(b"alpha-1"));
        assert_eq!(recv_packet(&client_a).await, Bytes::from_static(b"alpha-1"));

        client_a
            .send_to(b"alpha-2", harness.listen_addr)
            .await
            .unwrap();
        let packet_a2 = recv_received_packet(&mut harness.packets).await;
        assert_eq!(packet_a2.session_id, start_a.session_id);
        assert_eq!(packet_a2.data, Bytes::from_static(b"alpha-2"));
        assert_eq!(recv_packet(&client_a).await, Bytes::from_static(b"alpha-2"));

        client_b
            .send_to(b"bravo-1", harness.listen_addr)
            .await
            .unwrap();
        let start_b = recv_session_start(&mut harness.session_starts).await;
        let packet_b1 = recv_received_packet(&mut harness.packets).await;
        assert_ne!(start_a.session_id, start_b.session_id);
        assert_ne!(
            start_a.cc_info.connection_key(),
            start_b.cc_info.connection_key()
        );
        assert_eq!(packet_b1.session_id, start_b.session_id);
        assert_eq!(packet_b1.data, Bytes::from_static(b"bravo-1"));
        assert_eq!(recv_packet(&client_b).await, Bytes::from_static(b"bravo-1"));

        assert!(
            timeout(Duration::from_millis(100), harness.session_starts.recv())
                .await
                .is_err()
        );

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn close_event_drops_connection_state_and_recreates_session() {
        let mut harness = RuntimeHarness::new(true).await;

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        client.send_to(b"first", harness.listen_addr).await.unwrap();
        let start_1 = recv_session_start(&mut harness.session_starts).await;
        let packet_1 = recv_received_packet(&mut harness.packets).await;
        assert_eq!(packet_1.session_id, start_1.session_id);
        assert_eq!(packet_1.data, Bytes::from_static(b"first"));

        client
            .send_to(b"second", harness.listen_addr)
            .await
            .unwrap();
        let start_2 = recv_session_start(&mut harness.session_starts).await;
        let packet_2 = recv_received_packet(&mut harness.packets).await;
        assert_ne!(start_1.session_id, start_2.session_id);
        assert_eq!(
            start_1.cc_info.connection_key(),
            start_2.cc_info.connection_key()
        );
        assert_eq!(packet_2.session_id, start_2.session_id);
        assert_eq!(packet_2.data, Bytes::from_static(b"second"));

        harness.shutdown().await;
    }

    #[test]
    fn buffer_update_records_socket_buffer() {
        use vey_types::net::{SocketBufferConfig, UdpMiscSockOpts};

        let listen_addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let raw = RawSocket::from(&socket);

        let kept_misc = UdpMiscSockOpts {
            time_to_live: Some(64),
            ..UdpMiscSockOpts::default()
        };
        let mut listen_config = UdpListenConfig::new(listen_addr);
        listen_config.set_socket_misc_opts(kept_misc);

        let mut next = listen_config.clone();
        let buffer = SocketBufferConfig::new(8 * 1024);
        next.set_socket_buffer(buffer);

        let (session_starts, _) = mpsc::unbounded_channel();
        let (packets, _) = mpsc::unbounded_channel();
        let mut instance = ListenUdpRuntimeInstance {
            server: TestServer {
                name: NodeName::new_static("udp"),
                version: 1,
                next_session_id: Arc::new(AtomicUsize::new(0)),
                session_starts,
                packets,
                close_after_first_packet: false,
            },
            server_type: "test-udp",
            server_version: 1,
            worker_id: None,
            conn_track: UdpConnectionTrackConfig::default(),
            packet_max_size: 1400,
            listen_config,
            listen_stats: Arc::new(ListenStats::new(&NodeName::new_static("udp"))),
            listen_addr,
            listen_in_worker: false,
            instance_id: 0,
            ingress_net_filter: None,
            #[cfg(feature = "ebpf")]
            _bpf_guard: None,
            _alive_guard: None,
            #[cfg(not(any(
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "macos",
                target_os = "solaris",
            )))]
            packet_buf: Vec::new(),
            #[cfg(any(
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "macos",
                target_os = "solaris",
            ))]
            packets_buf: Vec::new(),
        };

        instance.update_socket_opts(&raw, next);
        assert_eq!(instance.listen_config.socket_buffer(), buffer);
        assert_eq!(instance.listen_config.socket_misc_opts(), kept_misc);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn bind_dual_stack_udp() -> Option<(std::net::UdpSocket, SocketAddr)> {
        use std::os::fd::AsRawFd;

        let socket = std::net::UdpSocket::bind("[::]:0").ok()?;
        let off: libc::c_int = 0;
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                &off as *const _ as *const libc::c_void,
                std::mem::size_of_val(&off) as libc::socklen_t,
            )
        };
        if rc != 0 {
            return None;
        }
        socket.set_nonblocking(true).ok()?;
        let port = socket.local_addr().ok()?.port();
        Some((socket, SocketAddr::from(([127, 0, 0, 1], port))))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn dual_stack_ipv4_client_addr_is_canonical_and_reply_works() {
        let Some((listen_std, ipv4_listen_addr)) = bind_dual_stack_udp() else {
            return;
        };
        let listen_addr = listen_std.local_addr().unwrap();
        let socket = UdpSocket::from_std(listen_std).unwrap();

        let (session_starts_tx, mut session_starts) = mpsc::unbounded_channel();
        let (packets_tx, mut packets) = mpsc::unbounded_channel();
        let server = TestServer {
            name: NodeName::from_str("udp-dual-stack").unwrap(),
            version: 1,
            next_session_id: Arc::new(AtomicUsize::new(1)),
            session_starts: session_starts_tx,
            packets: packets_tx,
            close_after_first_packet: false,
        };
        let (reload_sender, reload_receiver) = broadcast::channel(4);
        let runtime = ListenUdpRuntime::new(
            server,
            UdpListenConfig::new(listen_addr),
            Arc::new(ListenStats::new(Default::default())),
            UdpConnectionTrackConfig::default(),
            4096,
        )
        .create_instance(0, listen_addr, false);
        let runtime_task = tokio::spawn(runtime.run(socket, reload_receiver));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"mapped", ipv4_listen_addr).await.unwrap();
        let start = recv_session_start(&mut session_starts).await;
        let packet = recv_received_packet(&mut packets).await;
        assert_eq!(packet.data, Bytes::from_static(b"mapped"));
        assert!(start.cc_info.client_addr().is_ipv4());
        assert_eq!(
            start.cc_info.client_addr().ip(),
            client.local_addr().unwrap().ip()
        );
        assert_eq!(recv_packet(&client).await, Bytes::from_static(b"mapped"));

        let _ = reload_sender.send(ServerReloadCommand::QuitRuntime);
        let _ = timeout(Duration::from_secs(1), runtime_task).await;
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn dual_stack_ingress_filter_matches_canonical_ipv4() {
        use vey_types::acl::{AclAction, AclNetworkRuleBuilder};

        let Some((listen_std, ipv4_listen_addr)) = bind_dual_stack_udp() else {
            return;
        };
        let listen_addr = listen_std.local_addr().unwrap();
        let socket = UdpSocket::from_std(listen_std).unwrap();

        let (session_starts_tx, mut session_starts) = mpsc::unbounded_channel();
        let (packets_tx, mut packets) = mpsc::unbounded_channel();
        let server = TestServer {
            name: NodeName::from_str("udp-dual-stack-acl").unwrap(),
            version: 1,
            next_session_id: Arc::new(AtomicUsize::new(1)),
            session_starts: session_starts_tx,
            packets: packets_tx,
            close_after_first_packet: false,
        };
        let (reload_sender, reload_receiver) = broadcast::channel(4);
        let mut runtime = ListenUdpRuntime::new(
            server,
            UdpListenConfig::new(listen_addr),
            Arc::new(ListenStats::new(Default::default())),
            UdpConnectionTrackConfig::default(),
            4096,
        )
        .create_instance(0, listen_addr, false);
        runtime.ingress_net_filter = Some(Arc::new(
            AclNetworkRuleBuilder::new_ingress(AclAction::Forbid).build(),
        ));
        let runtime_task = tokio::spawn(runtime.run(socket, reload_receiver));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"allowed", ipv4_listen_addr).await.unwrap();
        let start = recv_session_start(&mut session_starts).await;
        let packet = recv_received_packet(&mut packets).await;
        assert_eq!(packet.data, Bytes::from_static(b"allowed"));
        assert!(start.cc_info.client_addr().is_ipv4());
        assert_eq!(recv_packet(&client).await, Bytes::from_static(b"allowed"));

        let _ = reload_sender.send(ServerReloadCommand::QuitRuntime);
        let _ = timeout(Duration::from_secs(1), runtime_task).await;
    }
}
