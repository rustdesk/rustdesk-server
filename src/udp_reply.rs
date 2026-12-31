//! Keep the local destination with a datagram's direct replies only.
//! Messages forwarded to a different peer use normal source selection.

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

pub(crate) struct Reply<'a, 's> {
    peer: SocketAddr,
    socket: &'a mut Socket<'s>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    source: Option<pktinfo::Source>,
}

impl<'s> UdpListener<'s> {
    pub fn new(socket: &'s mut FramedSocket) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if matches!(socket.local_addr(), Some(SocketAddr::V6(a)) if a.ip().is_unspecified()) {
            if let FramedSocket::Direct(f) = socket {
                return Self {
                    socket: Socket::Wildcard(pktinfo::Wildcard::new(f.get_ref())),
                    buf: BytesMut::zeroed(65536),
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
                        peer: addr.into(),
                        socket: &mut self.socket,
                        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                        source: None,
                    },
                ))
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Socket::Wildcard(udp) => {
                let (n, peer, source) = udp.recv(&mut self.buf).await?;
                Ok((
                    &self.buf[..n],
                    Reply {
                        peer,
                        socket: &mut self.socket,
                        source,
                    },
                ))
            }
        }
    }

    pub async fn send_to(&mut self, msg: &RendezvousMessage, peer: SocketAddr) -> ResultType<()> {
        Reply {
            peer,
            socket: &mut self.socket,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            source: None,
        }
        .send(msg)
        .await
    }
}

impl Reply<'_, '_> {
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub async fn send(&mut self, msg: &RendezvousMessage) -> ResultType<()> {
        match self.socket {
            Socket::Framed(socket) => socket.send(msg, self.peer).await,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Socket::Wildcard(udp) => {
                use hbb_common::protobuf::Message;
                let bytes = msg.write_to_bytes()?;
                udp.send(&bytes, self.peer, self.source.as_ref()).await?;
                Ok(())
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod pktinfo {
    use hbb_common::{
        log,
        tokio::{io::Interest, net::UdpSocket},
    };
    use socket2_plus::{cmsg_space, MsgHdr, MsgHdrInit, PktInfoV6, SockAddr, SockRef};
    use std::{
        io::{self, IoSlice, IoSliceMut},
        net::{Ipv6Addr, SocketAddr},
    };

    // IPV6_PKTINFO uses the same in6_pktinfo for receive and send. Keep only
    // a single validated kernel control message, including its interface index.
    const SPACE: usize = cmsg_space(PktInfoV6::size());
    #[repr(align(8))]
    pub(super) struct Source([u8; SPACE]);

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
            if self.enabled {
                match self
                    .udp
                    .async_io(Interest::READABLE, || self.recv_msg(buf))
                    .await
                {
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
            let mut control = Source([0; SPACE]);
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
            let dst = match hdr.cmsg_hdr_vec().as_slice() {
                [cmsg] => cmsg.as_recvpktinfo_v6().map(|info| info.addr_dst),
                _ => None,
            };
            let valid = matches!(dst, Some(ip) if !ip.is_unspecified()
                && !ip.is_multicast() && ip.to_ipv4_mapped().is_none());
            Ok((n, peer, valid.then_some(control)))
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
            let result = self
                .udp
                .async_io(Interest::WRITABLE, || {
                    let iov = [IoSlice::new(bytes)];
                    let hdr = MsgHdr::new()
                        .with_addr(&addr)
                        .with_buffers(&iov)
                        .with_control(&source.0);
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
    ) {
        let client = UdpSocket::bind((local, 0)).await.unwrap();
        client.connect(target).await.unwrap();
        client.send(b"request").await.unwrap();
        let (data, mut reply) = receiver.recv().await.unwrap();
        assert_eq!(data, b"request");
        assert_eq!(reply.source.is_some(), info);
        let mut message = RendezvousMessage::new();
        message.set_register_peer_response(RegisterPeerResponse::default());
        // A RegisterPeer can also trigger a second reply (ConfigUpdate).
        for _ in 0..2 {
            reply.send(&message).await.unwrap();
            let mut buf = [0; 64];
            let (n, src) = client.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, target);
            assert_eq!(&buf[..n], message.write_to_bytes().unwrap());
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
        let mut socket = FramedSocket::Direct(UdpFramed::new(udp, BytesCodec::new()));
        let port = socket.local_addr().unwrap().port();
        let mut receiver = UdpListener::new(&mut socket);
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
            for (local, target) in [(a, b), (b, a)] {
                exchange(&mut listener, local.into(), (target, port).into(), true).await;
            }
        })
        .await
        .unwrap();
    }
}
