use crate::common::*;
use crate::key_exchange;
use crate::peer::*;
use crate::punch::{self, Ice, PunchRoutes, RateLimiter, TcpHosts};
use hbb_common::{
    allow_err, bail,
    bytes::{Bytes, BytesMut},
    bytes_codec::BytesCodec,
    config,
    futures::future::join_all,
    futures_util::{
        sink::SinkExt,
        stream::{SplitSink, StreamExt},
    },
    log,
    protobuf::{Message as _, MessageField},
    rendezvous_proto::{
        register_pk_response::Result::{TOO_FREQUENT, UUID_MISMATCH},
        *,
    },
    tcp::{Encrypt, FramedStream},
    timeout,
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, Mutex, OwnedMutexGuard},
        time::{interval, Duration},
    },
    tokio_util::codec::Framed,
    try_into_v4,
    udp::FramedSocket,
    AddrMangle, ResultType,
};
use ipnetwork::Ipv4Network;
use sodiumoxide::crypto::sign;
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::Arc,
    time::Instant,
};

#[derive(Clone, Debug)]
enum Data {
    Msg(Box<RendezvousMessage>, SocketAddr),
    RelayServers0(String),
    RelayServers(RelayServers),
}

const REG_TIMEOUT: i64 = 30_000;
// How long a new TCP connection may speak first before the key exchange is
// offered, see kx_offer_delay.
const KX_OFFER_DELAY_MIN: u64 = 500;
const KX_OFFER_DELAY_MAX: u64 = 3_000;
type TcpStreamSink = SplitSink<Framed<TcpStream, BytesCodec>, Bytes>;
type WsSink = SplitSink<tokio_tungstenite::WebSocketStream<TcpStream>, tungstenite::Message>;
enum Sink {
    // the key once the connection's key exchange is done
    TcpStream(TcpStreamSink, Option<Encrypt>),
    Ws(WsSink),
}
type SharedSink = Arc<Mutex<Sink>>;
type PendingWrite = (SharedSink, Option<OwnedMutexGuard<bool>>);
struct Controller {
    sink: Option<SharedSink>,
    // Set only when an actual request is forwarded, including legacy punches.
    peer_id: Option<String>,
}

type ControllerSinks = Arc<Mutex<HashMap<SocketAddr, Controller>>>;
// write timeout for a stashed sink, so a stalled controller cannot hold it
const SINK_SEND_TIMEOUT: u64 = 3_000;
type Sender = mpsc::UnboundedSender<Data>;
type Receiver = mpsc::UnboundedReceiver<Data>;
static ROTATION_RELAY_SERVER: AtomicUsize = AtomicUsize::new(0);
type RelayServers = Vec<String>;
const CHECK_RELAY_TIMEOUT: u64 = 3_000;
static SECURE_TCP: AtomicBool = AtomicBool::new(true);
static IPV6_PUNCH: AtomicBool = AtomicBool::new(true);
static WEBRTC: AtomicBool = AtomicBool::new(true);
static UDP_PUNCH: AtomicBool = AtomicBool::new(true);
// AddrMangle of an IPv6 socket address: 16 bytes address, 2 bytes port
const MANGLED_V6_LEN: usize = 18;
const MAX_RELAY_UUID_LEN: usize = 128;

// The peer sends this uuid to whatever relay_server names, so keep control bytes out of it.
fn validate_relay_uuid(value: &str) -> Result<(), &'static str> {
    if value.is_empty()
        || value.len() > MAX_RELAY_UUID_LEN
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Invalid relay UUID");
    }
    Ok(())
}

// A peer acknowledging a RequestRelay leaves both fields empty.
fn validate_relay_response(uuid: &str, relay_server: &str) -> Result<(), &'static str> {
    if uuid.is_empty() && relay_server.is_empty() {
        return Ok(());
    }
    validate_relay_uuid(uuid)
}

fn relay_request_for_peer(request: RequestRelay, addr: SocketAddr) -> RequestRelay {
    RequestRelay {
        socket_addr: AddrMangle::encode(addr).into(),
        token: Default::default(),
        // The peer expects permission overrides and audit context to come from the server.
        control_permissions: MessageField::none(),
        controlled_context: MessageField::none(),
        ..request
    }
}

// An online query for about 5000 ids is the largest message a client sends here.
const DEFAULT_MAX_MESSAGE_KB: usize = 64;
// A knob that can be turned to unbounded is not a bound.
const MAX_MESSAGE_KB_CAP: usize = 64 << 10;
// tungstenite's default, so raising MAX_MESSAGE_KB does not widen a frame past it.
const WS_DEFAULT_MAX_FRAME_SIZE: usize = 16 << 20;
// Every connection pays its read buffer up front, and tungstenite's default is 128 KiB.
const WS_BUFFER_SIZE: usize = 8 << 10;
static MAX_MESSAGE: Lazy<usize> =
    Lazy::new(|| max_message_kb(&get_arg("MAX_MESSAGE_KB")) << 10);

fn max_message_kb(arg: &str) -> usize {
    match arg.parse::<usize>() {
        Ok(kb) if kb > 0 => kb.min(MAX_MESSAGE_KB_CAP),
        _ => DEFAULT_MAX_MESSAGE_KB,
    }
}

// Store punch hole requests
use once_cell::sync::Lazy;
use tokio::sync::Mutex as TokioMutex; // differentiate if needed
#[derive(Clone)]
struct PunchReqEntry { tm: Instant, from_ip: String, to_ip: String, to_id: String }
static PUNCH_REQS: Lazy<TokioMutex<VecDeque<PunchReqEntry>>> = Lazy::new(|| TokioMutex::new(VecDeque::new()));
const PUNCH_REQ_DEDUPE_SEC: u64 = 60;
static PUNCH_REQ_MAX: Lazy<usize> =
    Lazy::new(|| get_arg("MAX_PUNCH_REQUESTS").parse().unwrap_or(100_000));

async fn record_punch_req(from_ip: String, to_ip: String, to_id: String) {
    let max = *PUNCH_REQ_MAX;
    if max == 0 { return; }
    let mut lock = PUNCH_REQS.lock().await;
    let mut dup = false;
    for e in lock.iter().rev().take(30) { // only check recent tail subset for speed
        if e.from_ip == from_ip && e.to_id == to_id {
            if e.tm.elapsed().as_secs() < PUNCH_REQ_DEDUPE_SEC { dup = true; }
            break;
        }
    }
    if !dup {
        if lock.len() >= max { lock.pop_front(); }
        lock.push_back(PunchReqEntry { tm: Instant::now(), from_ip, to_ip, to_id });
    }
}

#[derive(Clone)]
struct Inner {
    serial: i32,
    version: String,
    software_url: String,
    mask: Option<Ipv4Network>,
    local_ip: String,
    sk: Option<sign::SecretKey>,
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    WebSocket,
    Plain,
    Secure,
}

// IceCandidate frames a TCP connection carried
#[derive(Default)]
struct IceCount {
    frames: u32,
    misses: u32,
}

#[derive(Clone)]
pub struct RendezvousServer {
    tcp_punch: ControllerSinks,
    routes: Arc<PunchRoutes>,
    test_nat: Arc<RateLimiter>,
    ipv6_limits: Arc<punch::V6Limits>,
    tcp_hosts: Arc<TcpHosts>,
    pm: PeerMap,
    tx: Sender,
    relay_servers: Arc<RelayServers>,
    relay_servers0: Arc<RelayServers>,
    rendezvous_servers: Arc<Vec<String>>,
    inner: Arc<Inner>,
}

enum LoopFailure {
    UdpSocket,
    Listener3,
    Listener2,
    Listener,
    ConsoleListener,
}

impl RendezvousServer {
    pub fn start(port: i32, serial: i32, key: &str, rmem: usize) -> ResultType<()> {
        Self::start_with_bind(None, port, serial, key, rmem)
    }

    #[tokio::main(flavor = "multi_thread")]
    pub async fn start_with_bind(
        bind_addr: Option<IpAddr>,
        port: i32,
        serial: i32,
        key: &str,
        rmem: usize,
    ) -> ResultType<()> {
        let (key, sk) = Self::get_server_sk(key)?;
        let nat_port = port - 1;
        let ws_port = port + 2;
        let pm = PeerMap::new().await?;
        log::info!("serial={}", serial);
        let rendezvous_servers = get_servers(&get_arg("rendezvous-servers"), "rendezvous-servers");
        let mut socket = create_udp_listener(bind_addr, port, rmem).await?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Data>();
        let software_url = get_arg("software-url");
        let version = hbb_common::get_version_from_url(&software_url);
        if !version.is_empty() {
            log::info!("software_url: {}, version: {}", software_url, version);
        }
        let mask = get_arg("mask").parse().ok();
        let local_ip = if mask.is_none() {
            "".to_owned()
        } else {
            get_arg_or(
                "local-ip",
                local_ip_address::local_ip()
                    .map(|x| x.to_string())
                    .unwrap_or_default(),
            )
        };
        let mut rs = Self {
            tcp_punch: Arc::new(Mutex::new(HashMap::new())),
            routes: Default::default(),
            test_nat: Arc::new(RateLimiter::test_nat(
                get_arg("UDP_TEST_NAT_LIMIT")
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .unwrap_or(punch::TEST_NAT_GLOBAL_RATE),
            )),
            ipv6_limits: Default::default(),
            tcp_hosts: Default::default(),
            pm,
            tx: tx.clone(),
            relay_servers: Default::default(),
            relay_servers0: Default::default(),
            rendezvous_servers: Arc::new(rendezvous_servers),
            inner: Arc::new(Inner {
                serial,
                version,
                software_url,
                sk,
                mask,
                local_ip,
            }),
        };
        log::info!("mask: {:?}", rs.inner.mask);
        log::info!("local-ip: {:?}", rs.inner.local_ip);
        std::env::set_var("PORT_FOR_API", port.to_string());
        rs.parse_relay_servers(&get_arg("relay-servers"));
        let mut listener = create_tcp_listener(bind_addr, port).await?;
        let mut listener2 = create_tcp_listener(bind_addr, nat_port).await?;
        let mut listener3 = create_tcp_listener(bind_addr, ws_port).await?;
        let mut listener_console = listen_console(bind_addr, nat_port as _).await?;
        log::info!("Listening on tcp/udp {}", listener.local_addr()?);
        log::info!(
            "Listening on tcp {}, extra port for NAT test",
            listener2.local_addr()?
        );
        log::info!("Listening on websocket {}", listener3.local_addr()?);
        log::info!("MAX_MESSAGE_KB={}", *MAX_MESSAGE >> 10);
        let test_addr = get_arg("TEST_HBBS");
        let relay_only = get_arg("ALWAYS_USE_RELAY").eq_ignore_ascii_case("Y");
        rs.routes.set_relay_only(relay_only);
        log::info!("ALWAYS_USE_RELAY={}", if relay_only { "Y" } else { "N" });
        load_switch("SECURE_TCP", &SECURE_TCP);
        if SECURE_TCP.load(Ordering::SeqCst) && rs.inner.sk.is_none() {
            log::warn!(
                "SECURE_TCP has no effect: the key is not a private key, nothing to sign with"
            );
        }
        load_switch("IPV6_PUNCH", &IPV6_PUNCH);
        load_switch("WEBRTC", &WEBRTC);
        load_switch("UDP_PUNCH", &UDP_PUNCH);
        if test_addr.to_lowercase() != "no" {
            let test_addr = if test_addr.is_empty() {
                listener.local_addr()?
            } else {
                test_addr.parse()?
            };
            tokio::spawn(async move {
                if let Err(err) = test_hbbs(test_addr).await {
                    if test_addr.is_ipv6() && test_addr.ip().is_unspecified() {
                        let mut test_addr = test_addr;
                        test_addr.set_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                        if let Err(err) = test_hbbs(test_addr).await {
                            log::error!("Failed to run hbbs test with {test_addr}: {err}");
                            std::process::exit(1);
                        }
                    } else {
                        log::error!("Failed to run hbbs test with {test_addr}: {err}");
                        std::process::exit(1);
                    }
                }
            });
        };
        let main_task = async move {
            loop {
                log::info!("Start");
                match rs
                    .io_loop(
                        &mut rx,
                        &mut listener,
                        &mut listener2,
                        &mut listener3,
                        &mut listener_console,
                        &mut socket,
                        &key,
                    )
                    .await
                {
                    LoopFailure::UdpSocket => {
                        drop(socket);
                        socket = create_udp_listener(bind_addr, port, rmem).await?;
                    }
                    LoopFailure::Listener => {
                        drop(listener);
                        listener = create_tcp_listener(bind_addr, port).await?;
                    }
                    LoopFailure::Listener2 => {
                        drop(listener2);
                        listener2 = create_tcp_listener(bind_addr, nat_port).await?;
                    }
                    LoopFailure::ConsoleListener => {
                        drop(listener_console.take());
                        listener_console = listen_console(bind_addr, nat_port as _).await?;
                    }
                    LoopFailure::Listener3 => {
                        drop(listener3);
                        listener3 = create_tcp_listener(bind_addr, ws_port).await?;
                    }
                }
            }
        };
        let listen_signal = listen_signal();
        tokio::select!(
            res = main_task => res,
            res = listen_signal => res,
        )
    }

