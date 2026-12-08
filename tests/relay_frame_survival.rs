use hbb_common::{
    tokio::io::{AsyncReadExt, AsyncWriteExt},
    tokio::net::TcpStream,
    timeout,
};
use std::net::SocketAddr;
use std::process::{Child, Command};
use tempfile::TempDir;

/// Kills hbbr before the temporary working directory goes away.
struct Relay {
    child: Child,
    addr: SocketAddr,
    _dir: TempDir,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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

async fn start_hbbr() -> Relay {
    let port = reserve_ports();

    let dir = TempDir::new().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hbbr"))
        .arg("-p")
        .arg(port.to_string())
        .current_dir(dir.path())
        .spawn()
        .unwrap();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut relay = Relay { child, addr, _dir: dir };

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

/// rustdesk/rustdesk-server#712: malformed input on the relay port used to be
/// interpreted as a frame length header and crashed hbbr with
/// "memory allocation of ... bytes failed". The input must be dropped, and the
/// relay must stay healthy for the next client.
#[test]
fn malformed_input_on_the_relay_port_is_dropped_without_killing_hbbr() {
    hbb_common::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    let mut relay = start_hbbr().await;
    let mut buf = [0u8; 256];

    // The raw text input from the issue report.
    let mut conn = TcpStream::connect(relay.addr).await.unwrap();
    conn.write_all(b"stats\r\n").await.unwrap();
    let read = timeout(5_000, conn.read(&mut buf))
        .await
        .expect("hbbr kept the connection open for raw text input")
        .expect("read failed");
    assert_eq!(
        read, 0,
        "hbbr answered malformed input instead of dropping it"
    );
    assert!(
        relay.child.try_wait().unwrap().is_none(),
        "hbbr died on the #712 input"
    );

    // Same crash class: a frame header declaring ~1 GiB of payload.
    let mut conn = TcpStream::connect(relay.addr).await.unwrap();
    conn.write_all(&[0xffu8, 0xff, 0xff, 0xf8]).await.unwrap();
    let read = timeout(5_000, conn.read(&mut buf))
        .await
        .expect("hbbr kept the connection open for an oversized frame header")
        .expect("read failed");
    assert_eq!(
        read, 0,
        "hbbr answered an oversized header instead of dropping it"
    );
    assert!(
        relay.child.try_wait().unwrap().is_none(),
        "hbbr died on an oversized frame header"
    );

    // The relay stays healthy and accepts the next client.
    assert!(
        TcpStream::connect(relay.addr).await.is_ok(),
        "hbbr stopped accepting connections"
    );
}
