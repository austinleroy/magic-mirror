// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: BUSL-1.1

//! Sends and receives QUIC packets with `quinn-udp`, which batches them with
//! GSO and GRO where the platform supports it, and handles the local address
//! (pktinfo) and ECN bits for each packet.

use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};

use bytes::BytesMut;
use quinn_udp::{RecvMeta, UdpSocketState, BATCH_SIZE};
use tracing::debug;

/// Room for one datagram of any size, or a GRO batch of up to
/// `gro_segments` full-size packets.
const MAX_DATAGRAM_SIZE: usize = 65536;
const MAX_SEGMENT_SIZE: usize = 1500;
/// Absorbs bursts from quinn's pacer. The kernel caps this at
/// net.core.{w,r}mem_max.
const SOCKET_BUFFER_SIZE: usize = 4 * 1024 * 1024;
/// The kernel rejects GSO sends over 64KiB, even though the socket reports it
/// can segment up to 64 packets. This is the same cap quinn uses.
const MAX_TRANSMIT_SEGMENTS: usize = 10;

pub struct Datagram {
    pub from: SocketAddr,
    pub local_ip: Option<IpAddr>,
    pub ecn: Option<quinn_proto::EcnCodepoint>,
    pub data: BytesMut,
}

pub struct UdpIo {
    socket: mio::net::UdpSocket,
    state: UdpSocketState,
    recv_buf: Vec<u8>,
    recv_chunk_size: usize,
    recv_meta: Vec<RecvMeta>,
}

impl UdpIo {
    pub fn new(socket: mio::net::UdpSocket) -> io::Result<Self> {
        let state = UdpSocketState::new((&socket).into())?;
        let _ = state.set_send_buffer_size((&socket).into(), SOCKET_BUFFER_SIZE);
        let _ = state.set_recv_buffer_size((&socket).into(), SOCKET_BUFFER_SIZE);
        debug!(
            gso_segments = state.max_gso_segments(),
            gro_segments = state.gro_segments(),
            "configured UDP socket"
        );

        let recv_chunk_size = (state.gro_segments() * MAX_SEGMENT_SIZE).max(MAX_DATAGRAM_SIZE);
        Ok(Self {
            socket,
            state,
            recv_buf: vec![0; recv_chunk_size * BATCH_SIZE],
            recv_chunk_size,
            recv_meta: vec![RecvMeta::default(); BATCH_SIZE],
        })
    }

    pub fn socket_mut(&mut self) -> &mut mio::net::UdpSocket {
        &mut self.socket
    }

    /// The most packets to put in one transmit. This drops to 1 if the
    /// network interface turns out not to support GSO.
    pub fn max_gso_segments(&self) -> usize {
        self.state.max_gso_segments().min(MAX_TRANSMIT_SEGMENTS)
    }

    /// Receives a batch of datagrams, splitting GRO batches into individual
    /// packets. Returns an empty batch once the socket has no more data.
    pub fn recv(&mut self) -> io::Result<Vec<Datagram>> {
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
                // ICMP errors from an earlier send can surface here.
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

    /// Sends a transmit from quinn-proto, whose packets are in `contents`.
    /// Packets that can't be sent (including when the socket buffer is full)
    /// are dropped, and quinn-proto handles them like any other loss.
    pub fn send(&mut self, transmit: &quinn_proto::Transmit, contents: &[u8]) {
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
#[cfg(test)]
mod test {
    use std::time;

    use super::*;

    #[test]
    fn gso_roundtrip() -> anyhow::Result<()> {
        let mut rx = UdpIo::new(mio::net::UdpSocket::bind("127.0.0.1:0".parse()?)?)?;
        let mut tx = UdpIo::new(mio::net::UdpSocket::bind("127.0.0.1:0".parse()?)?)?;
        let destination = rx.socket.local_addr()?;

        // Three full segments and a short final one, sent as one transmit.
        let sizes = [1200, 1200, 1200, 500];
        let contents: Vec<u8> = sizes
            .iter()
            .enumerate()
            .flat_map(|(i, &len)| vec![i as u8; len])
            .collect();
        let transmit = quinn_proto::Transmit {
            destination,
            ecn: None,
            size: contents.len(),
            segment_size: Some(1200),
            src_ip: None,
        };

        tx.send(&transmit, &contents);

        let mut received = Vec::new();
        let deadline = time::Instant::now() + time::Duration::from_secs(5);
        while received.len() < sizes.len() && time::Instant::now() < deadline {
            received.extend(rx.recv()?);
            std::thread::sleep(time::Duration::from_millis(1));
        }

        // Whether or not the kernel coalesced them with GRO, each packet
        // comes out separately, with its local address.
        assert_eq!(
            received.iter().map(|d| d.data.len()).collect::<Vec<_>>(),
            sizes
        );
        for (i, d) in received.iter().enumerate() {
            assert!(d.data.iter().all(|&b| b == i as u8));
            assert_eq!(d.from, tx.socket.local_addr()?);
            assert_eq!(d.local_ip, Some(destination.ip()));
        }

        Ok(())
    }

    #[test]
    fn ecn_roundtrip() -> anyhow::Result<()> {
        let mut rx = UdpIo::new(mio::net::UdpSocket::bind("127.0.0.1:0".parse()?)?)?;
        let mut tx = UdpIo::new(mio::net::UdpSocket::bind("127.0.0.1:0".parse()?)?)?;

        // Some kernels don't report ECN for GRO batches, so this sends a
        // single packet.
        let transmit = quinn_proto::Transmit {
            destination: rx.socket.local_addr()?,
            ecn: Some(quinn_proto::EcnCodepoint::Ect0),
            size: 100,
            segment_size: None,
            src_ip: None,
        };
        tx.send(&transmit, &[0; 100]);

        let mut received = Vec::new();
        let deadline = time::Instant::now() + time::Duration::from_secs(5);
        while received.is_empty() && time::Instant::now() < deadline {
            received.extend(rx.recv()?);
            std::thread::sleep(time::Duration::from_millis(1));
        }

        assert_eq!(received.len(), 1);
        assert_eq!(received[0].ecn, Some(quinn_proto::EcnCodepoint::Ect0));
        Ok(())
    }
}