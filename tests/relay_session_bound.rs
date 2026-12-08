use hbb_common::{
    bytes::{Bytes, BytesMut},
    bytes_codec::BytesCodec,
    futures_util::{
        sink::SinkExt,
        stream::StreamExt,
    },
    protobuf::Message,
    rendezvous_proto::{RequestRelay, RendezvousMessage},
    tokio::io::{AsyncReadExt, AsyncWriteExt},
    tokio::net::TcpStream,
    tokio_util::codec::Encoder,
    timeout,
};
use std::net::{IpAddr, SocketAddr};
use std::process::{Child, Command};
use tempfile::TempDir;

/// The session bound the fix aligns with: tungstenite's default message size,
/// which is what a websocket relay leg accepts anyway.
const SESSION_BOUND: usize = 64 << 20;

/// Kills hbbr before the temporary working directory goes away.
struct Relay {
    child: Child,
    addr: SocketAddr,
    ws_addr: SocketAddr,
    _dir: TempDir,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn request_relay_msg(uuid: &str) -> Vec<u8> {
    let mut msg = RendezvousMessage::new();
    msg.set_request_relay(RequestRelay {
        uuid: uuid.to_owned(),
        ..Default::default()
    });
    msg.write_to_bytes().unwrap()
}

fn framed(bytes: &[u8]) -> Vec<u8> {
    let mut frame = BytesMut::new();
    BytesCodec::new()
        .encode(Bytes::from(bytes.to_vec()), &mut frame)
        .unwrap();
    frame.to_vec()
}

async fn ws_client(addr: SocketAddr) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    let stream = TcpStream::connect(addr).await.unwrap();
    tokio_tungstenite::client_async(format!("ws://{addr}"), stream)
        .await
        .unwrap()
        .0
}

/// The spawned relay also listens on port + 2 (websocket), so a whole free
/// neighborhood is reserved instead of a single port.
fn reserve_ports() -> u16 {
    for _ in 0..10 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let neighborhood = [port - 1, port, port + 1, port + 2];
        if neighborhood
            .iter()
            .all(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
        {
            return port;
        }
    }
    panic!("no free port neighborhood found");
}

/// hbbr serves the raw relay port for console commands when the peer is on
/// loopback, so a relay leg must arrive from a non-loopback source to reach the
/// pairing path. The listeners cover every interface, and this lookup only asks
/// the routing table for its source address — no packet is sent.
fn non_loopback_ipv4() -> IpAddr {
    let socket = std::net::UdpSocket::bind(("0.0.0.0", 0))
        .expect("no ipv4 networking in the test environment");
    socket
        .connect(("192.0.2.1", 80))
        .expect("no non-loopback route in the test environment");
    socket.local_addr().expect("local address").ip()
}

async fn start_hbbr() -> Relay {
    let port = reserve_ports();

    let dir = TempDir::new().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hbbr"))
        .arg("-p")
        .arg(port.to_string())
        .current_dir(dir.path())
        .spawn()
        .unwrap();
    let ip = non_loopback_ipv4();
    let addr: SocketAddr = SocketAddr::new(ip, port);
    let ws_addr: SocketAddr = SocketAddr::new(ip, port + 2);
    let mut relay = Relay {
        child,
        addr,
        ws_addr,
        _dir: dir,
    };

    // Readiness: hbbr accepts connections once it is listening.
    for _ in 0..50 {
        if TcpStream::connect(relay.addr).await.is_ok() {
            return relay;
        }
        if let Ok(Some(status)) = relay.child.try_wait() {
            panic!("hbbr exited during startup with {status}");
        }
        hbb_common::sleep(0.2).await;
    }
    panic!("hbbr did not start listening within 10s");
}

/// rustdesk/rustdesk-server#712: pairing used to lift every message bound on the
/// relay legs, so a framed leg could be driven into unbounded allocation from its
/// frame headers alone. A session frame over the bound must be refused from its
/// header and tear the session down.
#[test]
fn paired_leg_frame_over_the_session_bound_is_refused_on_its_header() {
    hbb_common::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    let mut relay = start_hbbr().await;
    let uuid = "session-bound";
    let mut buf = [0u8; 256];

    // Park the websocket leg first, so the tcp leg is the one that pairs. A session
    // with a websocket leg stays framed; two raw tcp legs would switch to raw mode,
    // where no frame bounds apply.
    let mut ws = ws_client(relay.ws_addr).await;
    ws.send(tungstenite::Message::Binary(request_relay_msg(uuid).into()))
        .await
        .unwrap();

    // Pair the tcp leg and push a small frame through, so the relay proves the
    // session is live before the bound is exercised.
    let mut leg = TcpStream::connect(relay.addr).await.unwrap();
    leg.write_all(&framed(&request_relay_msg(uuid))).await.unwrap();
    leg.write_all(&framed(&[9u8; 6])).await.unwrap();
    let got = timeout(5_000, ws.next())
        .await
        .expect("the relay never forwarded the probe frame after pairing")
        .expect("the relay closed the session before any data was relayed")
        .unwrap();
    assert_eq!(
        got.into_data(),
        vec![9u8; 6],
        "the relay forwarded a corrupted frame"
    );

    // Now a frame whose header alone declares more than the session bound.
    let payload_len = SESSION_BOUND + 1;
    let header = ((payload_len << 2) as u32 | 0x3).to_le_bytes();
    leg.write_all(&header).await.unwrap();

    // The session must be torn down on both legs.
    let closed = timeout(5_000, async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "hbbr accepted a session frame over the bound and kept the session open"
    );
    let read = timeout(5_000, leg.read(&mut buf))
        .await
        .expect("the relay left the tcp leg open after refusing the oversized frame")
        .expect("read failed");
    assert_eq!(read, 0, "hbbr kept the oversized session leg open");
    assert!(
        relay.child.try_wait().unwrap().is_none(),
        "hbbr died refusing the oversized session frame"
    );
}


