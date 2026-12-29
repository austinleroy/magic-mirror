// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

//! Sends and receives QUIC packets with `quinn-udp`, which batches received
//! packets (with GRO on Linux and Windows) and handles ECN bits. On other
//! platforms, it receives one packet at a time.

use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};

use bytes::BytesMut;
use quinn_udp::{RecvMeta, UdpSocketState, BATCH_SIZE};
use tracing::debug;

/// The largest datagram we expect without GRO.
const MAX_DATAGRAM_SIZE: usize = 65536;
/// The largest single packet inside a GRO batch.
const MAX_SEGMENT_SIZE: usize = 1500;
/// Video arrives in bursts, so a large receive buffer avoids dropping packets
/// while the connection thread is busy. The OS may cap this.
const RECV_BUFFER_SIZE: usize = 4 * 1024 * 1024;
/// The kernel rejects GSO sends over 64KiB. This is the same cap quinn uses.
const MAX_TRANSMIT_SEGMENTS: usize = 10;

pub(super) struct Datagram {
    pub(super) from: SocketAddr,
    pub(super) local_ip: Option<IpAddr>,
    pub(super) ecn: Option<quinn_proto::EcnCodepoint>,
    pub(super) data: BytesMut,
}

pub(super) struct UdpIo {
    socket: mio::net::UdpSocket,
    state: UdpSocketState,
    recv_buf: Vec<u8>,
    recv_chunk_size: usize,
    recv_meta: Vec<RecvMeta>,
}

impl UdpIo {
    pub(super) fn new(socket: mio::net::UdpSocket) -> io::Result<Self> {
        let state = UdpSocketState::new((&socket).into())?;
        let _ = state.set_recv_buffer_size((&socket).into(), RECV_BUFFER_SIZE);
        debug!(
            gso_segments = state.max_gso_segments(),
            gro_segments = state.gro_segments(),
            "configured UDP socket"
        );

        let recv_chunk_size = (state.gro_segments() * MAX_SEGMENT_SIZE).max(MAX_DATAGRAM_SIZE);

        Ok(Self {
            socket,
            recv_buf: vec![0; recv_chunk_size * BATCH_SIZE],
            recv_chunk_size,
            recv_meta: vec![RecvMeta::default(); BATCH_SIZE],
            state,
        })
    }

    pub(super) fn socket_mut(&mut self) -> &mut mio::net::UdpSocket {
        &mut self.socket
    }

    /// The most packets to put in one transmit.
    pub(super) fn max_gso_segments(&self) -> usize {
        self.state.max_gso_segments().min(MAX_TRANSMIT_SEGMENTS)
    }

    /// Receives a batch of datagrams, splitting GRO batches into individual
    /// packets. Returns an empty batch once the socket has no more data.
    pub(super) fn recv(&mut self) -> io::Result<Vec<Datagram>> {
        let n = loop {
            let mut bufs: Vec<_> = self
                .recv_buf
                .chunks_mut(self.recv_chunk_size)
                .map(IoSliceMut::new)
                .collect();

            match self
                .state
                .recv((&self.socket).into(), &mut bufs, &mut self.recv_meta)
            {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Vec::new()),
                // ICMP errors from an earlier send can surface here (notably
                // on Windows).
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e),
            }
        };

        let mut datagrams = Vec::new();
        for (meta, buf) in self.recv_meta[..n]
            .iter()
            .zip(self.recv_buf.chunks(self.recv_chunk_size))
        {
            let ecn = meta
                .ecn
                .and_then(|ecn| quinn_proto::EcnCodepoint::from_bits(ecn as u8));

            let mut data = BytesMut::from(&buf[..meta.len]);
            while !data.is_empty() {
                datagrams.push(Datagram {
                    from: meta.addr,
                    local_ip: meta.dst_ip,
                    ecn,
                    data: data.split_to(meta.stride.min(data.len())),
                });
            }
        }

        Ok(datagrams)
    }

    /// Sends a transmit from quinn-proto, whose packets are in `contents`. If
    /// the socket is full, the packets are dropped; quinn-proto treats that
    /// like any other loss. The client sends little, so that's rare.
    pub(super) fn send(&mut self, transmit: &quinn_proto::Transmit, contents: &[u8]) {
        let transmit = quinn_udp::Transmit {
            destination: transmit.destination,
            ecn: transmit
                .ecn
                .and_then(|ecn| quinn_udp::EcnCodepoint::from_bits(ecn as u8)),
            contents,
            segment_size: transmit.segment_size,
            src_ip: transmit.src_ip,
        };

        if let Err(e) = self.state.try_send((&self.socket).into(), &transmit) {
            debug!("failed to send UDP packet: {e}");
        }
    }
}