    async fn io_loop(
        &mut self,
        rx: &mut Receiver,
        listener: &mut TcpListener,
        listener2: &mut TcpListener,
        listener3: &mut TcpListener,
        listener_console: &mut Option<TcpListener>,
        socket: &mut FramedSocket,
        key: &str,
    ) -> LoopFailure {
        let mut timer_check_relay = interval(Duration::from_millis(CHECK_RELAY_TIMEOUT));
        loop {
            tokio::select! {
                _ = timer_check_relay.tick() => {
                    if self.relay_servers0.len() > 1 {
                        let rs = self.relay_servers0.clone();
                        let tx = self.tx.clone();
                        tokio::spawn(async move {
                            check_relay_servers(rs, tx).await;
                        });
                    }
                }
                Some(data) = rx.recv() => {
                    match data {
                        Data::Msg(msg, addr) => { allow_err!(socket.send(msg.as_ref(), addr).await); }
                        Data::RelayServers0(rs) => { self.parse_relay_servers(&rs); }
                        Data::RelayServers(rs) => { self.relay_servers = Arc::new(rs); }
                    }
                }
                res = socket.next() => {
                    match res {
                        Some(Ok((bytes, addr))) => {
                            if let Err(err) = self.handle_udp(&bytes, addr.into(), socket, key).await {
                                log::error!("udp failure: {}", err);
                                return LoopFailure::UdpSocket;
                            }
                        }
                        Some(Err(err)) => {
                            log::error!("udp failure: {}", err);
                            return LoopFailure::UdpSocket;
                        }
                        None => {
                            // unreachable!() ?
                        }
                    }
                }
                res = listener2.accept() => {
                    match res {
                        Ok((stream, addr))  => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener2(stream, addr).await;
                        }
                        Err(err) => {
                           log::error!("listener2.accept failed: {}", err);
                           return LoopFailure::Listener2;
                        }
                    }
                }
                res = accept_or_pending(listener_console.as_ref()) => {
                    match res {
                        Ok((stream, addr))  => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener2(stream, addr).await;
                        }
                        Err(err) => {
                           log::error!("console listener.accept failed: {}", err);
                           return LoopFailure::ConsoleListener;
                        }
                    }
                }
                res = listener3.accept() => {
                    match res {
                        Ok((stream, addr))  => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener(stream, addr, key, true).await;
                        }
                        Err(err) => {
                           log::error!("listener3.accept failed: {}", err);
                           return LoopFailure::Listener3;
                        }
                    }
                }
                res = listener.accept() => {
                    match res {
                        Ok((stream, addr)) => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener(stream, addr, key, false).await;
                        }
                       Err(err) => {
                           log::error!("listener.accept failed: {}", err);
                           return LoopFailure::Listener;
                       }
                    }
                }
            }
        }
    }

    #[inline]
    async fn handle_udp(
        &mut self,
        bytes: &BytesMut,
        addr: SocketAddr,
        socket: &mut FramedSocket,
        key: &str,
    ) -> ResultType<()> {
        if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(bytes) {
            match msg_in.union {
                Some(rendezvous_message::Union::RegisterPeer(rp)) => {
                    // B registered
                    if !rp.id.is_empty() && rp.id.len() <= MAX_PEER_ID_LEN {
                        log::trace!("New peer registered: {:?} {:?}", &rp.id, &addr);
                        self.update_addr(rp.id, addr, socket).await?;
                        if self.inner.serial > rp.serial {
                            let mut msg_out = RendezvousMessage::new();
                            msg_out.set_configure_update(ConfigUpdate {
                                serial: self.inner.serial,
                                rendezvous_servers: (*self.rendezvous_servers).clone(),
                                ..Default::default()
                            });
                            socket.send(&msg_out, addr).await?;
                        }
                    }
                }
                Some(rendezvous_message::Union::RegisterPk(rk)) => {
                    if rk.uuid.is_empty() || rk.pk.is_empty() {
                        return Ok(());
                    }
                    let id = rk.id;
                    let ip = addr.ip().to_string();
                    if id.len() < 6 || id.len() > MAX_PEER_ID_LEN {
                        return send_rk_res(socket, addr, UUID_MISMATCH).await;
                    } else if !self.check_ip_blocker(&ip, &id).await {
                        return send_rk_res(socket, addr, TOO_FREQUENT).await;
                    }
                    let peer = self.pm.get_or(&id).await;
                    let (changed, ip_changed) = {
                        let peer = peer.read().await;
                        if peer.uuid.is_empty() {
                            (true, false)
                        } else {
                            if peer.uuid == rk.uuid {
                                if peer.info.ip != ip && peer.pk != rk.pk {
                                    log::warn!(
                                        "Peer {} ip/pk mismatch: {}/{:?} vs {}/{:?}",
                                        id,
                                        ip,
                                        rk.pk,
                                        peer.info.ip,
                                        peer.pk,
                                    );
                                    drop(peer);
                                    return send_rk_res(socket, addr, UUID_MISMATCH).await;
                                }
                            } else {
                                log::warn!(
                                    "Peer {} uuid mismatch: {:?} vs {:?}",
                                    id,
                                    rk.uuid,
                                    peer.uuid
                                );
                                drop(peer);
                                return send_rk_res(socket, addr, UUID_MISMATCH).await;
                            }
                            let ip_changed = peer.info.ip != ip;
                            (
                                peer.uuid != rk.uuid || peer.pk != rk.pk || ip_changed,
                                ip_changed,
                            )
                        }
                    };
                    let mut req_pk = peer.read().await.reg_pk;
                    if req_pk.1.elapsed().as_secs() > 6 {
                        req_pk.0 = 0;
                    } else if req_pk.0 > 2 {
                        return send_rk_res(socket, addr, TOO_FREQUENT).await;
                    }
                    req_pk.0 += 1;
                    req_pk.1 = Instant::now();
                    peer.write().await.reg_pk = req_pk;
                    if ip_changed {
                        let mut lock = IP_CHANGES.lock().await;
                        if let Some((tm, ips)) = lock.get_mut(&id) {
                            if tm.elapsed().as_secs() > IP_CHANGE_DUR {
                                *tm = Instant::now();
                                ips.clear();
                                ips.insert(ip.clone(), 1);
                            } else if let Some(v) = ips.get_mut(&ip) {
                                *v += 1;
                            } else {
                                ips.insert(ip.clone(), 1);
                            }
                        } else {
                            lock.insert(
                                id.clone(),
                                (Instant::now(), HashMap::from([(ip.clone(), 1)])),
                            );
                        }
                    }
                    if changed {
                        self.pm.update_pk(id, peer, addr, rk.uuid, rk.pk, ip).await;
                    }
                    let mut msg_out = RendezvousMessage::new();
                    msg_out.set_register_pk_response(RegisterPkResponse {
                        result: register_pk_response::Result::OK.into(),
                        ..Default::default()
                    });
                    socket.send(&msg_out, addr).await?
                }
                Some(rendezvous_message::Union::PunchHoleRequest(ph)) => {
                    // UDP PunchHoleRequest is intentionally unsupported.
                    // The supported client path sends PunchHoleRequest over TCP/WS.
                }
                Some(rendezvous_message::Union::PunchHoleSent(phs)) => {
                    // never answered over UDP, see handle_udp_hole_sent
                    if UDP_PUNCH.load(Ordering::SeqCst) {
                        self.handle_udp_hole_sent(phs, addr).await;
                    }
                }
                Some(rendezvous_message::Union::TestNatRequest(_)) => {
                    // the UDP NAT test of the controller (test_udp_uat): the observed port,
                    // nothing else, so the answer is not larger than needed, rate-limited
                    if UDP_PUNCH.load(Ordering::SeqCst)
                        && punch::replyable(addr)
                        && self
                            .test_nat
                            .allow(addr.ip(), self.tcp_hosts.contains(addr.ip()))
                    {
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_test_nat_response(TestNatResponse {
                            port: addr.port() as _,
                            ..Default::default()
                        });
                        try_send_udp(socket, &msg_out, addr);
                    }
                }
                Some(rendezvous_message::Union::LocalAddr(la)) => {
                    // UDP LocalAddr is intentionally unsupported to avoid UDP reflection/amplification
                }
                Some(rendezvous_message::Union::ConfigureUpdate(mut cu)) => {
                    if try_into_v4(addr).ip().is_loopback() && cu.serial > self.inner.serial {
                        let mut inner: Inner = (*self.inner).clone();
                        inner.serial = cu.serial;
                        self.inner = Arc::new(inner);
                        self.rendezvous_servers = Arc::new(
                            cu.rendezvous_servers
                                .drain(..)
                                .filter(|x| {
                                    !x.is_empty()
                                        && test_if_valid_server(x, "rendezvous-server").is_ok()
                                })
                                .collect(),
                        );
                        log::info!(
                            "configure updated: serial={} rendezvous-servers={:?}",
                            self.inner.serial,
                            self.rendezvous_servers
                        );
                    }
                }
                Some(rendezvous_message::Union::SoftwareUpdate(su)) => {
                    if !self.inner.version.is_empty() && su.url != self.inner.version {
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_software_update(SoftwareUpdate {
                            url: self.inner.software_url.clone(),
                            ..Default::default()
                        });
                        socket.send(&msg_out, addr).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    // A proxy can give a WebSocket the same address as a native connection.
    // Reserve the address until disconnect, even after its one-shot reply.
    async fn stash_sink(&self, addr: SocketAddr, sink: &mut Option<Sink>) -> bool {
        use std::collections::hash_map::Entry;
        let mut sinks = self.tcp_punch.lock().await;
        match (sinks.entry(try_into_v4(addr)), sink.as_ref()) {
            (Entry::Vacant(slot), Some(_)) => {
                slot.insert(Controller {
                    sink: sink.take().map(|s| Arc::new(Mutex::new(s))),
                    peer_id: None,
                });
                true
            }
            (Entry::Occupied(slot), None) => slot.get().sink.is_some(),
            _ => false,
        }
    }

    async fn bind_peer(&self, addr: SocketAddr, id: &str) -> bool {
        if id.is_empty() || id.len() > MAX_PEER_ID_LEN {
            return false;
        }
        let mut sinks = self.tcp_punch.lock().await;
        let Some(controller) = sinks.get_mut(&try_into_v4(addr)) else {
            return false;
        };
        controller.peer_id.get_or_insert_with(|| id.to_owned()) == id
    }

    #[inline]
    async fn handle_tcp(
        &mut self,
        bytes: &[u8],
        sink: &mut Option<Sink>,
        addr: SocketAddr,
        key: &str,
        transport: Transport,
        ice: &mut IceCount,
    ) -> bool {
        let ws = transport == Transport::WebSocket;
        let secure = transport == Transport::Secure;
        if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(bytes) {
            match msg_in.union {
                Some(rendezvous_message::Union::PunchHoleRequest(mut ph)) => {
                    if !secure {
                        ph.webrtc_sdp_offer.clear();
                    }
                    if !self.stash_sink(addr, sink).await {
                        return false;
                    }
                    allow_err!(self.handle_tcp_punch_hole_request(addr, ph, key, ws).await);
                    return true;
                }
                Some(rendezvous_message::Union::RequestRelay(rf)) => {
                    if let Err(err) = validate_relay_uuid(&rf.uuid) {
                        log::warn!(
                            "Drop RequestRelay from {addr}: {err} (length {})",
                            rf.uuid.len()
                        );
                        return false;
                    }
                    if !self.stash_sink(addr, sink).await {
                        return false;
                    }
                    if let Some(peer) = self.pm.get_in_memory(&rf.id).await {
                        if !self.bind_peer(addr, &rf.id).await {
                            return false;
                        }
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_request_relay(relay_request_for_peer(rf, addr));
                        let peer_addr = peer.read().await.socket_addr;
                        self.tx.send(Data::Msg(msg_out.into(), peer_addr)).ok();
                    }
                    return true;
                }
                Some(rendezvous_message::Union::RelayResponse(mut rr)) => {
                    if let Err(err) = validate_relay_response(&rr.uuid, &rr.relay_server) {
                        log::warn!(
                            "Drop RelayResponse from {addr}: {err} (length {})",
                            rr.uuid.len()
                        );
                        return false;
                    }
                    let addr_b = decode_or_unspecified(&rr.socket_addr);
                    rr.socket_addr = Default::default();
                    let grant = self.reply_grant(addr_b, rr.id(), addr, ws);
                    rr.socket_addr_v6 = if self.relay_forced(addr, addr_b) {
                        Default::default()
                    } else {
                        self.reply_v6(&rr.socket_addr_v6, addr, &grant)
                    };
                    if !rr.webrtc_sdp_answer.is_empty()
                        && (!secure || !self.answer_allowed(&rr.webrtc_sdp_answer, &grant))
                    {
                        if self.routes.keeps_sink(addr_b) {
                            return false;
                        }
                        rr.webrtc_sdp_answer.clear();
                    }
                    self.note_peer_version(rr.id(), &rr.version, addr, addr_b, ws)
                        .await;
                    let id = rr.id();
                    if !id.is_empty() {
                        let pk = self.get_pk(&rr.version, id.to_owned()).await;
                        rr.set_pk(pk);
                    }
                    let mut msg_out = RendezvousMessage::new();
                    if !rr.relay_server.is_empty() {
                        if self.is_lan(addr_b) {
                            // https://github.com/rustdesk/rustdesk-server/issues/24
                            rr.relay_server = self.inner.local_ip.clone();
                        } else if rr.relay_server == self.inner.local_ip {
                            rr.relay_server = self.get_relay_server(addr.ip(), addr_b.ip());
                        }
                    }
                    msg_out.set_relay_response(rr);
                    allow_err!(self.send_to_tcp_sync(msg_out, addr_b).await);
                }
                Some(rendezvous_message::Union::PunchHoleSent(phs)) => {
                    let ctl = decode_or_unspecified(&phs.socket_addr);
                    self.note_peer_version(&phs.id, &phs.version, addr, ctl, ws)
                        .await;
                    allow_err!(self.handle_hole_sent(phs, addr, None, transport).await);
                }
                Some(rendezvous_message::Union::LocalAddr(la)) => {
                    let ctl = decode_or_unspecified(&la.socket_addr);
                    self.note_peer_version(&la.id, &la.version, addr, ctl, ws)
                        .await;
                    allow_err!(self.handle_local_addr(la, addr, None, ws).await);
                }
                Some(rendezvous_message::Union::TestNatRequest(tar)) => {
                    let mut msg_out = RendezvousMessage::new();
                    let mut res = TestNatResponse {
                        port: addr.port() as _,
                        ..Default::default()
                    };
                    if self.inner.serial > tar.serial {
                        let mut cu = ConfigUpdate::new();
                        cu.serial = self.inner.serial;
                        cu.rendezvous_servers = (*self.rendezvous_servers).clone();
                        res.cu = MessageField::from_option(Some(cu));
                    }
                    msg_out.set_test_nat_response(res);
                    Self::send_to_sink(sink, msg_out).await;
                }
                Some(rendezvous_message::Union::IceCandidate(ice_candidate))
                    if secure && WEBRTC.load(Ordering::SeqCst) =>
                {
                    return self.handle_ice_candidate(ice_candidate, addr, ice).await;
                }
                Some(rendezvous_message::Union::RegisterPk(_)) => {
                    let res = register_pk_response::Result::NOT_SUPPORT;
                    let mut msg_out = RendezvousMessage::new();
                    msg_out.set_register_pk_response(RegisterPkResponse {
                        result: res.into(),
                        ..Default::default()
                    });
                    Self::send_to_sink(sink, msg_out).await;
                }
                _ => {}
            }
        }
        false
    }

    #[inline]
    async fn update_addr(
        &mut self,
        id: String,
        socket_addr: SocketAddr,
        socket: &mut FramedSocket,
    ) -> ResultType<()> {
        let (request_pk, ip_change) = if let Some(old) = self.pm.get_in_memory(&id).await {
            let mut old = old.write().await;
            let ip = socket_addr.ip();
            let ip_change = if old.socket_addr.port() != 0 {
                ip != old.socket_addr.ip()
            } else {
                ip.to_string() != old.info.ip
            } && !ip.is_loopback();
            let request_pk = old.pk.is_empty() || ip_change;
            if !request_pk {
                old.socket_addr = socket_addr;
                old.last_reg_time = Instant::now();
            }
            let ip_change = if ip_change && old.reg_pk.0 <= 2 {
                Some(if old.socket_addr.port() == 0 {
                    old.info.ip.clone()
                } else {
                    old.socket_addr.to_string()
                })
            } else {
                None
            };
            (request_pk, ip_change)
        } else {
            (true, None)
        };
        if let Some(old) = ip_change {
            log::info!("IP change of {} from {} to {}", id, old, socket_addr);
        }
        let mut msg_out = RendezvousMessage::new();
        msg_out.set_register_peer_response(RegisterPeerResponse {
            request_pk,
            ..Default::default()
        });
        socket.send(&msg_out, socket_addr).await
    }

    #[inline]
    async fn handle_hole_sent<'a>(
        &mut self,
        phs: PunchHoleSent,
        addr: SocketAddr,
        socket: Option<&'a mut FramedSocket>,
        transport: Transport,
    ) -> ResultType<()> {
        let ws = transport == Transport::WebSocket;
        let secure = transport == Transport::Secure;
        // punch hole sent from B, tell A that B is ready to be connected
        let addr_a = decode_or_unspecified(&phs.socket_addr);
        log::debug!(
            "{} punch hole response to {:?} from {:?}",
            if socket.is_none() { "TCP" } else { "UDP" },
            &addr_a,
            &addr
        );
        let mut msg_out = RendezvousMessage::new();
        let grant = self.reply_grant(addr_a, &phs.id, addr, ws);
        let webrtc_sdp_answer = if secure && self.answer_allowed(&phs.webrtc_sdp_answer, &grant) {
            phs.webrtc_sdp_answer
        } else {
            // A rejected answer must not consume the controller's only reply.
            if !phs.webrtc_sdp_answer.is_empty() && self.routes.keeps_sink(addr_a) {
                return Ok(());
            }
            Default::default()
        };
        let mut p = PunchHoleResponse {
            socket_addr: AddrMangle::encode(addr).into(),
            socket_addr_v6: self.reply_v6(&phs.socket_addr_v6, addr, &grant),
            pk: self.get_pk(&phs.version, phs.id).await,
            relay_server: phs.relay_server.clone(),
            webrtc_sdp_answer,
            ..Default::default()
        };
        if let Ok(t) = phs.nat_type.enum_value() {
            p.set_nat_type(t);
        }
        msg_out.set_punch_hole_response(p);
        if let Some(socket) = socket {
            socket.send(&msg_out, addr_a).await?;
        } else {
            self.send_to_tcp(msg_out, addr_a).await;
        }
        Ok(())
    }

    // The controlled side's UDP PunchHoleSent (punch_udp_hole): sent from the socket
    // it punches with, so its source is the public address the controller must
    // punch. Accepted once, for an open UDP route of the controller named in
    // socket_addr and from the controlled peer's host, and answered only on the
    // controller's TCP connection. Nothing is ever sent back over UDP. From any
    // other host (forged, or a NAT pool or multi-WAN router) it counts as lost:
    // the controller's parallel TCP round or its retries go on as after a lost
    // datagram, and nobody can use up the route the peer's reply needs.
    async fn handle_udp_hole_sent(&mut self, phs: PunchHoleSent, addr: SocketAddr) {
        let Some(addr_a) = punch::decode_addr(&phs.socket_addr) else {
            return;
        };
        if phs.webrtc_sdp_answer.len() > punch::MAX_SDP_LEN && self.routes.keeps_sink(addr_a) {
            return;
        }
        if !self.routes.claim_udp(addr_a, &phs.id, addr) {
            log::debug!("Ignored UDP punch hole sent from {:?}", addr);
            return;
        }
        self.note_peer_version(&phs.id, &phs.version, addr, addr_a, false)
            .await;
        log::debug!(
            "UDP punch hole response to {:?} from {:?}, is_udp: true",
            &addr_a,
            &addr
        );
        let mut msg_out = RendezvousMessage::new();
        let grant = self.reply_grant(addr_a, &phs.id, addr, false);
        let webrtc_sdp_answer = if self.answer_allowed(&phs.webrtc_sdp_answer, &grant) {
            phs.webrtc_sdp_answer
        } else {
            Default::default()
        };
        let mut p = PunchHoleResponse {
            socket_addr: AddrMangle::encode(addr).into(),
            socket_addr_v6: self.reply_v6(&phs.socket_addr_v6, addr, &grant),
            pk: self.get_pk(&phs.version, phs.id).await,
            relay_server: phs.relay_server,
            is_udp: true,
            webrtc_sdp_answer,
            ..Default::default()
        };
        if let Ok(t) = phs.nat_type.enum_value() {
            p.set_nat_type(t);
        }
        msg_out.set_punch_hole_response(p);
        self.send_to_tcp(msg_out, addr_a).await;
    }

    #[inline]
    async fn handle_local_addr<'a>(
        &mut self,
        la: LocalAddr,
        addr: SocketAddr,
        socket: Option<&'a mut FramedSocket>,
        ws: bool,
    ) -> ResultType<()> {
        // relay local addrs of B to A
        let addr_a = decode_or_unspecified(&la.socket_addr);
        log::debug!(
            "{} local addrs response to {:?} from {:?}",
            if socket.is_none() { "TCP" } else { "UDP" },
            &addr_a,
            &addr
        );
        let mut msg_out = RendezvousMessage::new();
        let grant = self.reply_grant(addr_a, &la.id, addr, ws);
        let mut p = PunchHoleResponse {
            socket_addr: la.local_addr.clone(),
            socket_addr_v6: self.reply_v6(&la.socket_addr_v6, addr, &grant),
            pk: self.get_pk(&la.version, la.id).await,
            relay_server: la.relay_server,
            ..Default::default()
        };
        p.set_is_local(true);
        msg_out.set_punch_hole_response(p);
        if let Some(socket) = socket {
            socket.send(&msg_out, addr_a).await?;
        } else {
            self.send_to_tcp(msg_out, addr_a).await;
        }
        Ok(())
    }

    #[inline]
    async fn handle_punch_hole_request(
        &mut self,
        addr: SocketAddr,
        ph: PunchHoleRequest,
        key: &str,
        ws: bool,
    ) -> ResultType<(RendezvousMessage, Option<SocketAddr>)> {
        let mut ph = ph;
        if !key.is_empty() && ph.licence_key != key {
            log::warn!("Authentication failed from {} for peer {} - invalid key", addr, ph.id);
            let mut msg_out = RendezvousMessage::new();
            msg_out.set_punch_hole_response(PunchHoleResponse {
                failure: punch_hole_response::Failure::LICENSE_MISMATCH.into(),
                ..Default::default()
            });
            return Ok((msg_out, None));
        }
        let id = ph.id;
        // punch hole request from A, relay to B,
        // check if in same intranet first,
        // fetch local addrs if in same intranet.
        // because punch hole won't work if in the same intranet,
        // all routers will drop such self-connections.
        if let Some(peer) = self.pm.get(&id).await {
            let (elapsed, peer_addr, peer_legacy) = {
                let r = peer.read().await;
                (
                    r.last_reg_time.elapsed().as_millis() as i64,
                    r.socket_addr,
                    r.legacy_punch,
                )
            };
            if elapsed >= REG_TIMEOUT {
                let mut msg_out = RendezvousMessage::new();
                msg_out.set_punch_hole_response(PunchHoleResponse {
                    failure: punch_hole_response::Failure::OFFLINE.into(),
                    ..Default::default()
                });
                return Ok((msg_out, None));
            }
            
            if !self.bind_peer(addr, &id).await {
                bail!("Invalid or changed punch target");
            }
            // record punch hole request (from addr -> peer id/peer_addr)
            record_punch_req(
                try_into_v4(addr).ip().to_string(),
                try_into_v4(peer_addr).ip().to_string(),
                id.clone(),
            )
            .await;

            let mut msg_out = RendezvousMessage::new();
            let peer_is_lan = self.is_lan(peer_addr);
            let is_lan = self.is_lan(addr);
            let mut relay_server = self.get_relay_server(addr.ip(), peer_addr.ip());
            let relay_forced = self.routes.relay_only() || (peer_is_lan ^ is_lan);
            if relay_forced {
                if peer_is_lan {
                    // https://github.com/rustdesk/rustdesk-server/issues/24
                    relay_server = self.inner.local_ip.clone()
                }
                ph.nat_type = NatType::SYMMETRIC.into(); // will force relay
            }
            let same_intranet: bool = !ws
                && (peer_is_lan && is_lan || {
                    match (peer_addr, addr) {
                        (SocketAddr::V4(a), SocketAddr::V4(b)) => a.ip() == b.ip(),
                        (SocketAddr::V6(a), SocketAddr::V6(b)) => a.ip() == b.ip(),
                        _ => false,
                    }
                });
            let socket_addr = AddrMangle::encode(addr).into();
            // IPv6 and WebRTC would bypass a forced relay; WebSocket clients keep the old behavior
            let p2p = !ws && !relay_forced;
            // UDP and IPv6 would also bypass a relay the controller asked for itself;
            // WebRTC then stays relayed by its own ICE policy
            // 1.4.x controllers wait up to 20 s for a failing UDP or IPv6 attempt
            // before they relay (punch_udp), and 1.4.1 has no TCP round besides,
            // so UDP and IPv6 start with 1.5.0; older ones get the old behavior.
            // A 1.4.x controlled side would punch UDP instead of TCP with a
            // protocol 1.5.0 does not answer, so it gets the old behavior too
            // once it has replied with its version.
            let direct = p2p
                && !ph.force_relay
                && punch::version_at_least(&ph.version, (1, 5, 0))
                && !peer_legacy;
            let mut socket_addr_v6 = Bytes::new();
            if direct {
                socket_addr_v6 = forward_v6(&ph.socket_addr_v6);
                // the peer punches whatever address it gets: limit per controller
                // and per target
                let target = punch::decode_addr(&socket_addr_v6).map(|a| a.ip());
                if let Some(target) = target {
                    if !self.ipv6_limits.forward(addr.ip(), target) {
                        log::debug!("Too many IPv6 punch requests from {:?}", addr);
                        socket_addr_v6 = Bytes::new();
                    }
                }
            }
            let mut session_key = None;
            if p2p && WEBRTC.load(Ordering::SeqCst) && !ph.webrtc_sdp_offer.is_empty() {
                session_key = punch::offer_session_key(&ph.webrtc_sdp_offer);
                if session_key.is_none() {
                    log::debug!(
                        "Dropped unreadable WebRTC offer ({} bytes) from {:?}",
                        ph.webrtc_sdp_offer.len(),
                        addr
                    );
                }
            }
            // FetchLocalAddr has no udp_port
            let udp = direct
                && UDP_PUNCH.load(Ordering::SeqCst)
                && (1..=u16::MAX as i32).contains(&ph.udp_port)
                && (!same_intranet || session_key.is_some());
            // the route also lets the peer's IPv6 address back to this controller
            let v6 = !socket_addr_v6.is_empty();
            let grant = if udp || v6 || session_key.is_some() {
                let peer_ip = try_into_v4(peer_addr).ip();
                let want = punch::Want { udp, v6 };
                self.routes.open(addr, &id, peer_ip, want, session_key)
            } else {
                Default::default()
            };
            if !grant.v6 {
                socket_addr_v6 = Bytes::new();
            }
            // FetchLocalAddr cannot carry an offer; WebRTC works in a LAN anyway
            if same_intranet && !grant.webrtc {
                log::debug!(
                    "Fetch local addr {:?} {:?} request from {:?}",
                    id,
                    peer_addr,
                    addr
                );
                msg_out.set_fetch_local_addr(FetchLocalAddr {
                    socket_addr,
                    relay_server,
                    socket_addr_v6,
                    ..Default::default()
                });
            } else {
                log::debug!(
                    "Punch hole {:?} {:?} request from {:?}",
                    id,
                    peer_addr,
                    addr
                );
                let mut punch_hole = PunchHole {
                    socket_addr,
                    nat_type: ph.nat_type,
                    relay_server,
                    socket_addr_v6,
                    ..Default::default()
                };
                if grant.udp {
                    punch_hole.udp_port = ph.udp_port;
                }
                if grant.webrtc {
                    log::debug!(
                        "WebRTC offer ({} bytes) from {:?} to {:?}",
                        ph.webrtc_sdp_offer.len(),
                        addr,
                        id
                    );
                    punch_hole.webrtc_sdp_offer = ph.webrtc_sdp_offer;
                    punch_hole.force_relay = ph.force_relay;
                }
                msg_out.set_punch_hole(punch_hole);
            }
            Ok((msg_out, Some(peer_addr)))
        } else {
            let mut msg_out = RendezvousMessage::new();
            msg_out.set_punch_hole_response(PunchHoleResponse {
                failure: punch_hole_response::Failure::ID_NOT_EXIST.into(),
                ..Default::default()
            });
            Ok((msg_out, None))
        }
    }

    #[inline]
    async fn handle_online_request(
        &mut self,
        stream: &mut FramedStream,
        peers: Vec<String>,
    ) -> ResultType<()> {
        let mut states = BytesMut::zeroed((peers.len() + 7) / 8);
        for (i, peer_id) in peers.iter().enumerate() {
            if let Some(peer) = self.pm.get_in_memory(peer_id).await {
                let elapsed = peer.read().await.last_reg_time.elapsed().as_millis() as i64;
                // bytes index from left to right
                let states_idx = i / 8;
                let bit_idx = 7 - i % 8;
                if elapsed < REG_TIMEOUT {
                    states[states_idx] |= 0x01 << bit_idx;
                }
            }
        }

        let mut msg_out = RendezvousMessage::new();
        msg_out.set_online_response(OnlineResponse {
            states: states.into(),
            ..Default::default()
        });
        stream.send(&msg_out).await?;

        Ok(())
    }

    #[inline]
    async fn send_to_tcp(&mut self, msg: RendezvousMessage, addr: SocketAddr) {
        let sink = self.take_tcp_sink(addr, &msg).await;
        tokio::spawn(async move {
            Self::send_to_shared_sink(sink, msg).await;
        });
    }

    // A stashed sink serves one response. A WebRTC route keeps it for the ICE
    // candidates afterwards, but no further response: replies can be forged by
    // anyone and must not queue up behind a controller that stopped reading.
    async fn take_tcp_sink(
        &self,
        addr: SocketAddr,
        msg: &RendezvousMessage,
    ) -> Option<PendingWrite> {
        let addr = try_into_v4(addr);
        let mut tcp_punch = self.tcp_punch.lock().await;
        let slot = &mut tcp_punch.get_mut(&addr)?.sink;
        let sink = slot.as_ref()?;
        match self.routes.reserve_reply(addr) {
            punch::Reply::Reserved(queued) => Some((sink.clone(), Some(queued))),
            punch::Reply::Duplicate => None,
            punch::Reply::OneShot => {
                // A route may have disappeared while we fetched the peer key.
                // Never deliver its answer to a replacement plaintext sink.
                let has_answer = match &msg.union {
                    Some(rendezvous_message::Union::RelayResponse(r)) => {
                        !r.webrtc_sdp_answer.is_empty()
                    }
                    Some(rendezvous_message::Union::PunchHoleResponse(r)) => {
                        !r.webrtc_sdp_answer.is_empty()
                    }
                    _ => false,
                };
                if has_answer {
                    return None;
                }
                slot.take().map(|sink| (sink, None))
            }
        }
    }

    async fn send_to_shared_sink(write: Option<PendingWrite>, msg: RendezvousMessage) {
        if let Some((sink, queued)) = write {
            // the timeout covers waiting for the sink as well
            let send = async {
                let mut sink = sink.lock().await;
                Self::write_sink(&mut sink, msg, queued).await;
            };
            if timeout(SINK_SEND_TIMEOUT, send).await.is_err() {
                log::debug!("Timeout writing to a tcp connection");
            }
        }
    }

    #[inline]
    async fn send_to_sink(sink: &mut Option<Sink>, msg: RendezvousMessage) {
        if let Some(sink) = sink.as_mut() {
            Self::write_sink(sink, msg, None).await;
        }
    }

    async fn write_sink(
        sink: &mut Sink,
        msg: RendezvousMessage,
        queued: Option<OwnedMutexGuard<bool>>,
    ) {
        if let Ok(bytes) = msg.write_to_bytes() {
            match sink {
                Sink::TcpStream(s, enc) => {
                    // Wait for room before encrypting, and queue the frame right
                    // after: a write cancelled in between (SINK_SEND_TIMEOUT)
                    // would use up a nonce without sending a frame, and the peer
                    // could decrypt nothing after it.
                    if let Err(err) = std::future::poll_fn(|cx| s.poll_ready_unpin(cx)).await {
                        log::debug!("tcp write failed: {}", err);
                        return;
                    }
                    let bytes = match enc.as_mut() {
                        Some(enc) => enc.enc(&bytes),
                        None => bytes,
                    };
                    if s.start_send_unpin(Bytes::from(bytes)).is_ok() {
                        if let Some(mut queued) = queued {
                            *queued = true;
                        }
                        allow_err!(std::future::poll_fn(|cx| s.poll_flush_unpin(cx)).await);
                    }
                }
                Sink::Ws(ws) => {
                    allow_err!(ws.send(tungstenite::Message::Binary(Bytes::from(bytes))).await);
                }
            }
        }
    }

    #[inline]
    async fn send_to_tcp_sync(
        &mut self,
        msg: RendezvousMessage,
        addr: SocketAddr,
    ) -> ResultType<()> {
        let sink = self.take_tcp_sink(addr, &msg).await;
        Self::send_to_shared_sink(sink, msg).await;
        Ok(())
    }

    // Remembers whether the controlled peer `id` runs a client older than 1.5.0,
    // from a reply to a waiting controller `ctl` that it sent from the host it
    // registered from. Not over WebSocket, whose address can come from a header.
    async fn note_peer_version(
        &self,
        id: &str,
        version: &str,
        sender: SocketAddr,
        ctl: SocketAddr,
        ws: bool,
    ) {
        if ws || id.is_empty() || version.is_empty() {
            return;
        }
        let matches_request = self.tcp_punch.lock().await.get(&try_into_v4(ctl))
            .is_some_and(|c| c.sink.is_some() && c.peer_id.as_deref() == Some(id));
        if !matches_request {
            return;
        }
        if let Some(peer) = self.pm.get_in_memory(id).await {
            let mut peer = peer.write().await;
            if punch::same_host(peer.socket_addr.ip(), sender.ip()) {
                peer.legacy_punch = !punch::version_at_least(version, (1, 5, 0));
            }
        }
    }

    // What a reply to controller connection `ctl` may carry back besides the
    // original fields (see PunchRoutes::reply_grant). Nothing over WebSocket,
    // whose address can come from a header.
    fn reply_grant(
        &self,
        ctl: SocketAddr,
        peer_id: &str,
        sender: SocketAddr,
        ws: bool,
    ) -> punch::Grant {
        if ws {
            return Default::default();
        }
        self.routes.reply_grant(ctl, peer_id, sender.ip())
    }

    // A WebRTC answer is passed on only for the controller's own route.
    fn answer_allowed(&self, answer: &str, grant: &punch::Grant) -> bool {
        !answer.is_empty()
            && answer.len() <= punch::MAX_SDP_LEN
            && WEBRTC.load(Ordering::SeqCst)
            && grant.webrtc
    }

    // The peer's IPv6 address goes back only where the controller's went to the
    // peer, so not past a forced relay or to a 1.4.x controller, and it counts
    // against the per-target limit: the controller punches it.
    fn reply_v6(&self, peer_v6: &Bytes, sender: SocketAddr, grant: &punch::Grant) -> Bytes {
        if !grant.v6 {
            return Bytes::new();
        }
        let v6 = forward_v6(peer_v6);
        match punch::decode_addr(&v6) {
            Some(target) if self.ipv6_limits.reply(sender.ip(), target.ip()) => v6,
            _ => Bytes::new(),
        }
    }

    // Trickle ICE. The controller sends its candidates on its punch connection, with
    // the target id; the controlled side sends them on a connection of its own, with
    // the controller's address from PunchHole. Both must match the route's session.
    async fn handle_ice_candidate(
        &mut self,
        ice: IceCandidate,
        addr: SocketAddr,
        count: &mut IceCount,
    ) -> bool {
        count.frames += 1;
        if count.frames > punch::MAX_ICE_FRAMES {
            log::debug!("Too many IceCandidate from {:?}", addr);
            return false;
        }
        let len = ice.candidate.len();
        let valid = len > 0
            && len <= punch::MAX_ICE_CANDIDATE_LEN
            && !ice.session_key.is_empty()
            && ice.session_key.len() <= punch::MAX_SESSION_KEY_LEN;
        let forward = |ice: IceCandidate| {
            let mut msg_out = RendezvousMessage::new();
            msg_out.set_ice_candidate(IceCandidate {
                session_key: ice.session_key,
                candidate: ice.candidate,
                ..Default::default()
            });
            msg_out
        };
        // over the route's budget: dropped quietly; only candidates without a
        // matching route count as misses, which close the connection
        let mut over_budget = false;
        if valid && ice.socket_addr.is_empty() {
            match self.routes.ice_to_peer(addr, &ice.id, &ice.session_key) {
                Ice::Forward => {
                    if let Some(peer) = self.pm.get_in_memory(&ice.id).await {
                        let peer_addr = peer.read().await.socket_addr;
                        self.tx.send(Data::Msg(forward(ice).into(), peer_addr)).ok();
                        return true;
                    }
                }
                Ice::OverBudget => over_budget = true,
                Ice::NoMatch => {}
            }
        } else if valid {
            if let Some(ctl) = punch::decode_addr(&ice.socket_addr) {
                let sinks = self.tcp_punch.lock().await;
                match self.routes.ice_to_controller(ctl, &ice.session_key) {
                    Ice::Forward => {
                        let sink = sinks.get(&try_into_v4(ctl)).and_then(|c| c.sink.clone());
                        drop(sinks);
                        if let Some(sink) = sink {
                            Self::send_to_shared_sink(Some((sink, None)), forward(ice)).await;
                            return true;
                        }
                    }
                    Ice::OverBudget => over_budget = true,
                    Ice::NoMatch => {}
                }
            }
        }
        if over_budget {
            log::debug!("IceCandidate over the route's budget from {:?}", addr);
            return true;
        }
        count.misses += 1;
        log::debug!("Dropped IceCandidate ({} bytes) from {:?}", len, addr);
        count.misses <= punch::MAX_ICE_MISSES
    }

    #[inline]
    async fn handle_tcp_punch_hole_request(
        &mut self,
        addr: SocketAddr,
        ph: PunchHoleRequest,
        key: &str,
        ws: bool,
    ) -> ResultType<()> {
        let (msg, to_addr) = self.handle_punch_hole_request(addr, ph, key, ws).await?;
        if let Some(addr) = to_addr {
            self.tx.send(Data::Msg(msg.into(), addr))?;
        } else {
            self.send_to_tcp_sync(msg, addr).await?;
        }
        Ok(())
    }

    #[inline]
    async fn handle_udp_punch_hole_request(
        &mut self,
        addr: SocketAddr,
        ph: PunchHoleRequest,
        key: &str,
    ) -> ResultType<()> {
        let (msg, to_addr) = self.handle_punch_hole_request(addr, ph, key, false).await?;
        self.tx.send(Data::Msg(
            msg.into(),
            match to_addr {
                Some(addr) => addr,
                None => addr,
            },
        ))?;
        Ok(())
    }

    async fn check_ip_blocker(&self, ip: &str, id: &str) -> bool {
        let mut lock = IP_BLOCKER.lock().await;
        let now = Instant::now();
        if let Some(old) = lock.get_mut(ip) {
            let counter = &mut old.0;
            if counter.1.elapsed().as_secs() > IP_BLOCK_DUR {
                counter.0 = 0;
            } else if counter.0 > 30 {
                return false;
            }
            counter.0 += 1;
            counter.1 = now;

            let counter = &mut old.1;
            let is_new = counter.0.get(id).is_none();
            if counter.1.elapsed().as_secs() > DAY_SECONDS {
                counter.0.clear();
            } else if counter.0.len() > 300 {
                return !is_new;
            }
            if is_new {
                counter.0.insert(id.to_owned());
            }
            counter.1 = now;
        } else {
            lock.insert(ip.to_owned(), ((0, now), (Default::default(), now)));
        }
        true
    }

    fn parse_relay_servers(&mut self, relay_servers: &str) {
        let rs = get_servers(relay_servers, "relay-servers");
        self.relay_servers0 = Arc::new(rs);
        self.relay_servers = self.relay_servers0.clone();
    }

    fn get_relay_server(&self, _pa: IpAddr, _pb: IpAddr) -> String {
        if self.relay_servers.is_empty() {
            return "".to_owned();
        } else if self.relay_servers.len() == 1 {
            return self.relay_servers[0].clone();
        }
        let i = ROTATION_RELAY_SERVER.fetch_add(1, Ordering::SeqCst) % self.relay_servers.len();
        self.relay_servers[i].clone()
    }

    async fn check_cmd(&self, cmd: &str) -> String {
        use std::fmt::Write as _;

        let mut res = "".to_owned();
        let mut fds = cmd.trim().split(' ');
        match fds.next() {
            Some("h") => {
                res = format!(
                    "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
                    "relay-servers(rs) <separated by ,>",
                    "reload-geo(rg)",
                    "ip-blocker(ib) [<ip>|<number>] [-]",
                    "ip-changes(ic) [<id>|<number>] [-]",
                    "punch-requests(pr) [<number>] [-]",
                    "always-use-relay(aur)",
                    "test-geo(tg) <ip1> <ip2>"
                )
            }
            Some("relay-servers" | "rs") => {
                if let Some(rs) = fds.next() {
                    self.tx.send(Data::RelayServers0(rs.to_owned())).ok();
                } else {
                    for ip in self.relay_servers.iter() {
                        let _ = writeln!(res, "{ip}");
                    }
                }
            }
            Some("ip-blocker" | "ib") => {
                let mut lock = IP_BLOCKER.lock().await;
                lock.retain(|&_, (a, b)| {
                    a.1.elapsed().as_secs() <= IP_BLOCK_DUR
                        || b.1.elapsed().as_secs() <= DAY_SECONDS
                });
                res = format!("{}\n", lock.len());
                let ip = fds.next();
                let mut start = ip.map(|x| x.parse::<i32>().unwrap_or(-1)).unwrap_or(-1);
                if start < 0 {
                    if let Some(ip) = ip {
                        if let Some((a, b)) = lock.get(ip) {
                            let _ = writeln!(
                                res,
                                "{}/{}s {}/{}s",
                                a.0,
                                a.1.elapsed().as_secs(),
                                b.0.len(),
                                b.1.elapsed().as_secs()
                            );
                        }
                        if fds.next() == Some("-") {
                            lock.remove(ip);
                        }
                    } else {
                        start = 0;
                    }
                }
                if start >= 0 {
                    let mut it = lock.iter();
                    for i in 0..(start + 10) {
                        let x = it.next();
                        if x.is_none() {
                            break;
                        }
                        if i < start {
                            continue;
                        }
                        if let Some((ip, (a, b))) = x {
                            let _ = writeln!(
                                res,
                                "{}: {}/{}s {}/{}s",
                                ip,
                                a.0,
                                a.1.elapsed().as_secs(),
                                b.0.len(),
                                b.1.elapsed().as_secs()
                            );
                        }
                    }
                }
            }
            Some("ip-changes" | "ic") => {
                let mut lock = IP_CHANGES.lock().await;
                lock.retain(|&_, v| v.0.elapsed().as_secs() < IP_CHANGE_DUR_X2 && v.1.len() > 1);
                res = format!("{}\n", lock.len());
                let id = fds.next();
                let mut start = id.map(|x| x.parse::<i32>().unwrap_or(-1)).unwrap_or(-1);
                if !(0..=10_000_000).contains(&start) {
                    if let Some(id) = id {
                        if let Some((tm, ips)) = lock.get(id) {
                            let _ = writeln!(res, "{}s {:?}", tm.elapsed().as_secs(), ips);
                        }
                        if fds.next() == Some("-") {
                            lock.remove(id);
                        }
                    } else {
                        start = 0;
                    }
                }
                if start >= 0 {
                    let mut it = lock.iter();
                    for i in 0..(start + 10) {
                        let x = it.next();
                        if x.is_none() {
                            break;
                        }
                        if i < start {
                            continue;
                        }
                        if let Some((id, (tm, ips))) = x {
                            let _ = writeln!(res, "{}: {}s {:?}", id, tm.elapsed().as_secs(), ips,);
                        }
                    }
                }
            }
            Some("punch-requests" | "pr") => {
                use std::fmt::Write as _;
                let mut lock = PUNCH_REQS.lock().await;
                let arg = fds.next();
                if let Some("-") = arg { lock.clear(); }
                else {
                    let mut start = arg.and_then(|x| x.parse::<usize>().ok()).unwrap_or(0);
                    let mut page_size = fds.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(10);
                    if page_size == 0 { page_size = 10; }
                    for (_, e) in lock.iter().enumerate().skip(start).take(page_size) {
                        let age = e.tm.elapsed();
                        let event_system = std::time::SystemTime::now() - age;
                        let event_iso = chrono::DateTime::<chrono::Utc>::from(event_system)
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                        let _ = writeln!(res, "{} {} -> {}@{}", event_iso, e.from_ip, e.to_id, e.to_ip);
                    }
                }
            }
            Some("always-use-relay" | "aur") => {
                if let Some(rs) = fds.next() {
                    self.routes.set_relay_only(rs.eq_ignore_ascii_case("Y"));
                } else {
                    let _ = writeln!(
                        res,
                        "ALWAYS_USE_RELAY: {:?}",
                        self.routes.relay_only()
                    );
                }
            }
            Some("test-geo" | "tg") => {
                if let Some(rs) = fds.next() {
                    if let Ok(a) = rs.parse::<IpAddr>() {
                        if let Some(rs) = fds.next() {
                            if let Ok(b) = rs.parse::<IpAddr>() {
                                res = format!("{:?}", self.get_relay_server(a, b));
                            }
                        } else {
                            res = format!("{:?}", self.get_relay_server(a, a));
                        }
                    }
                }
            }
            _ => {}
        }
        res
    }

    /// Handles loopback console requests and external NAT or online-status queries.
    async fn handle_listener2(&self, stream: TcpStream, addr: SocketAddr) {
        let mut rs = self.clone();
        let ip = try_into_v4(addr).ip();
        if ip.is_loopback() {
            tokio::spawn(async move {
                let mut stream = stream;
                let mut buffer = [0; 1024];
                if let Ok(Ok(n)) = timeout(1000, stream.read(&mut buffer[..])).await {
                    if let Ok(data) = std::str::from_utf8(&buffer[..n]) {
                        let res = rs.check_cmd(data).await;
                        if let Err(err) = timeout(1000, stream.write_all(res.as_bytes()))
                            .await
                            .unwrap_or_else(|elapsed| Err(elapsed.into()))
                        {
                            log::warn!("Failed to send the console reply: {err}");
                        }
                    }
                }
            });
            return;
        }
        let mut stream = FramedStream::from(stream, addr);
        stream.codec_mut().set_max_packet_length(*MAX_MESSAGE);
        tokio::spawn(async move {
            let mut stream = stream;
            if let Some(Ok(bytes)) = stream.next_timeout(30_000).await {
                if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(&bytes) {
                    match msg_in.union {
                        Some(rendezvous_message::Union::TestNatRequest(_)) => {
                            let mut msg_out = RendezvousMessage::new();
                            msg_out.set_test_nat_response(TestNatResponse {
                                port: addr.port() as _,
                                ..Default::default()
                            });
                            stream.send(&msg_out).await.ok();
                        }
                        Some(rendezvous_message::Union::OnlineRequest(or)) => {
                            allow_err!(rs.handle_online_request(&mut stream, or.peers).await);
                        }
                        _ => {}
                    }
                }
            }
        });
    }

    async fn handle_listener(&self, stream: TcpStream, addr: SocketAddr, key: &str, ws: bool) {
        log::debug!("Tcp connection from {:?}, ws: {}", addr, ws);
        let mut rs = self.clone();
        let key = key.to_owned();
        // a controller's UDP NAT test runs while it is connected, so count the
        // host already on accept; WebSocket addresses can come from a header,
        // so only plain TCP counts
        let tcp_host = (!ws).then(|| self.tcp_hosts.enter(addr.ip()));
        tokio::spawn(async move {
            allow_err!(rs.handle_listener_inner(stream, addr, &key, ws).await);
            drop(tcp_host);
        });
    }

    /// Processes rendezvous messages on an accepted TCP or WebSocket connection.
    #[inline]
    async fn handle_listener_inner(
        &mut self,
        stream: TcpStream,
        mut addr: SocketAddr,
        key: &str,
        ws: bool,
    ) -> ResultType<()> {
        let mut sink;
        if ws {
            use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
            let callback = |req: &Request, response: Response| {
                let headers = req.headers();
                // X-Real-IP / X-Forwarded-For are trusted as-is so that the real
                // client IP is preserved when the WebSocket port runs behind a
                // reverse proxy (WSS). They are NOT validated: anyone who can reach
                // this port directly can spoof an arbitrary IP, bypassing IP-based
                // rate limiting / blocking and corrupting logged IPs. Do not expose
                // the WebSocket port directly to untrusted networks; only the
                // reverse proxy, which overwrites these headers, should be able to
                // connect to it.
                // https://github.com/rustdesk/rustdesk-server/issues/634
                let real_ip = headers
                    .get("X-Real-IP")
                    .or_else(|| headers.get("X-Forwarded-For"))
                    .and_then(|header_value| header_value.to_str().ok());
                if let Some(ip) = real_ip {
                    if let Ok(ip) = ip.parse() {
                        addr = SocketAddr::new(ip, addr.port());
                    }
                }
                Ok(response)
            };
            let ws_config = tungstenite::protocol::WebSocketConfig::default()
                .max_message_size(Some(*MAX_MESSAGE))
                .max_frame_size(Some((*MAX_MESSAGE).min(WS_DEFAULT_MAX_FRAME_SIZE)))
                .read_buffer_size(WS_BUFFER_SIZE)
                .write_buffer_size(WS_BUFFER_SIZE);
            let ws_stream = timeout(
                30_000,
                tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(ws_config)),
            )
            .await??;
            let (a, mut b) = ws_stream.split();
            sink = Some(Sink::Ws(a));
            let mut ice = IceCount::default();
            while let Ok(Some(Ok(msg))) = timeout(30_000, b.next()).await {
                if let tungstenite::Message::Binary(bytes) = msg {
                    if !self
                        .handle_tcp(&bytes, &mut sink, addr, key, Transport::WebSocket, &mut ice)
                        .await
                    {
                        break;
                    }
                }
            }
        } else {
            let offer_delay = kx_offer_delay(tcp_rtt(&stream));
            let mut codec = BytesCodec::new();
            codec.set_max_packet_length(*MAX_MESSAGE);
            let (a, mut b) = Framed::new(stream, codec).split();
            sink = Some(Sink::TcpStream(a, None));
            let mut first = None;
            let mut offer = None;
            if SECURE_TCP.load(Ordering::SeqCst) {
                if let Some(sk) = self.inner.sk.as_ref() {
                    // Clients that want the exchange wait for our offer. The others speak
                    // first and often close right after; an unread offer would turn that
                    // close into a reset, which can lose their message.
                    match timeout(offer_delay, b.next()).await {
                        Ok(Some(Ok(bytes))) => first = Some(bytes),
                        Ok(_) => return Ok(()),
                        Err(_) => match key_exchange::offer(sk) {
                            Ok((ex, o)) => {
                                let mut msg_out = RendezvousMessage::new();
                                msg_out.set_key_exchange(ex);
                                Self::send_to_sink(&mut sink, msg_out).await;
                                offer = Some(o);
                            }
                            Err(err) => log::error!("Failed to offer key exchange: {}", err),
                        },
                    }
                }
            }
            let mut dec: Option<Encrypt> = None;
            let mut ice = IceCount::default();
            loop {
                let mut bytes = match first.take() {
                    Some(bytes) => bytes,
                    None => match timeout(30_000, b.next()).await {
                        Ok(Some(Ok(bytes))) => bytes,
                        _ => break,
                    },
                };
                if let Some(dec) = dec.as_mut() {
                    if dec.dec(&mut bytes).is_err() {
                        log::debug!("Tcp connection from {:?} failed to decrypt", addr);
                        break;
                    }
                } else if let Some(offer) = offer.take() {
                    // only the first frame can answer our offer, anything else stays plaintext
                    if let Ok(RendezvousMessage {
                        union: Some(rendezvous_message::Union::KeyExchange(ex)),
                        ..
                    }) = RendezvousMessage::parse_from_bytes(&bytes)
                    {
                        match key_exchange::complete(&offer, &ex) {
                            Ok(enc) => {
                                if let Some(Sink::TcpStream(_, key)) = sink.as_mut() {
                                    *key = Some(enc.clone());
                                }
                                dec = Some(enc);
                                log::debug!(
                                    "Tcp connection from {:?} secured, version {}",
                                    addr,
                                    ex.version
                                );
                                continue;
                            }
                            Err(err) => {
                                log::debug!("Key exchange with {:?} failed: {}", addr, err);
                                break;
                            }
                        }
                    }
                }
                let transport = if dec.is_some() {
                    Transport::Secure
                } else {
                    Transport::Plain
                };
                if !self
                    .handle_tcp(&bytes, &mut sink, addr, key, transport, &mut ice)
                    .await
                {
                    break;
                }
            }
        }
        if sink.is_none() {
            let mut sinks = self.tcp_punch.lock().await;
            self.routes.remove(addr);
            sinks.remove(&try_into_v4(addr));
        }
        log::debug!("Tcp connection from {:?} closed", addr);
        Ok(())
    }

    #[inline]
    async fn get_pk(&mut self, version: &str, id: String) -> Bytes {
        if version.is_empty() || self.inner.sk.is_none() {
            Bytes::new()
        } else {
            match self.pm.get(&id).await {
                Some(peer) => {
                    let pk = peer.read().await.pk.clone();
                    sign::sign(
                        &IdPk {
                            id,
                            pk,
                            ..Default::default()
                        }
                        .write_to_bytes()
                        .unwrap_or_default(),
                        self.inner.sk.as_ref().unwrap(),
                    )
                    .into()
                }
                _ => Bytes::new(),
            }
        }
    }

    #[inline]
    fn get_server_sk(key: &str) -> ResultType<(String, Option<sign::SecretKey>)> {
        let mut out_sk = None;
        let mut key = key.to_owned();
        if let Ok(sk) = base64::decode(&key) {
            if sk.len() == sign::SECRETKEYBYTES {
                log::info!("The key is a crypto private key");
                key = base64::encode(&sk[(sign::SECRETKEYBYTES / 2)..]);
                let mut tmp = [0u8; sign::SECRETKEYBYTES];
                tmp[..].copy_from_slice(&sk);
                out_sk = Some(sign::SecretKey(tmp));
            }
        }

        if key.is_empty() || key == "-" || key == "_" {
            let (pk, sk) = crate::common::gen_sk(0)?;
            out_sk = sk;
            if !key.is_empty() {
                key = pk;
            }
        }

        if !key.is_empty() {
            log::info!("Key: {}", key);
        }
        Ok((key, out_sk))
    }

    // the same rule handle_punch_hole_request uses to force a relay
    fn relay_forced(&self, a: SocketAddr, b: SocketAddr) -> bool {
        self.routes.relay_only() || (self.is_lan(a) ^ self.is_lan(b))
    }

    #[inline]
    fn is_lan(&self, addr: SocketAddr) -> bool {
        if let Some(network) = &self.inner.mask {
            match addr {
                SocketAddr::V4(v4_socket_addr) => {
                    return network.contains(*v4_socket_addr.ip());
                }

                SocketAddr::V6(v6_socket_addr) => {
                    if let Some(v4_addr) = v6_socket_addr.ip().to_ipv4() {
                        return network.contains(v4_addr);
                    }
                }
            }
        }
        false
    }
}

// Sends a datagram without waiting. A failed send only drops it; returned as
// an error, it would end the loop and rebuild the socket, which a spoofed
// source the kernel refuses could then trigger at will.
fn try_send_udp(socket: &FramedSocket, msg: &RendezvousMessage, addr: SocketAddr) {
    if let (FramedSocket::Direct(framed), Ok(bytes)) = (socket, msg.write_to_bytes()) {
        if let Err(err) = framed.get_ref().try_send_to(&bytes, addr) {
            log::debug!("UDP reply to {:?} failed: {}", addr, err);
        }
    }
}

// The controlled side sends its plaintext reply at once and closes without
// reading. The offer must not reach it before a lost first segment of that
// reply is retransmitted (RTO: at least 200 ms, about three round trips after
// the handshake), or the close turns into a reset that discards the reply.
// Clients that want the exchange wait up to 18 s for it.
fn kx_offer_delay(rtt: Option<Duration>) -> u64 {
    let rtt = rtt.map(|d| d.as_millis() as u64).unwrap_or(0);
    rtt.saturating_mul(4)
        .saturating_add(100)
        .clamp(KX_OFFER_DELAY_MIN, KX_OFFER_DELAY_MAX)
}

// The round trip the kernel measured during the TCP handshake.
#[cfg(target_os = "linux")]
fn tcp_rtt(stream: &TcpStream) -> Option<Duration> {
    use hbb_common::libc;
    use std::os::unix::io::AsRawFd;
    // SAFETY: tcp_info is plain data; getsockopt writes at most `len` bytes
    // into it and reports the size it wrote.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            &mut info as *mut libc::tcp_info as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0 && info.tcpi_rtt > 0).then(|| Duration::from_micros(info.tcpi_rtt as u64))
}

#[cfg(not(target_os = "linux"))]
fn tcp_rtt(_stream: &TcpStream) -> Option<Duration> {
    None
}

// A mangled address from the network; like AddrMangle::decode, an invalid one
// becomes 0.0.0.0:0, which matches no connection.
fn decode_or_unspecified(bytes: &[u8]) -> SocketAddr {
    punch::decode_addr(bytes).unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)))
}

