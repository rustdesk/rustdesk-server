//! A connected UDP client only accepts packets from the address it contacted.
//! Use that address for replies and for later notifications to the same peer.

use hbb_common::{
    bail, bytes::BytesMut, rendezvous_proto::RendezvousMessage, udp::FramedSocket, ResultType,
};
use std::net::SocketAddr;

pub(crate) struct UdpListener<'s> {
    socket: Socket<'s>,
    buf: BytesMut,
}

enum Socket<'s> {
    Framed(&'s mut FramedSocket),
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Wildcard(pktinfo::Wildcard<'s>),
}

// Keep the two ends together. In particular, a TCP request from A must
// notify B using the local destination of B's own UDP registration.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UdpEndpoint {
    pub addr: SocketAddr,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    source: Option<pktinfo::Source>,
}

impl From<SocketAddr> for UdpEndpoint {
    fn from(addr: SocketAddr) -> Self {
        Self {
            addr,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            source: None,
        }
    }
}

pub(crate) struct Reply<'a, 's> {
    pub endpoint: UdpEndpoint,
    socket: &'a mut Socket<'s>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    output: &'a mut [u8],
}

impl<'s> UdpListener<'s> {
    pub fn new(socket: &'s mut FramedSocket) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if matches!(socket.local_addr(), Some(SocketAddr::V6(a)) if a.ip().is_unspecified()) {
            if let FramedSocket::Direct(f) = socket {
                // This listener reads from the socket directly. Reuse the
                // 64 KiB already reserved by UdpFramed for the same purpose.
                let mut buf = std::mem::take(f.read_buffer_mut());
                buf.resize(64 * 1024, 0);
                return Self {
                    socket: Socket::Wildcard(pktinfo::Wildcard::new(f.get_ref())),
                    buf,
                };
            }
        }
        Self {
            socket: Socket::Framed(socket),
            buf: BytesMut::new(),
        }
    }

    pub async fn recv(&mut self) -> ResultType<(&[u8], Reply<'_, 's>)> {
        match &mut self.socket {
            Socket::Framed(f) => {
                let Some(packet) = f.next().await else {
                    bail!("UDP socket closed");
                };
                let (bytes, addr) = packet?;
                self.buf = bytes;
                Ok((
                    &self.buf,
                    Reply {
                        endpoint: UdpEndpoint::from(SocketAddr::from(addr)),
                        socket: &mut self.socket,
                        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                        output: &mut [],
                    },
                ))
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Socket::Wildcard(udp) => {
                let (n, peer, source) = udp.recv(&mut self.buf).await?;
                let (request, output) = self.buf.split_at_mut(n);
                Ok((
                    request,
                    Reply {
                        endpoint: UdpEndpoint { addr: peer, source },
                        socket: &mut self.socket,
                        output,
                    },
                ))
            }
        }
    }

    pub async fn send_to(
        &mut self,
        msg: &RendezvousMessage,
        endpoint: UdpEndpoint,
    ) -> ResultType<()> {
        Reply {
            endpoint,
            socket: &mut self.socket,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            output: &mut self.buf,
        }
        .send(msg)
        .await
    }
}

