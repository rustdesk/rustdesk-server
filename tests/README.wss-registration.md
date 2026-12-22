# Local WSS registration prototype

This patch adds opt-in WebSocket registration and online status to `hbbs` at upstream commit `691a45e851f68fd7144d5936990a7f7eab9278b4`. It reuses the UDP registration checks, pins an enrolled device's public key on the WebSocket path, and keeps a bounded queue for each active WebSocket device. `hbbr`, relay key checking, and peer-to-peer cryptography are unchanged.

The registration path requires all of:

- `RUSTDESK_WS_RELAY=HOST:21117`, the relay address to advertise to WebSocket clients. This does not cause origin-side DNS lookups. The default RustDesk client maps port `21117` to `/ws/relay` on the HTTPS origin.
- `hbbs` running with its normal key enabled (e.g. `-k _`).
- A loopback proxy with a valid `X-Real-IP` supplied by that trusted proxy. Terminate TLS at nginx (or equivalent) and restrict backend ports to loopback at the network-policy layer. Do not pass an untrusted `X-Real-IP` through to the server.

The shared key is still checked for relay use, not for first-time device enrollment. Stock clients do not send the shared server key in `RegisterPk` or `OnlineRequest`. As on native TCP, online lookup returns just a bitmap for the supplied device IDs; unknown IDs and offline devices have the same result. WebSocket queries require the trusted loopback-proxy path and are capped at 128 IDs of up to 64 bytes. Treat enrollment, visibility, and remote desktop approval as separate controls. No changes to the client are expected, but validate both target client versions against the actual deployment before promoting this branch.

## Isolated protocol test

Build with stable Rust, as used by upstream: `cargo build --locked --release --bin hbbs`. Then run from the checkout on Linux:

```sh
WS_MODULE=/path/to/node_modules/ws bash tests/run-wss-registration.sh \
  target/release/hbbs /path/to/stock/hbbr
```

This uses a private network namespace, a disposable key pair/database, Node.js and the `ws` package. It checks registration, rejection without the proxy header, key replacement rejection, online/offline status and query limits, relay signalling from clients sharing an IP, relay authentication and forwarding, and offline cleanup. Set `HBBS_TEST_CONTROLLER_IP=198.51.100.20` to repeat from a different simulated public IP. It sends WebSocket frames directly over loopback and does not replace a TLS/Cloudflare or real desktop-to-Android acceptance test.

This fork inherits upstream's AGPLv3 license. Keep this source and its required build inputs available to users of any deployed modified server.
