# RustDesk Server for Raspberry Pi Zero W

ARMv6 Linux static binaries, built from upstream rustdesk/rustdesk-server tag 1.1.16, including its pinned submodules.
Built on Apple Silicon using ghcr.io/rust-cross/rust-musl-cross:arm-musleabihf, cargo build --release --locked --bin hbbs --bin hbbr, with CARGO_PROFILE_RELEASE_LTO=false and CARGO_BUILD_JOBS=2.

hbbs is the ID server; hbbr is the relay. The binaries and accompanying systemd units were started successfully on DietPi 32-bit on an original Pi Zero W.

Deployment requires a dedicated rustdesk system user with /var/lib/rustdesk writable by that user. Install hbbs and hbbr to /usr/local/bin, copy both service files to /etc/systemd/system, then run systemctl daemon-reload and systemctl enable --now rustdesk-hbbs rustdesk-hbbr.

For standard clients forward TCP 21115-21117 and UDP 21116; do not expose WebSocket ports 21118-21119 unless needed and secured. Configure clients with the server address and public key from /var/lib/rustdesk/id_ed25519.pub.

Never publish the private key id_ed25519, server database, passwords, or other credentials. This archive contains none of those.