// Only global IPv6 addresses with a port are passed on, and only while IPv6
// punching is on.
fn forward_v6(addr: &Bytes) -> Bytes {
    if IPV6_PUNCH.load(Ordering::SeqCst) && addr.len() == MANGLED_V6_LEN && punch::global_v6(addr) {
        addr.clone()
    } else {
        Bytes::new()
    }
}

// Feature switches default to on; "N" (or no, 0, false, off) turns them off.
fn load_switch(name: &str, switch: &AtomicBool) {
    let value = get_arg(name).trim().to_uppercase();
    match value.as_str() {
        "N" | "NO" | "0" | "FALSE" | "OFF" => switch.store(false, Ordering::SeqCst),
        "" | "Y" | "YES" | "1" | "TRUE" | "ON" => {}
        _ => log::warn!(
            "{}={} is neither Y nor N, the feature stays on",
            name,
            value
        ),
    }
    log::info!(
        "{}={}",
        name,
        if switch.load(Ordering::SeqCst) {
            "Y"
        } else {
            "N"
        }
    );
}

async fn check_relay_servers(rs0: Arc<RelayServers>, tx: Sender) {
    let mut futs = Vec::new();
    let rs = Arc::new(Mutex::new(Vec::new()));
    for x in rs0.iter() {
        let mut host = x.to_owned();
        if !host.contains(':') {
            host = format!("{}:{}", host, config::RELAY_PORT);
        }
        let rs = rs.clone();
        let x = x.clone();
        futs.push(tokio::spawn(async move {
            if FramedStream::new(&host, None, CHECK_RELAY_TIMEOUT)
                .await
                .is_ok()
            {
                rs.lock().await.push(x);
            }
        }));
    }
    join_all(futs).await;
    log::debug!("check_relay_servers");
    let rs = std::mem::take(&mut *rs.lock().await);
    if !rs.is_empty() {
        tx.send(Data::RelayServers(rs)).ok();
    }
}

