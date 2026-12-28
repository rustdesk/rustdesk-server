use std::net::{IpAddr, SocketAddr};

/// RFC 5389 STUN Binding Request message type.
const STUN_BINDING_REQUEST: u16 = 0x0001;
/// RFC 5389 STUN Binding Success Response message type.
const STUN_BINDING_SUCCESS_RESPONSE: u16 = 0x0101;
/// RFC 5389 fixed magic cookie (`0x2112A442`).
const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
/// RFC 5389 XOR-MAPPED-ADDRESS attribute type.
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const STUN_HEADER_LEN: usize = 20;
const FAMILY_IPV4: u8 = 0x01;
const FAMILY_IPV6: u8 = 0x02;

/// Checks whether `request` is a valid RFC 5389 STUN Binding Request and, if so,
/// builds a minimal Binding Success Response containing `XOR-MAPPED-ADDRESS` for `peer`.
///
/// Protocol separation:
/// - STUN Binding Request always starts with `[0x00, 0x01]` and carries magic cookie
///   `0x2112A442` at bytes `4..8`, with exact 4-byte-aligned message length.
/// - Protobuf `RendezvousMessage` never starts with field tag 0 (`0x00`).
///
/// Amplification safety: response size is 32 bytes (IPv4) or 44 bytes (IPv6) for a >=20-byte
/// request (max ~1.6x/2.2x).
pub fn try_build_binding_response(request: &[u8], peer: SocketAddr) -> Option<Vec<u8>> {
    if request.len() < STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([request[0], request[1]]);
    if msg_type != STUN_BINDING_REQUEST {
        return None;
    }
    if request[4..8] != STUN_MAGIC_COOKIE {
        return None;
    }
    let msg_len = u16::from_be_bytes([request[2], request[3]]) as usize;
    if (msg_len & 0x03) != 0 || STUN_HEADER_LEN.checked_add(msg_len) != Some(request.len()) {
        return None;
    }

    let txid = &request[8..20];
    let peer = normalize_peer_addr(peer);
    let xport = peer.port() ^ u16::from_be_bytes([STUN_MAGIC_COOKIE[0], STUN_MAGIC_COOKIE[1]]);

    match peer.ip() {
        IpAddr::V4(v4) => {
            // 20-byte header + 4-byte attr header + 8-byte IPv4 XOR-MAPPED-ADDRESS = 32 bytes.
            let attr_value_len: u16 = 8;
            let body_len: u16 = 4 + attr_value_len;
            let mut out = Vec::with_capacity(STUN_HEADER_LEN + body_len as usize);
            out.extend_from_slice(&STUN_BINDING_SUCCESS_RESPONSE.to_be_bytes());
            out.extend_from_slice(&body_len.to_be_bytes());
            out.extend_from_slice(&STUN_MAGIC_COOKIE);
            out.extend_from_slice(txid);

            out.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            out.extend_from_slice(&attr_value_len.to_be_bytes());
            out.push(0x00);
            out.push(FAMILY_IPV4);
            out.extend_from_slice(&xport.to_be_bytes());
            let octets = v4.octets();
            for i in 0..4 {
                out.push(octets[i] ^ STUN_MAGIC_COOKIE[i]);
            }
            Some(out)
        }
        IpAddr::V6(v6) => {
            // 20-byte header + 4-byte attr header + 20-byte IPv6 XOR-MAPPED-ADDRESS = 44 bytes.
            let attr_value_len: u16 = 20;
            let body_len: u16 = 4 + attr_value_len;
            let mut out = Vec::with_capacity(STUN_HEADER_LEN + body_len as usize);
            out.extend_from_slice(&STUN_BINDING_SUCCESS_RESPONSE.to_be_bytes());
            out.extend_from_slice(&body_len.to_be_bytes());
            out.extend_from_slice(&STUN_MAGIC_COOKIE);
            out.extend_from_slice(txid);

            out.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            out.extend_from_slice(&attr_value_len.to_be_bytes());
            out.push(0x00);
            out.push(FAMILY_IPV6);
            out.extend_from_slice(&xport.to_be_bytes());
            let octets = v6.octets();
            for i in 0..4 {
                out.push(octets[i] ^ STUN_MAGIC_COOKIE[i]);
            }
            for i in 0..12 {
                out.push(octets[4 + i] ^ txid[i]);
            }
            Some(out)
        }
    }
}