impl Reply<'_, '_> {
    // Use the unused tail of the datagram buffer. A large request may
    // leave too little room for its reply, so keep the normal fallback.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn encode<'a>(
        msg: &RendezvousMessage,
        output: &'a mut [u8],
    ) -> ResultType<std::borrow::Cow<'a, [u8]>> {
        use hbb_common::protobuf::{CodedOutputStream, Message};
        use std::borrow::Cow;

        if msg.compute_size() > output.len() as u64 {
            return Ok(Cow::Owned(msg.write_to_bytes()?));
        }
        msg.check_initialized()?;
        let written = {
            let mut stream = CodedOutputStream::bytes(output);
            msg.write_to_with_cached_sizes(&mut stream)?;
            stream.total_bytes_written() as usize
        };
        Ok(Cow::Borrowed(&output[..written]))
    }

    pub async fn send(&mut self, msg: &RendezvousMessage) -> ResultType<()> {
        match self.socket {
            Socket::Framed(socket) => socket.send(msg, self.endpoint.addr).await,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Socket::Wildcard(udp) => {
                let bytes = Self::encode(msg, self.output)?;
                udp.send(&bytes, self.endpoint.addr, self.endpoint.source.as_ref())
                    .await?;
                Ok(())
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod pktinfo {
    use hbb_common::{
        bytes::{Buf, BufMut},
        log,
        tokio::{io::Interest, net::UdpSocket},
    };
    use socket2_plus::{
        cmsg_space, CMsgLevel, CMsgType, MsgHdr, MsgHdrInit, PktInfoV6, SockAddr, SockRef,
        CMSG_LEVEL_IPPROTO_IPV6, CMSG_TYPE_IPV6_PKTINFO,
    };
    use std::{
        io::{self, IoSlice, IoSliceMut},
        mem::size_of,
        net::{Ipv6Addr, SocketAddr},
    };

    // IPV6_PKTINFO uses the same in6_pktinfo for receive and send. Store
    // only its address and interface index, not a control buffer per peer.
    #[derive(Clone, Copy, Debug)]
    pub(super) struct Source([u8; PktInfoV6::size()]);

    const SPACE: usize = cmsg_space(PktInfoV6::size());
    const HEADER: usize = cmsg_space(0);
    // cmsghdr contains a native length followed by two C ints. The length
    // field is 32 bits on Darwin, including on 64-bit targets.
    const LEN_BYTES: usize = HEADER - size_of::<CMsgLevel>() - size_of::<CMsgType>();
    const _: () = assert!(matches!(LEN_BYTES, 4 | 8) && HEADER + PktInfoV6::size() <= SPACE);

    #[repr(align(8))]
    struct Control([u8; SPACE]);

    impl Control {
        fn new(source: &Source) -> Self {
            let mut control = Self([0; SPACE]);
            let mut data = control.0.as_mut_slice();
            data.put_uint_ne((HEADER + PktInfoV6::size()) as u64, LEN_BYTES);
            data.put_i32_ne(CMSG_LEVEL_IPPROTO_IPV6);
            data.put_i32_ne(CMSG_TYPE_IPV6_PKTINFO);
            data.put_slice(&source.0);
            control
        }

        fn source(&self) -> Option<Source> {
            // Only IPV6_PKTINFO is enabled and the buffer fits just one
            // complete message. Validate it in place without allocating a Vec.
            let mut data = self.0.as_slice();
            if data.get_uint_ne(LEN_BYTES) != (HEADER + PktInfoV6::size()) as u64
                || data.get_i32_ne() != CMSG_LEVEL_IPPROTO_IPV6
                || data.get_i32_ne() != CMSG_TYPE_IPV6_PKTINFO
            {
                return None;
            }
            // in6_pktinfo starts with the destination in network byte order.
            let mut payload = [0; PktInfoV6::size()];
            data.copy_to_slice(&mut payload);
            let ip = Ipv6Addr::from(payload.as_slice().get_u128());
            if ip.is_unspecified() || ip.is_multicast() || ip.to_ipv4_mapped().is_some() {
                return None;
            }
            Some(Source(payload))
        }
    }

    #[test]
    fn accept_only_complete_unicast_packet_info() {
        assert!(Control([0; SPACE]).source().is_none());
        let mut source = Control::new(&Source([0x15; PktInfoV6::size()]));
        for ip in ["::", "ff02::1", "::ffff:192.0.2.1", "2001:db8::1"] {
            source.0[HEADER..HEADER + 16]
                .copy_from_slice(&ip.parse::<Ipv6Addr>().unwrap().octets());
            assert_eq!(source.source().is_some(), ip == "2001:db8::1");
        }
        assert_eq!(Control::new(&source.source().unwrap()).0, source.0);
        for index in [0, LEN_BYTES, HEADER - 1] {
            source.0[index] ^= 1;
            assert!(source.source().is_none());
            source.0[index] ^= 1;
        }
    }

    pub(super) struct Wildcard<'s> {
        udp: &'s UdpSocket,
        // On Windows, constructing a SockRef looks up WSARecvMsg. Do it once.
        raw: SockRef<'s>,
        enabled: bool,
    }

    impl<'s> Wildcard<'s> {
        pub(super) fn new(udp: &'s UdpSocket) -> Self {
            let raw = SockRef::from(udp);
            let enabled = match raw.set_recv_pktinfo_v6() {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("Cannot enable IPv6 packet info: {e}");
                    false
                }
            };
            Self { udp, raw, enabled }
        }

        pub(super) async fn recv(
            &mut self,
            buf: &mut [u8],
        ) -> io::Result<(usize, SocketAddr, Option<Source>)> {
            while self.enabled {
                match self
                    .udp
                    .async_io(Interest::READABLE, || self.recv_msg(buf))
                    .await
                {
                    // Winsock reports ICMP Port Unreachable from a previous
                    // send on the next receive. Only that peer went away.
                    #[cfg(windows)]
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                        hbb_common::tokio::task::yield_now().await;
                    }
                    // Some Winsock providers do not supply WSARecvMsg.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        log::warn!("IPv6 packet info unavailable: {e}");
                        self.enabled = false;
                    }
                    result => return result,
                }
            }
            let (n, peer) = self.udp.recv_from(buf).await?;
            Ok((n, peer, None))
        }

        fn recv_msg(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr, Option<Source>)> {
            let mut peer = SockAddr::from(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)));
            let mut iov = [IoSliceMut::new(buf)];
            let mut control = Control([0; SPACE]);
            let mut hdr = MsgHdrInit::new()
                .with_addr(&mut peer)
                .with_buffers(&mut iov)
                .with_control(&mut control.0);
            let n = self.raw.recvmsg_initialized(&mut hdr, 0)?;
            let peer = hdr
                .get_addr()
                .and_then(SockAddr::as_socket)
                .ok_or(io::ErrorKind::InvalidData)?;
            // Dual-stack sockets can also receive IPv4 datagrams.
            if !matches!(peer, SocketAddr::V6(a) if a.ip().to_ipv4_mapped().is_none()) {
                return Ok((n, peer, None));
            }
            Ok((n, peer, control.source()))
        }

        pub(super) async fn send(
            &self,
            bytes: &[u8],
            peer: SocketAddr,
            source: Option<&Source>,
        ) -> io::Result<()> {
            let Some(source) = source else {
                self.udp.send_to(bytes, peer).await?;
                return Ok(());
            };
            let addr = SockAddr::from(peer);
            let control = Control::new(source);
            let result = self
                .udp
                .async_io(Interest::WRITABLE, || {
                    let iov = [IoSlice::new(bytes)];
                    let hdr = MsgHdr::new()
                        .with_addr(&addr)
                        .with_buffers(&iov)
                        .with_control(&control.0);
                    self.raw.sendmsg(&hdr, 0)
                })
                .await;
            // A source address can disappear while the request is in flight.
            // Linux rejects that packet with EINVAL. Do not reset the listener
            // or retry from a different address.
            match result {
                Ok(_) => Ok(()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::InvalidInput
                            | io::ErrorKind::AddrNotAvailable
                            | io::ErrorKind::NetworkUnreachable
                            | io::ErrorKind::HostUnreachable
                    ) =>
                {
                    log::debug!("Cannot send IPv6 UDP reply to {peer}: {e}");
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;
    use hbb_common::{
        protobuf::Message,
        rendezvous_proto::RegisterPeerResponse,
        tokio::{self, net::UdpSocket, time::timeout},
        tokio_util::{codec::BytesCodec, udp::UdpFramed},
    };
    use socket2_plus::{Domain, Socket, Type};
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        time::Duration,
    };

    async fn exchange(
        receiver: &mut UdpListener<'_>,
        local: IpAddr,
        target: SocketAddr,
        info: bool,
    ) -> (UdpSocket, UdpEndpoint) {
        let client = UdpSocket::bind((local, 0)).await.unwrap();
        client.connect(target).await.unwrap();
        client.send(b"request").await.unwrap();
        let (data, mut reply) = receiver.recv().await.unwrap();
        assert_eq!(data, b"request");
        assert_eq!(reply.endpoint.source.is_some(), info);
        let mut message = RendezvousMessage::new();
        // A single request can trigger two replies. Make the second shorter
        // to catch any bytes left over from the first one.
        for request_pk in [true, false] {
            message.set_register_peer_response(RegisterPeerResponse {
                request_pk,
                ..Default::default()
            });
            reply.send(&message).await.unwrap();
            assert_eq!(data, b"request");
            let mut buf = [0; 64];
            let (n, src) = client.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, target);
            assert_eq!(&buf[..n], message.write_to_bytes().unwrap());
        }
        (client, reply.endpoint)
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn closed_udp_peer_does_not_interrupt_other_registrations() {
        let mut socket = FramedSocket::new("[::]:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let mut listener = UdpListener::new(&mut socket);
        let target = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        timeout(Duration::from_secs(3), async {
            let (client, endpoint) = exchange(&mut listener, target.ip(), target, true).await;
            drop(client);
            let mut msg = RendezvousMessage::new();
            msg.set_request_relay(Default::default());
            listener.send_to(&msg, endpoint).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            exchange(&mut listener, target.ip(), target, true).await;
        })
        .await
        .unwrap();
    }

    #[test]
    fn reply_uses_only_the_available_space() {
        use std::borrow::Cow;
        let mut msg = RendezvousMessage::new();
        msg.set_register_peer_response(RegisterPeerResponse {
            request_pk: true,
            ..Default::default()
        });
        let expected = msg.write_to_bytes().unwrap();
        let mut scratch = [0xa5; 32];
        for len in [0, expected.len() - 1, expected.len(), scratch.len()] {
            let bytes = Reply::encode(&msg, &mut scratch[..len]).unwrap();
            assert_eq!(bytes.as_ref(), expected);
            assert_eq!(matches!(bytes, Cow::Borrowed(_)), len >= expected.len());
        }
    }

    #[tokio::test]
    async fn wildcard_does_not_carry_packet_info_across_peers() {
        let udp = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        udp.set_only_v6(false).unwrap();
        udp.set_nonblocking(true).unwrap();
        udp.bind(&"[::]:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        let udp = UdpSocket::from_std(udp.into()).unwrap();
        let framed = UdpFramed::new(udp, BytesCodec::new());
        let reserved = framed.read_buffer().as_ptr();
        let mut socket = FramedSocket::Direct(framed);
        let port = socket.local_addr().unwrap().port();
        let mut receiver = UdpListener::new(&mut socket);
        assert_eq!(receiver.buf.as_ptr(), reserved);
        assert_eq!(receiver.buf.len(), 64 * 1024);
        timeout(Duration::from_secs(3), async {
            let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
            let v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
            for ip in [v6, v4, v6] {
                exchange(&mut receiver, ip, SocketAddr::new(ip, port), ip.is_ipv6()).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn explicit_binds_keep_the_framed_socket_path() {
        for bind in ["[::1]:0", "127.0.0.1:0"] {
            let mut socket = FramedSocket::new(bind).await.unwrap();
            let addr = socket.local_addr().unwrap();
            let mut receiver = UdpListener::new(&mut socket);
            timeout(
                Duration::from_secs(3),
                exchange(&mut receiver, addr.ip(), addr, false),
            )
            .await
            .unwrap();
        }
    }

    // Use two different addresses on the same interface. A UDP client
    // connected to B will filter a reply from A even if the port matches.
    #[tokio::test]
    #[ignore = "set HBBS_TEST_IPV6_A and HBBS_TEST_IPV6_B to two local IPv6 addresses"]
    async fn replies_from_each_ipv6_destination() {
        let a: Ipv6Addr = std::env::var("HBBS_TEST_IPV6_A").unwrap().parse().unwrap();
        let b: Ipv6Addr = std::env::var("HBBS_TEST_IPV6_B").unwrap().parse().unwrap();
        assert_ne!(a, b);
        let mut socket = FramedSocket::new("[::]:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let mut listener = UdpListener::new(&mut socket);
        timeout(Duration::from_secs(3), async {
            let mut peers = Vec::new();
            for (local, target) in [(a, b), (b, a)] {
                let server = SocketAddr::from((target, port));
                let (client, endpoint) = exchange(&mut listener, local.into(), server, true).await;
                peers.push((client, endpoint, server));
            }
            // A later notification must use this peer's registration,
            // even after traffic to a different address on the same port.
            let mut msg = RendezvousMessage::new();
            msg.set_request_relay(Default::default());
            for (client, endpoint, server) in peers {
                listener.send_to(&msg, endpoint).await.unwrap();
                let mut buf = [0; 64];
                let (n, src) = client.recv_from(&mut buf).await.unwrap();
                assert_eq!(src, server);
                assert_eq!(&buf[..n], msg.write_to_bytes().unwrap());
            }
        })
        .await
        .unwrap();
    }
}