// temp solution to solve udp socket failure
async fn test_hbbs(addr: SocketAddr) -> ResultType<()> {
    let mut addr = addr;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        });
    }

    let mut socket = FramedSocket::new(config::Config::get_any_listen_addr(addr.is_ipv4())).await?;
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_register_peer(RegisterPeer {
        id: "(:test_hbbs:)".to_owned(),
        ..Default::default()
    });
    let mut last_time_recv = Instant::now();

    let mut timer = interval(Duration::from_secs(1));
    loop {
        tokio::select! {
          _ = timer.tick() => {
              if last_time_recv.elapsed().as_secs() > 12 {
                  bail!("Timeout of test_hbbs");
              }
              socket.send(&msg_out, addr).await?;
          }
          Some(Ok((bytes, _))) = socket.next() => {
              if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(&bytes) {
                 log::trace!("Recv {:?} of test_hbbs", msg_in);
                 last_time_recv = Instant::now();
              }
          }
        }
    }
}

#[inline]
async fn send_rk_res(
    socket: &mut FramedSocket,
    addr: SocketAddr,
    res: register_pk_response::Result,
) -> ResultType<()> {
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_register_pk_response(RegisterPkResponse {
        result: res.into(),
        ..Default::default()
    });
    socket.send(&msg_out, addr).await
}

