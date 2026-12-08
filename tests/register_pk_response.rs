use hbb_common::{
    protobuf::Message,
    rendezvous_proto::{
        register_pk_response, rendezvous_message, RegisterPeer, RegisterPk, RendezvousMessage,
    },
    tokio::net::UdpSocket,
    timeout,
};
use std::net::SocketAddr;
use std::process::{Child, Command};
use tempfile::TempDir;

const TEST_ID: &str = "testpeer01";

/// Kills hbbs before the temporary working directory goes away.
struct Server {
    child: Child,
    addr: SocketAddr,
    _dir: TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn register_peer_msg(id: &str) -> Vec<u8> {
    let mut msg = RendezvousMessage::new();
    msg.set_register_peer(RegisterPeer {
        id: id.to_owned(),
        ..Default::default()
    });
    msg.write_to_bytes().unwrap()
}

fn register_pk_msg(id: &str, uuid: &[u8], pk: &[u8]) -> Vec<u8> {
    let mut msg = RendezvousMessage::new();
    msg.set_register_pk(RegisterPk {
        id: id.to_owned(),
        uuid: uuid.to_vec().into(),
        pk: pk.to_vec().into(),
        ..Default::default()
    });
    msg.write_to_bytes().unwrap()
}

async fn recv_register_peer(socket: &UdpSocket, addr: SocketAddr, msg: &[u8]) -> bool {
    socket.send_to(msg, addr).await.unwrap();
    for _ in 0..5 {
        let mut buf = [0u8; 4096];
        let (n, _) = timeout(2_000, socket.recv_from(&mut buf))
            .await
            .expect("hbbs did not answer register_peer within 2s")
            .expect("udp recv failed");
        if let Ok(parsed) = RendezvousMessage::parse_from_bytes(&buf[..n]) {
            if let Some(rendezvous_message::Union::RegisterPeerResponse(r)) = parsed.union {
                return r.request_pk;
            }
            // Ignore unrelated datagrams such as configure_update replies.
        }
    }
    panic!("hbbs never answered register_peer");
}

async fn recv_register_pk_result(
    socket: &UdpSocket,
    addr: SocketAddr,
    msg: &[u8],
) -> register_pk_response::Result {
    socket.send_to(msg, addr).await.unwrap();
    for _ in 0..5 {
        let mut buf = [0u8; 4096];
        let (n, _) = timeout(2_000, socket.recv_from(&mut buf))
            .await
            .expect("hbbs did not answer register_pk within 2s")
            .expect("udp recv failed");
        if let Ok(parsed) = RendezvousMessage::parse_from_bytes(&buf[..n]) {
            if let Some(rendezvous_message::Union::RegisterPkResponse(r)) = parsed.union {
                return r
                    .result
                    .enum_value()
                    .expect("hbbs replied with an unknown register_pk result");
            }
            // Ignore unrelated datagrams such as configure_update replies.
        }
    }
    panic!("hbbs never answered register_pk");
}

/// The spawned hbbs also listens on neighbouring ports (-1, +1, +2), so a whole
/// free neighborhood is reserved instead of a single port.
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

async fn start_hbbs() -> Server {
    let port = reserve_ports();

    let dir = TempDir::new().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hbbs"))
        .arg("-p")
        .arg(port.to_string())
        .current_dir(dir.path())
        .spawn()
        .unwrap();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let server = Server { child, addr, _dir: dir };

    // Readiness: hbbs answers a register_peer probe once the udp service is up.
    let probe_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let probe = register_peer_msg("readiness-probe");
    for _ in 0..40 {
        probe_socket
            .send_to(&probe, server.addr)
            .await
            .unwrap();
        let mut buf = [0u8; 1024];
        if let Ok(Ok((n, _))) = timeout(500, probe_socket.recv_from(&mut buf)).await {
            if let Ok(parsed) = RendezvousMessage::parse_from_bytes(&buf[..n]) {
                if matches!(
                    parsed.union,
                    Some(rendezvous_message::Union::RegisterPeerResponse(_))
                ) {
                    return server;
                }
            }
        }
    }
    panic!("hbbs did not answer a register_peer probe within 20s");
}

/// rustdesk/rustdesk-server#733: every RegisterPk must get an explicit
/// RegisterPkResponse instead of being dropped silently, and storage failures
/// must not be masked with a success reply.
#[test]
fn register_pk_requests_are_answered_explicitly() {
    hbb_common::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    let server = start_hbbs().await;
    let addr = server.addr;
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // An unknown peer is asked to register its key.
    let request_pk = recv_register_peer(&socket, addr, &register_peer_msg(TEST_ID)).await;
    assert!(request_pk, "hbbs did not ask an unknown peer for its key");

    // A RegisterPk with empty uuid/pk is rejected explicitly, not dropped.
    let result = recv_register_pk_result(&socket, addr, &register_pk_msg(TEST_ID, &[], &[9u8; 32]))
        .await;
    assert_eq!(
        result,
        register_pk_response::Result::INVALID_ID_FORMAT,
        "hbbs dropped a register_pk with empty uuid/pk instead of rejecting it"
    );

    // A well-formed registration succeeds.
    let result = recv_register_pk_result(
        &socket,
        addr,
        &register_pk_msg(TEST_ID, &[7u8; 16], &[9u8; 32]),
    )
    .await;
    assert_eq!(result, register_pk_response::Result::OK);

    // So hbbs stops asking for the key.
    let request_pk = recv_register_peer(&socket, addr, &register_peer_msg(TEST_ID)).await;
    assert!(
        !request_pk,
        "hbbs still asks for the key after a successful registration"
    );

    // A second device claiming the same id with a different uuid is refused.
    let result = recv_register_pk_result(
        &socket,
        addr,
        &register_pk_msg(TEST_ID, &[8u8; 16], &[9u8; 32]),
    )
    .await;
    assert_eq!(result, register_pk_response::Result::UUID_MISMATCH);
}
