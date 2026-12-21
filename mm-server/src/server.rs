// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: BUSL-1.1

mod handlers;
mod mdns;
mod sendmmsg;
pub mod stream;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::Context;
use bytes::{Buf, Bytes, BytesMut};
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use hashbrown::HashMap;
use mm_protocol as protocol;
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, SockaddrStorage};
use protocol::error::ErrorCode;
use quinn_proto::{
    ConnectionHandle, DatagramEvent, Dir, Event, ReadError, ReadableError, SendDatagramError,
    StreamEvent, StreamId, VarInt, WriteError,
};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tracing::trace;
use tracing::trace_span;
use tracing::warn;
use tracing::{debug, error};
use tracing::{debug_span, instrument};

use crate::state::SharedState;
use crate::waking_sender::WakingOneshot;
use crate::waking_sender::WakingSender;

const MAX_QUIC_PACKET_SIZE: u16 = 1350;
/// Large enough for any UDP datagram we might receive.
const RECV_BUFFER_SIZE: usize = 65536;
/// The most datagrams to batch into one transmit (sent with sendmmsg).
const MAX_TRANSMIT_DATAGRAMS: usize = 16;

const SOCKET: mio::Token = mio::Token(0);
const WAKER: mio::Token = mio::Token(1);

pub struct Server {
    server_config: crate::config::ServerConfig,
    endpoint: quinn_proto::Endpoint,
    addr: SocketAddr,
    socket: mio::net::UdpSocket,
    scratch: BytesMut,
    recv_buf: Vec<u8>,
    send_buf: Vec<u8>,
    cmsg_scratch: Vec<u8>,
    outgoing_packets: VecDeque<Outgoing>,

    poll: mio::Poll,
    waker: Arc<mio::Waker>,
    next_timer_token: usize,
    thread_pool: threadpool::ThreadPool,

    clients: HashMap<ConnectionHandle, ClientConnection>,
    state: SharedState,
    close_recv: Receiver<()>,
    close_send: WakingSender<()>,

    _mdns: Option<mdns::MdnsService>,
    shutting_down: bool,
}

#[derive(Eq, PartialEq, Hash, Clone, Copy)]
enum LocalSocketInfo {
    V4(libc::in_pktinfo, u16),
    V6(libc::in6_pktinfo, u16),
}

impl LocalSocketInfo {
    /// Returns the local address for a socket bound to a specific IP.
    fn from_bound(addr: SocketAddr) -> Option<Self> {
        match addr {
            _ if addr.ip().is_unspecified() => None,
            SocketAddr::V4(v4) => {
                let ip = libc::in_addr {
                    s_addr: u32::from(*v4.ip()).to_be(),
                };
                Some(Self::V4(
                    libc::in_pktinfo {
                        ipi_ifindex: 0,
                        ipi_spec_dst: ip,
                        ipi_addr: ip,
                    },
                    v4.port(),
                ))
            }
            SocketAddr::V6(v6) => Some(Self::V6(
                libc::in6_pktinfo {
                    ipi6_addr: libc::in6_addr {
                        s6_addr: v6.ip().octets(),
                    },
                    ipi6_ifindex: 0,
                },
                v6.port(),
            )),
        }
    }
}

impl From<LocalSocketInfo> for SocketAddr {
    fn from(info: LocalSocketInfo) -> SocketAddr {
        match info {
            LocalSocketInfo::V4(info, port) => SocketAddr::V4(std::net::SocketAddrV4::new(
                u32::from_be(info.ipi_addr.s_addr).into(),
                port,
            )),
            LocalSocketInfo::V6(info, port) => SocketAddr::V6(std::net::SocketAddrV6::new(
                info.ipi6_addr.s6_addr.into(),
                port,
                0,
                0,
            )),
        }
    }
}

struct Outgoing {
    buf: Bytes,
    to: SocketAddr,
    from: LocalSocketInfo,
}

pub struct StreamWorker {
    incoming_messages: Option<Sender<protocol::MessageType>>,
    outgoing_messages: Receiver<protocol::MessageType>,
    done: oneshot::Receiver<()>,
}

pub struct ClientConnection {
    remote_addr: SocketAddr,
    local_socket_info: LocalSocketInfo,
    handle: ConnectionHandle,
    conn: quinn_proto::Connection,
    timer: mio_timerfd::TimerFd,
    timeout_token: mio::Token,