async fn create_udp_listener(
    bind_addr: Option<IpAddr>,
    port: i32,
    rmem: usize,
) -> ResultType<FramedSocket> {
    if let Some(bind_addr) = bind_addr {
        let addr = SocketAddr::new(bind_addr, port as _);
        return FramedSocket::new_reuse(&addr, true, rmem).await;
    }
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port as _);
    if let Ok(s) = FramedSocket::new_reuse(&addr, true, rmem).await {
        log::debug!("listen on udp {:?}", s.local_addr());
        return Ok(s);
    }
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port as _);
    let s = FramedSocket::new_reuse(&addr, true, rmem).await?;
    log::debug!("listen on udp {:?}", s.local_addr());
    Ok(s)
}

#[inline]
async fn create_tcp_listener(bind_addr: Option<IpAddr>, port: i32) -> ResultType<TcpListener> {
    let s = listen_tcp(bind_addr, port as _).await?;
    log::debug!("listen on tcp {:?}", s.local_addr());
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_message_kb_falls_back_to_default_and_is_capped() {
        assert_eq!(max_message_kb(""), DEFAULT_MAX_MESSAGE_KB);
        assert_eq!(max_message_kb("0"), DEFAULT_MAX_MESSAGE_KB);
        assert_eq!(max_message_kb("abc"), DEFAULT_MAX_MESSAGE_KB);
        assert_eq!(max_message_kb("256"), 256);
        assert_eq!(max_message_kb(&usize::MAX.to_string()), MAX_MESSAGE_KB_CAP);
    }

    #[test]
    fn default_message_bound_holds_an_online_query_for_5000_ids() {
        let mut msg = RendezvousMessage::new();
        msg.set_online_request(OnlineRequest {
            id: "1234567890".to_owned(),
            peers: (0..5000).map(|i| format!("{i:010}")).collect(),
            ..Default::default()
        });
        let len = msg.write_to_bytes().unwrap().len();
        assert!(len <= DEFAULT_MAX_MESSAGE_KB << 10, "{len}");
    }

    #[test]
    fn forwarded_relay_request_omits_token_permissions_and_audit_context() {
        const KEYBOARD_ENABLED: u64 = 2;
        let addr = (Ipv4Addr::LOCALHOST, 12345).into();
        let mut request = RequestRelay::new();
        request.uuid = "relay-session".into();
        request.token = "test-token".into();
        let policy = request.control_permissions.mut_or_insert_default();
        policy.permissions = KEYBOARD_ENABLED;
        let context = request.controlled_context.mut_or_insert_default();
        context.conn_audit_ref = "audit-ref".into();

        let forwarded = relay_request_for_peer(request, addr);
        assert!(forwarded.token.is_empty());
        assert!(forwarded.control_permissions.is_none());
        assert!(forwarded.controlled_context.is_none());
        assert_eq!(forwarded.uuid, "relay-session");
        assert_eq!(AddrMangle::decode(&forwarded.socket_addr), addr);
    }

    #[test]
    fn relay_uuid_validation() {
        let uuid = "e4c181d0-41c7-4ae6-8ef0-36581b6b2b12";
        assert_eq!(validate_relay_response(uuid, "relay.example"), Ok(()));
        assert_eq!(validate_relay_response("", ""), Ok(()));
        let max_len = "a".repeat(128);
        for value in [
            uuid,
            "E4C181D0-41C7-4AE6-8EF0-36581B6B2B12",
            "e4c181d041c74ae68ef036581b6b2b12",
            "01890a5d-ac96-774b-bcce-b302099a8057",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "a_b-c",
            max_len.as_str(),
        ] {
            assert_eq!(validate_relay_uuid(value), Ok(()), "rejected {value:?}");
        }
        let too_long = "a".repeat(129);
        for value in [
            "",
            "\r\nPING\r\n",
            "e4c181d0-41c7-4ae6-8ef0-36581b6b2b12\n",
            "e4c181d0 41c7",
            "{e4c181d0-41c7-4ae6-8ef0-36581b6b2b12}",
            "e4c181d0\0",
            "é",
            too_long.as_str(),
        ] {
            assert!(validate_relay_uuid(value).is_err(), "accepted {value:?}");
            assert!(validate_relay_response(value, "relay.example").is_err());
        }
    }

    #[hbb_common::tokio::test]
    async fn udp_listener_uses_bind_address() {
        let bind_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let socket = create_udp_listener(Some(bind_addr), 0, 0).await.unwrap();
        assert_eq!(socket.local_addr().unwrap().ip(), bind_addr);
    }

    #[hbb_common::tokio::test]
    async fn a_timed_out_write_keeps_later_frames_decryptable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let key = hbb_common::sodiumoxide::crypto::secretbox::Key([7; 32]);
        let (a, _b) = Framed::new(server, BytesCodec::new()).split();
        let mut sink = Sink::TcpStream(a, Some(Encrypt::new(key.clone())));
        let filler = || {
            let mut m = RendezvousMessage::new();
            m.set_request_relay(RequestRelay {
                token: "t".repeat(32 * 1024),
                ..Default::default()
            });
            m
        };
        // the client does not read, so the buffers fill up and writes time out,
        // some while the frame is queued and some while they wait for room
        let mut timeouts = 0;
        for _ in 0..10_000 {
            let write = RendezvousServer::write_sink(&mut sink, filler(), None);
            if timeout(100, write).await.is_err() {
                timeouts += 1;
                if timeouts == 3 {
                    break;
                }
            }
        }
        assert_eq!(timeouts, 3);
        let mut last = RendezvousMessage::new();
        last.set_test_nat_response(TestNatResponse {
            port: 7,
            ..Default::default()
        });
        let writer = tokio::spawn(async move {
            RendezvousServer::write_sink(&mut sink, last, None).await;
            sink
        });
        let mut client = Framed::new(client, BytesCodec::new());
        let mut dec = Encrypt::new(key);
        loop {
            let mut bytes = client.next().await.unwrap().unwrap();
            dec.dec(&mut bytes).expect("every frame must decrypt");
            let msg = RendezvousMessage::parse_from_bytes(&bytes).unwrap();
            if let Some(rendezvous_message::Union::TestNatResponse(r)) = msg.union {
                assert_eq!(r.port, 7);
                break;
            }
        }
        drop(writer.await.unwrap());
    }

    #[hbb_common::tokio::test]
    async fn an_oversized_forward_does_not_block_the_socket() {
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let good = receiver.local_addr().unwrap();
        let mut big = RendezvousMessage::new();
        big.set_request_relay(RequestRelay {
            token: "t".repeat(65_600),
            ..Default::default()
        });
        let mut small = RendezvousMessage::new();
        small.set_test_nat_response(TestNatResponse::default());
        let mut socket = FramedSocket::new("127.0.0.1:0").await.unwrap();
        // a RequestRelay arrives in TCP frames up to 64 KiB, beyond one datagram
        assert!(socket.send(&big, good).await.is_err());
        socket.send(&small, good).await.unwrap();
        socket.send(&small, good).await.unwrap();
        let mut buf = [0u8; 64];
        for _ in 0..2 {
            let (n, _) = receiver.recv_from(&mut buf).unwrap();
            assert!(n < 64);
        }
    }

    #[test]
    fn kx_offer_delay_follows_the_round_trip() {
        let ms = |n| Some(Duration::from_millis(n));
        assert_eq!(kx_offer_delay(None), KX_OFFER_DELAY_MIN);
        assert_eq!(kx_offer_delay(ms(50)), KX_OFFER_DELAY_MIN);
        assert_eq!(kx_offer_delay(ms(200)), 900);
        assert_eq!(kx_offer_delay(ms(600)), 2_500);
        assert_eq!(kx_offer_delay(ms(5_000)), KX_OFFER_DELAY_MAX);
        assert_eq!(kx_offer_delay(Some(Duration::MAX)), KX_OFFER_DELAY_MAX);
    }

    #[cfg(target_os = "linux")]
    #[hbb_common::tokio::test]
    async fn tcp_rtt_reads_the_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let rtt = tcp_rtt(&server).unwrap();
        assert!(rtt < Duration::from_millis(100));
    }

    #[hbb_common::tokio::test]
    async fn punch_reqs_bounded() {
        let max = *PUNCH_REQ_MAX;
        // 31 ids keep every request just outside the 30-entry dedupe window;
        // one request at least, so MAX_PUNCH_REQUESTS=0 is exercised too
        for i in 0..(max * 2).max(1) {
            record_punch_req(
                "1.2.3.4".to_owned(),
                "5.6.7.8".to_owned(),
                format!("peer{}", i % 31),
            )
            .await;
        }
        let lock = PUNCH_REQS.lock().await;
        assert_eq!(lock.len(), max);
        if max > 0 {
            // the oldest half is evicted and the newest kept
            assert_eq!(lock.front().unwrap().to_id, format!("peer{}", max % 31));
            assert_eq!(lock.back().unwrap().to_id, format!("peer{}", (max * 2 - 1) % 31));
        }
    }
}