/// Unmaps IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) produced by dual-stack `[::]` listeners
/// so IPv4 STUN clients receive a native IPv4 `XOR-MAPPED-ADDRESS`.
#[inline]
fn normalize_peer_addr(peer: SocketAddr) -> SocketAddr {
    match peer {
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                SocketAddr::new(IpAddr::V4(v4), v6.port())
            } else {
                peer
            }
        }
        SocketAddr::V4(_) => peer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn make_binding_request(txid: [u8; 12]) -> Vec<u8> {
        let mut req = Vec::with_capacity(20);
        req.extend_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
        req.extend_from_slice(&0u16.to_be_bytes());
        req.extend_from_slice(&STUN_MAGIC_COOKIE);
        req.extend_from_slice(&txid);
        req
    }

    #[test]
    fn builds_ipv4_xor_mapped_address_response() {
        let txid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = make_binding_request(txid);
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 54321);
        let resp = try_build_binding_response(&req, peer).expect("valid STUN response");
        assert_eq!(resp.len(), 32);
        assert_eq!(&resp[0..2], &[0x01, 0x01]);
        assert_eq!(u16::from_be_bytes([resp[2], resp[3]]), 12);
        assert_eq!(&resp[4..8], &STUN_MAGIC_COOKIE);
        assert_eq!(&resp[8..20], &txid);
        assert_eq!(&resp[20..24], &[0x00, 0x20, 0x00, 0x08]);
        assert_eq!(resp[25], FAMILY_IPV4);
        let port = u16::from_be_bytes([resp[26], resp[27]]) ^ 0x2112;
        assert_eq!(port, 54321);
        let ip = Ipv4Addr::new(
            resp[28] ^ STUN_MAGIC_COOKIE[0],
            resp[29] ^ STUN_MAGIC_COOKIE[1],
            resp[30] ^ STUN_MAGIC_COOKIE[2],
            resp[31] ^ STUN_MAGIC_COOKIE[3],
        );
        assert_eq!(ip, Ipv4Addr::new(203, 0, 113, 42));
    }

    #[test]
    fn unmaps_ipv4_mapped_ipv6_from_dual_stack_socket() {
        let txid = [0xAA; 12];
        let req = make_binding_request(txid);
        let mapped = Ipv4Addr::new(198, 51, 100, 7).to_ipv6_mapped();
        let peer = SocketAddr::new(IpAddr::V6(mapped), 40000);
        let resp = try_build_binding_response(&req, peer).expect("unmapped IPv4 response");
        assert_eq!(resp.len(), 32);
        assert_eq!(resp[25], FAMILY_IPV4);
        let ip = Ipv4Addr::new(
            resp[28] ^ STUN_MAGIC_COOKIE[0],
            resp[29] ^ STUN_MAGIC_COOKIE[1],
            resp[30] ^ STUN_MAGIC_COOKIE[2],
            resp[31] ^ STUN_MAGIC_COOKIE[3],
        );
        assert_eq!(ip, Ipv4Addr::new(198, 51, 100, 7));
    }

    #[test]
    fn builds_ipv6_xor_mapped_address_response() {
        let txid = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let req = make_binding_request(txid);
        let v6 = Ipv6Addr::new(0x2001, 0x0db8, 0x85a3, 0, 0, 0x8a2e, 0x0370, 0x7334);
        let peer = SocketAddr::new(IpAddr::V6(v6), 60123);
        let resp = try_build_binding_response(&req, peer).expect("valid IPv6 STUN response");
        assert_eq!(resp.len(), 44);
        assert_eq!(resp[25], FAMILY_IPV6);
        let port = u16::from_be_bytes([resp[26], resp[27]]) ^ 0x2112;
        assert_eq!(port, 60123);
        let mut raw = [0u8; 16];
        for i in 0..4 {
            raw[i] = resp[28 + i] ^ STUN_MAGIC_COOKIE[i];
        }
        for i in 0..12 {
            raw[4 + i] = resp[32 + i] ^ txid[i];
        }
        assert_eq!(Ipv6Addr::from(raw), v6);
    }

    #[test]
    fn rejects_non_stun_packets() {
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345);
        assert!(try_build_binding_response(b"not-a-stun-packet-12345", peer).is_none());
        assert!(try_build_binding_response(&[0x0a, 0x05, 1, 2, 3, 4, 5], peer).is_none());
        let mut bad_len = make_binding_request([0; 12]);
        bad_len.push(0); // trailing unaligned byte
        assert!(try_build_binding_response(&bad_len, peer).is_none());
    }
}