    partial_reads: BTreeMap<u64, BytesMut>,
    partial_writes: BTreeMap<u64, Bytes>,
    in_flight: BTreeMap<u64, StreamWorker>,
    /// Streams that have data waiting to be read.
    readable: Vec<u64>,
    /// Streams the peer has finished (or reset, or stopped).
    peer_finished: HashSet<u64>,

    dgram_recv: Receiver<Vec<u8>>,
    dgram_send: WakingSender<Vec<u8>>,

    last_keepalive: time::Instant,
}

impl Server {
    pub fn new(
        socket: std::net::UdpSocket,
        server_config: crate::config::ServerConfig,
        state: SharedState,
    ) -> anyhow::Result<Self> {
        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(mio::Waker::new(poll.registry(), WAKER)?);

        let clients = HashMap::new();
        let local_socket_addr = socket.local_addr()?;

        let (cert_chain, key) = match (&server_config.tls_cert, &server_config.tls_key) {
            (Some(cert), Some(key)) => {
                let cert_chain = CertificateDer::pem_file_iter(cert)
                    .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
                    .context("loading certificate file")?;
                let key = PrivateKeyDer::from_pem_file(key).context("loading private key file")?;
                (cert_chain, key)
            }
            _ => {
                let ip = local_socket_addr.ip();
                if ip_rfc::global(&ip) || ip.is_unspecified() {
                    bail!("TLS is required for non-private addresses");
                }

                self_signed_cert(local_socket_addr)?
            }
        };

        let quic_config = quic_server_config(cert_chain, key)?;
        let endpoint = quinn_proto::Endpoint::new(
            Arc::new(quinn_proto::EndpointConfig::default()),
            Some(Arc::new(quic_config)),
            false,
            None,
        );

        // Storage for packets that would have blocked on sending.
        let outgoing_packets = VecDeque::new();

        socket.set_nonblocking(true)?;
        sendmmsg::set_so_txtime(&socket)?;
        if local_socket_addr.ip().is_unspecified() {
            nix::sys::socket::setsockopt(
                &socket,
                nix::sys::socket::sockopt::Ipv4PacketInfo,
                &true,
            )?;
            if local_socket_addr.is_ipv6() {
                nix::sys::socket::setsockopt(
                    &socket,
                    nix::sys::socket::sockopt::Ipv6RecvPacketInfo,
                    &true,
                )?;
            }
        }
        let mut socket = mio::net::UdpSocket::from_std(socket);
        poll.registry()
            .register(&mut socket, SOCKET, mio::Interest::READABLE)?;

        let (close_send, close_recv) = crossbeam_channel::bounded(1);
        let close_send = WakingSender::new(waker.clone(), close_send);

        let thread_pool = threadpool::ThreadPool::new(server_config.worker_threads.get() as usize);

        let mdns = if server_config.mdns {
            match mdns::MdnsService::new(
                local_socket_addr,
                server_config.mdns_hostname.as_deref(),
                server_config.mdns_instance_name.as_deref(),
            ) {
                Ok(sd) => Some(sd),
                Err(e) => {
                    error!("failed to enable mDNS service discovery: {e:#}");
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            server_config,
            endpoint,
            addr: local_socket_addr,
            socket,
            scratch: BytesMut::with_capacity(protocol::MAX_MESSAGE_SIZE),
            recv_buf: vec![0; RECV_BUFFER_SIZE],
            send_buf: Vec::with_capacity(RECV_BUFFER_SIZE),
            cmsg_scratch: vec![0; 256],
            outgoing_packets,

            poll,
            waker,
            next_timer_token: 1024,
            thread_pool,

            clients,
            state,
            close_send,
            close_recv,

            _mdns: mdns,
            shutting_down: false,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn closer(&self) -> WakingSender<()> {
        self.close_send.clone()
    }

    /// Starts the server loop, returning only on error.
    pub fn run(&mut self) -> anyhow::Result<()> {
        let mut events = mio::Events::with_capacity(1024);

        'poll: loop {
            let poll_res = trace_span!("poll").in_scope(|| {
                self.poll
                    .poll(&mut events, Some(time::Duration::from_secs(1)))
            });

            match poll_res {
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }

            let now = time::Instant::now();

            #[cfg(feature = "tracy")]
            {
                tracy_client::plot!(
                    "active streams",
                    self.clients
                        .values()
                        .map(|c| c.in_flight.len())
                        .sum::<usize>() as f64
                );

                tracy_client::plot!(
                    "dgram send buffer space",
                    self.clients
                        .values_mut()
                        .map(|c| c.conn.datagrams().send_buffer_space())
                        .min()
                        .unwrap_or_default() as f64
                );

                tracy_client::plot!("outgoing packet queue", self.outgoing_packets.len() as f64);
            }

            // Check if we're supposed to shut down.
            if let Ok(()) = self.close_recv.try_recv() {
                debug!("shutting down server");
                self.shutting_down = true;
                for client in self.clients.values_mut() {
                    client.conn.close(now, VarInt::from_u32(0), Bytes::new());
                }
            }

            for event in events.iter() {
                // Check if the token is a timeout token.
                let client = self
                    .clients
                    .values_mut()
                    .find(|c| c.timeout_token == event.token());
                if let Some(client) = client {
                    client.timer.read()?;
                    client.conn.handle_timeout(now);
                }
            }

            // Garbage-collect dead sessions.
            self.state.lock().tick()?;

            // Garbage-collect closed clients.
            let endpoint = &mut self.endpoint;
            self.clients.retain(|_, c| {
                // This forwards the final "drained" event to the endpoint.
                c.process_events(endpoint);

                if c.conn.is_drained() {
                    debug!(conn = ?c.handle, remote_addr = ?c.remote_addr, "client disconnected");
                    false
                } else {
                    if c.conn.is_closed() {
                        // Drop the workers, which drops the send/recv channels,
                        // signaling that the workers can exit already.
                        c.in_flight.clear();
                    }

                    true
                }
            });

            if self.shutting_down && self.clients.is_empty() {
                return Ok(());
            } else if self.shutting_down {
                debug!("waiting for {} clients to disconnect", self.clients.len());
            }

            // Read incoming UDP packets and handle them.
            'read: loop {
                let (len, from, to) = match nix::sys::socket::recvmsg(
                    self.socket.as_raw_fd(),
                    &mut [std::io::IoSliceMut::new(&mut self.recv_buf)],
                    Some(&mut self.cmsg_scratch),
                    MsgFlags::empty(),
                ) {
                    Err(e) if e == nix::Error::EAGAIN || e == nix::Error::EWOULDBLOCK => {
                        break 'read;
                    }
                    v => v
                        .map(|msg| {
                            let from_addr = msg
                                .address
                                .and_then(|addr: SockaddrStorage| {
                                    if let Some(in6) = addr.as_sockaddr_in6() {
                                        Some(SocketAddr::V6(std::net::SocketAddrV6::new(
                                            in6.ip(),
                                            in6.port(),
                                            0,
                                            0,
                                        )))
                                    } else {
                                        addr.as_sockaddr_in().map(|in4| {
                                            SocketAddr::V4(std::net::SocketAddrV4::new(
                                                in4.ip(),
                                                in4.port(),
                                            ))
                                        })
                                    }
                                })
                                .ok_or(anyhow!("could not retrieve address"))
                                .context("getting peer address")?;

                            // Packet info is only enabled for sockets bound to
                            // an unspecified address.
                            let mut local_addr = LocalSocketInfo::from_bound(self.addr);
                            for cmsg in msg.cmsgs()? {
                                match cmsg {
                                    ControlMessageOwned::Ipv4PacketInfo(pktinfo) => {
                                        local_addr =
                                            Some(LocalSocketInfo::V4(pktinfo, self.addr.port()));
                                    }
                                    ControlMessageOwned::Ipv6PacketInfo(pktinfo) => {
                                        local_addr =
                                            Some(LocalSocketInfo::V6(pktinfo, self.addr.port()));
                                    }
                                    _ => {}
                                }
                            }

                            Ok::<_, anyhow::Error>((msg.bytes, from_addr, local_addr))
                        })
                        .context("recvmsg error")??,
                };

                let pkt = BytesMut::from(&self.recv_buf[..len]);
                if let Err(e) = self.recv(now, pkt, from, to) {
                    error!("recv failed: {:?}", e);
                }
            }

            // Write out any queued packets.
            while let Some(pkt) = self.outgoing_packets.pop_front() {
                let cmsgs = match &pkt.from {
                    LocalSocketInfo::V4(info, _) => vec![ControlMessage::Ipv4PacketInfo(info)],
                    LocalSocketInfo::V6(info, _) => vec![ControlMessage::Ipv6PacketInfo(info)],
                };

                match nix::sys::socket::sendmsg(
                    self.socket.as_raw_fd(),
                    &[std::io::IoSlice::new(&pkt.buf)],
                    &cmsgs,
                    MsgFlags::empty(),
                    Some::<&SockaddrStorage>(&pkt.to.into()),
                ) {
                    Err(e) if e == nix::Error::EAGAIN || e == nix::Error::EWOULDBLOCK => {
                        self.outgoing_packets.push_front(pkt);
                        continue 'poll;
                    }
                    v => v?,
                };
            }

            // Let workers know if any peers hung up, and let peers know if any
            // workers finished.
            for client in self.clients.values_mut() {
                let mut to_close = Vec::new();
                for (sid, worker) in client.in_flight.iter_mut() {
                    if client.peer_finished.contains(sid) && worker.incoming_messages.is_some() {
                        debug!("peer hung up on stream {:?}:{}", client.handle, sid);
                        worker.incoming_messages.take();
                    }

                    if matches!(
                        worker.done.try_recv(),
                        Ok(()) | Err(oneshot::TryRecvError::Disconnected)
                    ) && worker.outgoing_messages.is_empty()
                        && !client.partial_writes.contains_key(sid)
                    {
                        to_close.push(*sid);
                    }
                }

                for sid in to_close {
                    trace!(sid, "closing stream because worker finished");
                    client.close_stream(sid);
                }
            }

            // Demux packets from in-flight requests and datagrams from attachments.
            for client in self.clients.values_mut() {
                let conn_span = trace_span!("conn_write", conn = ?client.handle);
                let _guard = conn_span.enter();

                if client.conn.is_closed() {
                    continue;
                }

                loop {
                    // Leave messages in the channel if there's no room for them.
                    if client.conn.datagrams().send_buffer_space() < MAX_QUIC_PACKET_SIZE as usize
                    {
                        warn!("datagram send queue full!");
                        break;
                    }

                    let msg = match client.dgram_recv.try_recv() {
                        Ok(msg) => msg,
                        Err(TryRecvError::Disconnected) => unreachable!(),
                        Err(TryRecvError::Empty) => break,
                    };

                    if let Err(e) = client.send_dgram(msg) {
                        error!("failed to send datagram: {e:#}");
                        client.conn.close(
                            now,
                            VarInt::from_u32(ErrorCode::ErrorProtocol as u32),
                            Bytes::new(),
                        );
                        break;
                    }
                }

                let sids: Vec<u64> = client.in_flight.keys().copied().collect();
                for sid in sids {
                    if !client.flush_partial_write(sid) {
                        continue;
                    }

                    loop {
                        let span = trace_span!("stream_write", sid);
                        let _guard = span.enter();

                        let Some(worker) = client.in_flight.get(&sid) else {
                            break;
                        };

                        match worker.outgoing_messages.try_recv() {
                            Ok(msg) => {
                                if !client.write_message(sid, msg, false, &mut self.scratch)? {
                                    // No more write capacity at the moment.
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }

            // Generate outgoing QUIC packets.
            let mut packet_map: HashMap<LocalSocketInfo, Vec<(std::ops::Range<usize>, SocketAddr)>> =
                HashMap::new();
            let mut send_buf = std::mem::take(&mut self.send_buf);
            send_buf.clear();
            let mut transmit_buf = Vec::new();

            for client in self.clients.values_mut() {
                let span = trace_span!("gather_send", conn = ?client.handle);
                let _guard = span.enter();

                // Generate ack-eliciting keepalives for any clients with open
                // streams. Clients with no open streams are allowed to time
                // out.
                client.send_periodic_keepalive(now);
                client.process_events(&mut self.endpoint);

                loop {
                    transmit_buf.clear();
                    let Some(transmit) =
                        client
                            .conn
                            .poll_transmit(now, MAX_TRANSMIT_DATAGRAMS, &mut transmit_buf)
                    else {
                        break;
                    };

                    let start = send_buf.len();
                    send_buf.extend_from_slice(&transmit_buf[..transmit.size]);
                    let end = send_buf.len();

                    let packets = packet_map.entry(client.local_socket_info).or_default();
                    let segment_size = transmit.segment_size.unwrap_or(transmit.size);
                    for off in (start..end).step_by(segment_size) {
                        packets.push((off..(off + segment_size).min(end), transmit.destination));
                    }
                }

                // Sending may have generated endpoint events, too.
                client.process_events(&mut self.endpoint);
                client.update_timeout(now)?;
            }

            // Send out the packets. Pacing is handled by quinn, so everything
            // goes out now.
            for (local_addr, packets) in packet_map {
                let mut sendmmsg = sendmmsg::new();
                for (range, to) in packets {
                    sendmmsg = sendmmsg.sendmsg(&send_buf[range], to, now);
                }

                sendmmsg.finish(&self.socket, local_addr)?;
            }

            self.send_buf = send_buf;
        }
    }

    /// Handles an incoming datagram.
    fn recv(
        &mut self,
        now: time::Instant,
        pkt: BytesMut,
        from: SocketAddr,
        to: Option<LocalSocketInfo>,
    ) -> anyhow::Result<()> {
        let local_ip = to.map(|info| SocketAddr::from(info).ip());
        let mut buf = Vec::new();
        let handle = match self
            .endpoint
            .handle(now, from, local_ip, None, pkt, &mut buf)
        {
            None => return Ok(()),
            Some(DatagramEvent::Response(transmit)) => {
                // For example, a version negotiation packet or stateless reset.
                let to = to.ok_or(anyhow!("no local address found"))?;
                self.outgoing_packets.push_back(Outgoing {
                    buf: Bytes::copy_from_slice(&buf[..transmit.size]),
                    to: transmit.destination,
                    from: to,
                });

                return Ok(());
            }
            Some(DatagramEvent::NewConnection(incoming)) => {
                let Some(to) = to else {
                    self.endpoint.ignore(incoming);
                    bail!("no local address found");
                };

                let at_capacity = match self.server_config.max_connections {
                    Some(max) if self.clients.len() as u32 >= max.get() => {
                        warn!("rejecting connection: max_connections ({}) reached", max);
                        true
                    }
                    _ => false,
                };

                if self.shutting_down || at_capacity {
                    let transmit = self.endpoint.refuse(incoming, &mut buf);
                    self.outgoing_packets.push_back(Outgoing {
                        buf: Bytes::copy_from_slice(&buf[..transmit.size]),
                        to: transmit.destination,
                        from: to,
                    });

                    return Ok(());
                }

                let (handle, conn) = match self.endpoint.accept(incoming, now, &mut buf, None) {
                    Ok(v) => v,
                    Err(e) => {
                        if let Some(transmit) = e.response {
                            self.outgoing_packets.push_back(Outgoing {
                                buf: Bytes::copy_from_slice(&buf[..transmit.size]),
                                to: transmit.destination,
                                from: to,
                            });
                        }

                        bail!("failed to accept connection: {}", e.cause);
                    }
                };

                let mut timer = mio_timerfd::TimerFd::new(mio_timerfd::ClockId::Monotonic)?;
                let timeout_token = mio::Token(self.next_timer_token);
                self.next_timer_token += 1;
                self.poll.registry().register(
                    &mut timer,
                    timeout_token,
                    mio::Interest::READABLE,
                )?;

                let (dgram_send, dgram_recv) = crossbeam_channel::unbounded();
                let dgram_send = WakingSender::new(self.waker.clone(), dgram_send);

                let c = ClientConnection {
                    remote_addr: from,
                    local_socket_info: to,
                    handle,
                    conn,
                    timer,
                    timeout_token,
                    in_flight: BTreeMap::new(),
                    partial_reads: BTreeMap::new(),
                    partial_writes: BTreeMap::new(),
                    readable: Vec::new(),
                    peer_finished: HashSet::new(),
                    dgram_recv,
                    dgram_send,

                    last_keepalive: now,
                };

                debug!("new client connection: {}", from);
                self.clients.insert(handle, c);
                handle
            }
            Some(DatagramEvent::ConnectionEvent(handle, event)) => {
                let Some(client) = self.clients.get_mut(&handle) else {
                    return Ok(());
                };

                client.conn.handle_event(event);
                handle
            }
        };

        let client = self.clients.get_mut(&handle).unwrap();
        client.process_events(&mut self.endpoint);

        for sid in std::mem::take(&mut client.readable) {
            let (messages, fin) = match client.read_messages(sid, &mut self.scratch) {
                Ok(v) => v,
                Err(e) => {
                    if e.downcast_ref::<protocol::ProtocolError>().is_some() {
                        client.err_stream(
                            sid,
                            ErrorCode::ErrorProtocol,
                            Some(e.to_string()),
                            &mut self.scratch,
                        );
                    } else {
                        error!("unexpected error: {}", e);
                        client.err_stream(
                            sid,
                            ErrorCode::ErrorServer,
                            Some("Internal server error".to_string()),
                            &mut self.scratch,
                        );
                    }

                    continue;
                }
            };

            let worker = match client.in_flight.get_mut(&sid) {
                Some(w) => w,
                None if messages.is_empty() => continue,
                None => {
                    let (incoming_send, incoming_recv) = crossbeam_channel::unbounded();
                    let (outgoing_send, outgoing_recv) = crossbeam_channel::unbounded();
                    let outgoing_send = WakingSender::new(self.waker.clone(), outgoing_send);
                    let outgoing_dgrams = client.dgram_send.clone();

                    let (done_send, done_recv) = oneshot::channel();
                    let done_send = WakingOneshot::new(self.waker.clone(), done_send);

                    let state_clone = self.state.clone();
                    let max_dgram_len = match client.conn.datagrams().max_size() {
                        Some(v) => v,
                        None => bail!("client doesn't support datagrams"),
                    };

                    let client_addr = client.remote_addr;
                    self.thread_pool.execute(move || {
                        let span = debug_span!("stream", sid, remote_addr = ?client_addr);
                        let _guard = span.enter();

                        handlers::dispatch(
                            state_clone,
                            incoming_recv,
                            outgoing_send,
                            outgoing_dgrams,
                            max_dgram_len,
                            done_send,
                        );
                    });

                    let worker = StreamWorker {
                        incoming_messages: Some(incoming_send),
                        outgoing_messages: outgoing_recv,
                        done: done_recv,
                    };

                    client.in_flight.entry(sid).or_insert(worker)
                }
            };

            if let Some(incoming) = worker.incoming_messages.as_ref() {
                for msg in messages {
                    if incoming.send(msg).is_err() {
                        // The worker finished execution, so ignore any further
                        // messages.
                        break;
                    }
                }
            }

            if fin {
                // Signal to the worker that the peer has stopped sending
                // messages.
                worker.incoming_messages.take();
            }
        }

        // Reading may have freed up flow control credit.
        client.process_events(&mut self.endpoint);
        client.update_timeout(now)?;

        Ok(())
    }
}

fn quic_server_config(
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> anyhow::Result<quinn_proto::ServerConfig> {
    // The ring provider is deprecated because it lacks post-quantum key
    // exchange, but the alternative (aws-lc-rs) is a large C build.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut tls_config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(cert_chain, key)
    .context("invalid certificate or key")?;

    tls_config.alpn_protocols = vec![protocol::ALPN_PROTOCOL_VERSION.to_vec()];

    let crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(tls_config)?;
    let mut config = quinn_proto::ServerConfig::with_crypto(Arc::new(crypto));

    let mut transport = quinn_proto::TransportConfig::default();
    transport
        // Set the idle timeout to 10s. If any streams are active, we send
        // ack-eliciting frames so that we don't accidentally kill a client
        // that's in the middle of something slow (like launching a session).
        .max_idle_timeout(Some(VarInt::from_u32(10_000).into()))
        .max_concurrent_bidi_streams(VarInt::from_u32(64))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .initial_mtu(MAX_QUIC_PACKET_SIZE)
        .mtu_discovery_config(None)
        // Datagrams carry the audio and video. Quinn only sends datagrams if
        // receiving them is enabled, too.
        .datagram_receive_buffer_size(Some(65536))
        .datagram_send_buffer_size(16 * 1024 * 1024);

    config.transport_config(Arc::new(transport));
    Ok(config)
}

fn self_signed_cert(
    addr: SocketAddr,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let ip = addr.ip();
    assert!(!ip_rfc::global(&ip) && !ip.is_unspecified());

    let certs = rcgen::generate_simple_self_signed(vec![ip.to_string()])
        .context("generating self-signed certificates")?;

    let cert = CertificateDer::from(certs.serialize_der()?);
    let key = PrivatePkcs8KeyDer::from(certs.serialize_private_key_der());
    Ok((vec![cert], key.into()))
}

fn stream_id(sid: u64) -> StreamId {
    StreamId::from(VarInt::from_u64(sid).expect("invalid stream id"))
}

impl ClientConnection {
    /// Processes events from the connection, and exchanges events with the
    /// endpoint.
    fn process_events(&mut self, endpoint: &mut quinn_proto::Endpoint) {
        while let Some(event) = self.conn.poll_endpoint_events() {
            if let Some(event) = endpoint.handle_event(self.handle, event) {
                self.conn.handle_event(event);
            }
        }

        while let Some(event) = self.conn.poll() {
            match event {
                Event::Stream(StreamEvent::Opened { dir: Dir::Bi }) => {
                    while let Some(id) = self.conn.streams().accept(Dir::Bi) {
                        self.readable.push(id.into());
                    }
                }
                Event::Stream(StreamEvent::Readable { id }) => {
                    let sid = u64::from(id);
                    if !self.readable.contains(&sid) {
                        self.readable.push(sid);
                    }
                }
                Event::Stream(StreamEvent::Stopped { id, error_code }) => {
                    // Unlike quiche, quinn doesn't reset the send side
                    // automatically, and the stream isn't freed until it is.
                    debug!(conn = ?self.handle, sid = u64::from(id), %error_code, "stream stopped by client");
                    let _ = self.conn.send_stream(id).reset(error_code);
                    self.peer_finished.insert(id.into());
                }
                Event::ConnectionLost { reason } => {
                    debug!(conn = ?self.handle, "connection lost: {reason}");
                }
                _ => (),
            }
        }
    }

    fn update_timeout(&mut self, now: time::Instant) -> anyhow::Result<()> {
        match self.conn.poll_timeout() {
            // A zero timeout would disarm the timer.
            Some(t) => self.timer.set_timeout(
                &t.saturating_duration_since(now)
                    .max(time::Duration::from_micros(1)),
            )?,
            None => self.timer.disarm()?,
        }

        Ok(())
    }

    fn read_messages(
        &mut self,
        sid: u64,
        scratch: &mut BytesMut,
    ) -> anyhow::Result<(Vec<protocol::MessageType>, bool)> {
        // Start with partial data from the previous call to read_messages.
        scratch.truncate(0);
        if let Some(partial) = self.partial_reads.remove(&sid) {
            scratch.extend_from_slice(&partial);
        }

        let mut stream_fin = false;
        let mut recv = self.conn.recv_stream(stream_id(sid));
        match recv.read(true) {
            Ok(mut chunks) => {
                loop {
                    match chunks.next(usize::MAX) {
                        Ok(Some(chunk)) => scratch.extend_from_slice(&chunk.bytes),
                        Ok(None) | Err(ReadError::Reset(_)) => {
                            stream_fin = true;
                            break;
                        }
                        Err(ReadError::Blocked) => break,
                    }
                }

                // Releases flow control credit, which goes out with the next
                // transmit.
                let _ = chunks.finalize();
            }
            Err(ReadableError::ClosedStream) => stream_fin = true,
            Err(e) => return Err(e.into()),
        }

        if stream_fin {
            debug!(conn = ?self.handle, sid, "stream finished by client");
            self.peer_finished.insert(sid);
        }

        // Read messages (there may be multiple).
        let mut buf = scratch.split();
        let mut messages = Vec::new();
        while !buf.is_empty() {
            match protocol::decode_message(&buf) {
                Ok((msg, len)) => {
                    trace!(
                        conn = ?self.handle,
                        stream_id = sid,
                        len,
                        "received {}", msg
                    );

                    messages.push(msg);
                    buf.advance(len);
                }
                Err(protocol::ProtocolError::InvalidMessageType(t, len)) => {
                    warn!(msgtype = t, len, "ignoring unknown message type");
                    buf.advance(len);
                }
                Err(protocol::ProtocolError::ShortBuffer(n)) => {
                    trace!(
                        "partial message on stream {:?}:{}, need {} bytes",
                        self.handle,
                        sid,
                        n
                    );

                    self.partial_reads.insert(sid, buf);
                    break;
                }
                Err(e) => return Err(e.into()),
            };
        }

        Ok((messages, stream_fin))
    }

    /// Send a message on a stream. Returns Ok(false) if the stream is full.
    fn write_message(
        &mut self,
        sid: u64,
        msg: protocol::MessageType,
        fin: bool,
        scratch: &mut BytesMut,
    ) -> anyhow::Result<bool> {
        scratch.resize(protocol::MAX_MESSAGE_SIZE, 0);
        let len =
            protocol::encode_message(&msg, scratch).context(format!("failed to encode {}", msg))?;

        trace!(len, "sending {}", msg);

        let mut stream = self.conn.send_stream(stream_id(sid));
        match stream.write(&scratch[..len]) {
            Ok(n) if n < len => {
                trace!(n, "partial write");

                let partial = Bytes::copy_from_slice(&scratch[n..len]);
                let old = self.partial_writes.insert(sid, partial);
                assert_eq!(None, old);

                Ok(false)
            }
            Ok(_) => {
                if fin {
                    let _ = stream.finish();
                }

                Ok(true)
            }
            Err(WriteError::Blocked) => {
                trace!("stream blocked");

                let data = Bytes::copy_from_slice(&scratch[..len]);
                let old = self.partial_writes.insert(sid, data);
                assert_eq!(None, old);

                Ok(false)
            }
            // The peer stopped the stream.
            Err(WriteError::Stopped(_)) | Err(WriteError::ClosedStream) => {
                self.peer_finished.insert(sid);
                Ok(true)
            }
        }
    }

    /// Flushes previous partial writes. Returns false if the stream is still
    /// blocked.
    fn flush_partial_write(&mut self, sid: u64) -> bool {
        use std::collections::btree_map::Entry;

        let Entry::Occupied(mut entry) = self.partial_writes.entry(sid) else {
            return true;
        };

        trace!(len = entry.get().len(), "flushing previous partial");
        match self.conn.send_stream(stream_id(sid)).write(entry.get()) {
            Ok(n) if n < entry.get().len() => {
                entry.get_mut().advance(n);
                trace!(len = entry.get().len(), "remaining partial");
                false
            }
            Ok(_) => {
                entry.remove();
                true
            }
            Err(WriteError::Blocked) => false,
            Err(WriteError::Stopped(_)) | Err(WriteError::ClosedStream) => {
                entry.remove();
                self.peer_finished.insert(sid);
                true
            }
        }
    }

    /// Finishes our side of a stream, and stops reading from it.
    fn close_stream(&mut self, sid: u64) {
        let id = stream_id(sid);
        let _ = self.conn.send_stream(id).finish();
        let _ = self.conn.recv_stream(id).stop(VarInt::from_u32(0));
        self.in_flight.remove(&sid);
        self.partial_reads.remove(&sid);
        self.partial_writes.remove(&sid);
        self.peer_finished.remove(&sid);
    }

    /// Send a message as a datagram.
    #[instrument(skip_all)]
    fn send_dgram(&mut self, msg: Vec<u8>) -> anyhow::Result<()> {
        trace!(
            conn = ?self.handle,
            len = msg.len(),
            "sending datagram",
        );

        match self.conn.datagrams().send(Bytes::from(msg), false) {
            Ok(()) => Ok(()),
            Err(SendDatagramError::UnsupportedByPeer) => {
                Err(anyhow!("client doesn't support datagrams"))
            }
            Err(SendDatagramError::Blocked(_)) => {
                warn!("datagram send queue full; dropping datagram");
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Send an Error message on a stream, then shut it down.
    fn err_stream(
        &mut self,
        sid: u64,
        code: ErrorCode,
        error: Option<String>,
        scratch: &mut BytesMut,
    ) {
        let msg = protocol::Error {
            error_text: error.unwrap_or_default(),
            err_code: code.into(),
        };

        let _ = self.write_message(sid, msg.into(), true, scratch);
        let _ = self
            .conn
            .recv_stream(stream_id(sid))
            .stop(VarInt::from_u32(code as u32));

        self.in_flight.remove(&sid);
        self.partial_reads.remove(&sid);
    }

    fn send_periodic_keepalive(&mut self, now: time::Instant) {
        const KEEPALIVE_PERIOD: time::Duration = time::Duration::from_secs(1);

        if self.in_flight.is_empty() || now.duration_since(self.last_keepalive) < KEEPALIVE_PERIOD {
            return;
        }

        // Sends an ack-eliciting PING with the next packet.
        self.last_keepalive = now;
        self.conn.ping();
    }
}
