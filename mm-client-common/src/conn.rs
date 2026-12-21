// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

mod hostport;

const DEFAULT_PORT: u16 = 9599;
const MAX_QUIC_PACKET_SIZE: u16 = 1350;
/// Large enough for any UDP datagram we might receive.
const RECV_BUFFER_SIZE: usize = 65536;

const SOCKET: mio::Token = mio::Token(0);
const WAKER: mio::Token = mio::Token(1);

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::{atomic::Ordering, Arc},
    time,
};

use bytes::{Buf, Bytes, BytesMut};
use futures::channel::oneshot;
use mm_protocol as protocol;
use quinn_proto::{
    ConnectionError, ConnectionHandle, DatagramEvent, Dir, Event, ReadError, ReadableError,
    StreamEvent, StreamId, VarInt, WriteError,
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use tracing::{debug, error, info, trace, warn};

use crate::stats::StatsCollector;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ConnError {
    #[error("invalid address: {0}")]
    InvalidAddress(String),
    #[error("unexpected OS error: {0}")]
    Unknown(#[from] Arc<std::io::Error>),
    #[error("QUIC error: {0}")]
    QuicError(String),
    #[error("TLS error: {0}")]
    TlsError(String),
    #[error("connection timeout")]
    Timeout,
    #[error("connection closed due to inactivity")]
    Idle,
    #[error("closed by peer: {0}")]
    PeerError(String),
    #[error("protocol error")]
    ProtocolError(#[from] protocol::ProtocolError),
}

// In order to let ConnError implement Clone, we need to wrap io::Error in Arc;
// but then we lose From<io::Error>, which breaks the ? operator.
impl From<std::io::Error> for ConnError {
    fn from(e: std::io::Error) -> Self {
        Self::Unknown(Arc::new(e))
    }
}

impl From<rustls::Error> for ConnError {
    fn from(e: rustls::Error) -> Self {
        Self::TlsError(e.to_string())
    }
}

impl From<ConnectionError> for ConnError {
    fn from(e: ConnectionError) -> Self {
        match e {
            ConnectionError::TimedOut => Self::Idle,
            ConnectionError::ConnectionClosed(_) | ConnectionError::ApplicationClosed(_) => {
                Self::PeerError(e.to_string())
            }
            _ => Self::QuicError(e.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ConnEvent {
    StreamMessage(u64, protocol::MessageType),
    Datagram(protocol::MessageType),
    StreamClosed(u64),
}

pub(crate) struct OutgoingMessage {
    pub(crate) sid: u64,
    pub(crate) msg: protocol::MessageType,
    pub(crate) fin: bool,
}

/// Data that couldn't be written to a stream because of flow control.
struct PendingWrite {
    buf: BytesMut,
    fin: bool,
}

pub(crate) struct Conn {
    scratch: BytesMut,
    recv_buf: Vec<u8>,
    send_buf: Vec<u8>,
    socket: mio::net::UdpSocket,
    poll: mio::Poll,
    waker: Arc<mio::Waker>,

    endpoint: quinn_proto::Endpoint,
    handle: ConnectionHandle,
    conn: quinn_proto::Connection,

    partial_reads: HashMap<u64, BytesMut>,
    pending_writes: HashMap<u64, PendingWrite>,
    /// The next client-initiated bidirectional stream ID that we haven't
    /// opened yet.
    next_open_sid: u64,
    /// Messages for streams we can't open yet, because of the peer's stream
    /// limit.
    blocked_messages: VecDeque<OutgoingMessage>,

    shutdown: oneshot::Receiver<()>,
    shutting_down: bool,

    incoming: flume::Sender<ConnEvent>,
    outgoing: flume::Receiver<OutgoingMessage>,

    ready: Option<oneshot::Sender<Result<(), ConnError>>>,

    stats_timer: time::Instant,
    stats_collector: Arc<StatsCollector>,
}

impl Conn {
    pub fn new(
        addr: &str,
        incoming: flume::Sender<ConnEvent>,
        outgoing: flume::Receiver<OutgoingMessage>,
        ready: oneshot::Sender<Result<(), ConnError>>,
        shutdown: oneshot::Receiver<()>,
        stats: Arc<StatsCollector>,
    ) -> Result<Self, ConnError> {
        let (hostname, server_addr) = resolve_server(addr)?;
        let bind_addr = match server_addr {
            std::net::SocketAddr::V4(_) => "0.0.0.0:0",
            std::net::SocketAddr::V6(_) => "[::]:0",
        };

        let mut socket = mio::net::UdpSocket::bind(bind_addr.parse().unwrap())?;

        // The ring provider is deprecated because it lacks post-quantum key
        // exchange, but the alternative (aws-lc-rs) is a large C build.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?;

        let mut tls_config = if !ip_rfc::global(&server_addr.ip()) {
            warn!("skipping TLS verification for private server address");
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(SkipServerVerification(provider)))
                .with_no_client_auth()
        } else {
            use rustls_platform_verifier::BuilderVerifierExt;
            builder.with_platform_verifier()?.with_no_client_auth()
        };

        tls_config.alpn_protocols = vec![protocol::ALPN_PROTOCOL_VERSION.to_vec()];

        let crypto = quinn_proto::crypto::rustls::QuicClientConfig::try_from(tls_config)
            .map_err(|e| ConnError::TlsError(e.to_string()))?;
        let mut config = quinn_proto::ClientConfig::new(Arc::new(crypto));

        let mut transport = quinn_proto::TransportConfig::default();
        transport
            .max_idle_timeout(Some(VarInt::from_u32(60_000).into()))
            .initial_mtu(MAX_QUIC_PACKET_SIZE)
            .mtu_discovery_config(None)
            .datagram_receive_buffer_size(Some(8 * 1024 * 1024));
        config.transport_config(Arc::new(transport));

        let mut endpoint = quinn_proto::Endpoint::new(
            Arc::new(quinn_proto::EndpointConfig::default()),
            None,
            false,
            None,
        );

        let (handle, conn) = endpoint
            .connect(time::Instant::now(), config, server_addr, &hostname)
            .map_err(|e| ConnError::QuicError(e.to_string()))?;

        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(mio::Waker::new(poll.registry(), WAKER)?);

        poll.registry()
            .register(&mut socket, SOCKET, mio::Interest::READABLE)?;

        Ok(Self {
            scratch: BytesMut::with_capacity(protocol::MAX_MESSAGE_SIZE),
            recv_buf: vec![0; RECV_BUFFER_SIZE],
            send_buf: Vec::with_capacity(MAX_QUIC_PACKET_SIZE as usize),
            socket,
            poll,
            waker,

            endpoint,
            handle,
            conn,

            partial_reads: HashMap::new(),
            pending_writes: HashMap::new(),
            next_open_sid: 0,
            blocked_messages: VecDeque::new(),

            shutdown,
            shutting_down: false,

            incoming,
            outgoing,

            ready: Some(ready),

            stats_timer: time::Instant::now(),
            stats_collector: stats,
        })
    }

    pub fn waker(&self) -> Arc<mio::Waker> {
        self.waker.clone()
    }

    pub fn run(&mut self, connect_timeout: time::Duration) -> Result<(), ConnError> {
        let mut events = mio::Events::with_capacity(1024);
        let start = time::Instant::now();
        let mut first_iteration = true;

        loop {
            const ONE_SECOND: time::Duration = time::Duration::from_secs(1);
            let timeout = if std::mem::take(&mut first_iteration) {
                // Send the first handshake packet right away.
                time::Duration::ZERO
            } else {
                self.conn.poll_timeout().map_or(ONE_SECOND, |t| {
                    t.saturating_duration_since(time::Instant::now())
                        .min(ONE_SECOND)
                })
            };

            match self.poll.poll(&mut events, Some(timeout)) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }

            let now = time::Instant::now();
            if self.conn.poll_timeout().is_some_and(|t| now >= t) {
                self.conn.handle_timeout(now);
            }

            if self.ready.is_some() && start.elapsed() > connect_timeout {
                let _ = self.ready.take().unwrap().send(Err(ConnError::Timeout));
                return Err(ConnError::Timeout);
            }

            if let Ok(Some(())) = self.shutdown.try_recv() {
                self.start_shutdown();
            }

            if (now - self.stats_timer) > time::Duration::from_millis(200) {
                self.stats_timer = now;
                self.stats_collector
                    .rtt_us
                    .store(self.conn.rtt().as_micros() as u64, Ordering::SeqCst);
            }

            // Read incoming UDP packets and handle them.
            loop {
                // TODO: use recv_mmsg for a small efficiency boost.
                let (len, from) = match self.socket.recv_from(&mut self.recv_buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        break;
                    }
                    v => v?,
                };

                let data = BytesMut::from(&self.recv_buf[..len]);
                self.send_buf.clear();
                match self
                    .endpoint
                    .handle(now, from, None, None, data, &mut self.send_buf)
                {
                    Some(DatagramEvent::ConnectionEvent(handle, event))
                        if handle == self.handle =>
                    {
                        self.conn.handle_event(event);
                    }
                    Some(DatagramEvent::Response(transmit)) => {
                        let _ = self
                            .socket
                            .send_to(&self.send_buf[..transmit.size], transmit.destination);
                    }
                    _ => (),
                }
            }

            if let Some(res) = self.process_events()? {
                return res;
            }

            if !self.conn.is_handshaking() && !self.shutting_down {
                self.flush_pending_writes();

                // Retry messages for streams we couldn't open before.
                while let Some(msg) = self.blocked_messages.pop_front() {
                    if let Some(msg) = self.send_message(msg)? {
                        self.blocked_messages.push_front(msg);
                        break;
                    }
                }

                // Enqueue outgoing messages.
                loop {
                    match self.outgoing.try_recv() {
                        Ok(msg) => {
                            if msg.sid >= self.next_open_sid && !self.blocked_messages.is_empty()
                            {
                                // Preserve the order in which streams are
                                // opened.
                                self.blocked_messages.push_back(msg);
                            } else if let Some(msg) = self.send_message(msg)? {
                                self.blocked_messages.push_back(msg);
                            }
                        }
                        Err(flume::TryRecvError::Empty) => {
                            break;
                        }
                        Err(flume::TryRecvError::Disconnected) => {
                            self.start_shutdown();
                            break;
                        }
                    }
                }
            }

            // Write out UDP packets.
            loop {
                self.send_buf.clear();
                let Some(transmit) = self.conn.poll_transmit(now, 1, &mut self.send_buf) else {
                    break;
                };

                // TODO implement pacing with SO_TXTIME. (We can do
                // sendmmsg at the same time).
                match self
                    .socket
                    .send_to(&self.send_buf[..transmit.size], transmit.destination)
                {
                    Ok(_) => (),
                    // Treat this as packet loss.
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                    Err(e) => return Err(e.into()),
                }
            }

            if let Some(res) = self.process_events()? {
                return res;
            }

            if self.shutting_down && self.conn.is_closed() {
                // The CONNECTION_CLOSE frame has been sent.
                return Ok(());
            }
        }
    }

    /// Handles events from the connection. Returns Some if the connection
    /// was lost.
    #[allow(clippy::type_complexity)]
    fn process_events(&mut self) -> Result<Option<Result<(), ConnError>>, ConnError> {
        while let Some(event) = self.conn.poll_endpoint_events() {
            if let Some(event) = self.endpoint.handle_event(self.handle, event) {
                self.conn.handle_event(event);
            }
        }

        while let Some(event) = self.conn.poll() {
            match event {
                Event::Connected => {
                    trace!("connection ready");
                    if let Some(ready) = self.ready.take() {
                        let _ = ready.send(Ok(()));
                    }
                }
                Event::ConnectionLost { reason } => {
                    if self.shutting_down && matches!(reason, ConnectionError::LocallyClosed) {
                        return Ok(Some(Ok(())));
                    }

                    debug!("connection lost: {reason}");
                    let err = ConnError::from(reason);
                    if let Some(ready) = self.ready.take() {
                        let _ = ready.send(Err(err.clone()));
                    }

                    return Ok(Some(Err(err)));
                }
                Event::Stream(StreamEvent::Readable { id }) => {
                    self.pump_stream(id.into())?;
                }
                Event::Stream(StreamEvent::Opened { dir }) => {
                    while let Some(id) = self.conn.streams().accept(dir) {
                        self.pump_stream(id.into())?;
                    }
                }
                Event::Stream(StreamEvent::Stopped { id, error_code }) => {
                    // Unlike quiche, quinn doesn't reset the send side
                    // automatically, and the stream isn't freed until it is.
                    debug!(sid = u64::from(id), %error_code, "stream stopped by server");
                    let _ = self.conn.send_stream(id).reset(error_code);
                    self.pending_writes.remove(&u64::from(id));
                }
                Event::DatagramReceived => {
                    while let Some(dgram) = self.conn.datagrams().recv() {
                        self.recv_dgram(dgram)?;
                    }
                }
                _ => (),
            }
        }

        Ok(None)
    }

    fn recv_dgram(&mut self, dgram: Bytes) -> Result<(), ConnError> {
        let (msg, msg_len) = match protocol::decode_message(&dgram) {
            Ok(v) => v,
            Err(protocol::ProtocolError::InvalidMessageType(t, _)) => {
                warn!(msg_type = t, "ignoring unknown message type");
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };

        debug_assert_eq!(msg_len, dgram.len());
        trace!(%msg, len = dgram.len(), "received datagram");

        if self.incoming.send(ConnEvent::Datagram(msg)).is_err() {
            self.start_shutdown();
        }

        Ok(())
    }

    fn pump_stream(&mut self, sid: u64) -> Result<(), ConnError> {
        let mut buf = self.partial_reads.remove(&sid).unwrap_or_default();

        let mut stream_fin = false;
        match self.conn.recv_stream(stream_id(sid)).read(true) {
            Ok(mut chunks) => {
                loop {
                    match chunks.next(usize::MAX) {
                        Ok(Some(chunk)) => buf.extend_from_slice(&chunk.bytes),
                        Ok(None) | Err(ReadError::Reset(_)) => {
                            stream_fin = true;
                            break;
                        }
                        Err(ReadError::Blocked) => break,
                    }
                }

                // Releases flow control credit.
                let _ = chunks.finalize();
            }
            // Already finished.
            Err(ReadableError::ClosedStream) => return Ok(()),
            Err(e) => return Err(ConnError::QuicError(e.to_string())),
        }

        // Read messages (there may be multiple).
        while !buf.is_empty() {
            let (msg, len) = match protocol::decode_message(&buf) {
                Ok(v) => v,
                Err(protocol::ProtocolError::ShortBuffer(n)) => {
                    debug!(have = buf.len(), need = n, sid, "partial message");
                    self.partial_reads.insert(sid, buf);
                    break;
                }
                Err(e) => {
                    error!("protocol error: {:#}", e);
                    break;
                }
            };

            trace!(
                sid,
                %msg,
                len,
                fin = stream_fin,
                "received msg",
            );

            buf.advance(len);
            if self
                .incoming
                .send(ConnEvent::StreamMessage(sid, msg))
                .is_err()
            {
                self.start_shutdown();
                return Ok(());
            }
        }

        if stream_fin {
            debug!(sid, "stream finished by server");
            self.partial_reads.remove(&sid);
            if self.incoming.send(ConnEvent::StreamClosed(sid)).is_err() {
                self.start_shutdown();
            }
        }

        Ok(())
    }

    /// Sends a message on a stream, opening it first if necessary. Returns
    /// the message if the stream can't be opened yet.
    fn send_message(
        &mut self,
        msg: OutgoingMessage,
    ) -> Result<Option<OutgoingMessage>, ConnError> {
        let OutgoingMessage { sid, msg, fin } = msg;

        // Streams are opened in order, so open any we skipped over.
        while self.next_open_sid <= sid {
            match self.conn.streams().open(Dir::Bi) {
                Some(id) => {
                    debug_assert_eq!(u64::from(id), self.next_open_sid);
                    self.next_open_sid += 4;
                }
                None => {
                    debug!(sid, "stream limit reached; delaying message");
                    return Ok(Some(OutgoingMessage { sid, msg, fin }));
                }
            }
        }

        self.scratch.resize(protocol::MAX_MESSAGE_SIZE, 0);
        let len = protocol::encode_message(&msg, &mut self.scratch)?;
        let data = &self.scratch[..len];

        trace!(sid, %msg, fin, "sending message");

        // Data has to go out in order.
        if let Some(pending) = self.pending_writes.get_mut(&sid) {
            pending.buf.extend_from_slice(data);
            pending.fin |= fin;
            return Ok(None);
        }

        let mut stream = self.conn.send_stream(stream_id(sid));
        let written = match stream.write(data) {
            Ok(n) => n,
            Err(WriteError::Blocked) => 0,
            Err(WriteError::Stopped(_)) | Err(WriteError::ClosedStream) => {
                debug!(sid, %msg, "dropping outgoing message for finished stream");
                return Ok(None);
            }
        };

        if written < len {
            trace!(sid, written, len, "stream blocked");
            self.pending_writes.insert(
                sid,
                PendingWrite {
                    buf: BytesMut::from(&data[written..]),
                    fin,
                },
            );
        } else if fin {
            let _ = stream.finish();
        }

        Ok(None)
    }

    fn flush_pending_writes(&mut self) {
        self.pending_writes.retain(|sid, pending| {
            let mut stream = self.conn.send_stream(stream_id(*sid));
            match stream.write(&pending.buf) {
                Ok(n) => pending.buf.advance(n),
                Err(WriteError::Blocked) => return true,
                Err(WriteError::Stopped(_)) | Err(WriteError::ClosedStream) => return false,
            }

            if !pending.buf.is_empty() {
                return true;
            }

            if pending.fin {
                let _ = stream.finish();
            }

            false
        });
    }

    fn start_shutdown(&mut self) {
        if !self.shutting_down {
            self.conn
                .close(time::Instant::now(), VarInt::from_u32(0), Bytes::new());
            self.shutting_down = true;
        }
    }
}

fn stream_id(sid: u64) -> StreamId {
    StreamId::from(VarInt::from_u64(sid).expect("invalid stream id"))
}

/// Accepts any server certificate, but still checks that the server holds the
/// corresponding private key.
#[derive(Debug)]
struct SkipServerVerification(Arc<CryptoProvider>);

impl ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn resolve_server(hostport: &str) -> Result<(String, SocketAddr), ConnError> {
    use std::net::ToSocketAddrs;

    let Ok((host, port)) = hostport::split_host_port(hostport) else {
        return Err(ConnError::InvalidAddress(hostport.to_string()));
    };

    let port = port.unwrap_or_else(|| {
        info!("using default port ({DEFAULT_PORT})");
        DEFAULT_PORT
    });

    // Rust chokes on zone identifiers. They are rarely needed.
    let host = if let Some((before, _)) = host.rsplit_once('%') {
        before
    } else {
        &host
    };

    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|_| ConnError::InvalidAddress(hostport.to_string()))?
        .next()
        .unwrap();

    Ok((host.to_string(), addr))
}
