//! A minimal STUN server (RFC 8489 Binding only), so browsers can learn their
//! public address for peer-to-peer files without a third-party STUN server.
//!
//! It answers Binding requests with XOR-MAPPED-ADDRESS and nothing else: no
//! authentication, no relaying (that is TURN, a separate service).

use std::net::{IpAddr, SocketAddr};

const MAGIC: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// The response to a datagram, or `None` if it is not a STUN Binding request.
pub fn respond(req: &[u8], from: SocketAddr) -> Option<Vec<u8>> {
    if req.len() < 20 || req[0] & 0xC0 != 0 {
        return None;
    }
    let kind = u16::from_be_bytes([req[0], req[1]]);
    let len = u16::from_be_bytes([req[2], req[3]]) as usize;
    let cookie = u32::from_be_bytes([req[4], req[5], req[6], req[7]]);
    if kind != BINDING_REQUEST || cookie != MAGIC || !len.is_multiple_of(4) || 20 + len != req.len()
    {
        return None;
    }
    let txid = &req[8..20];
    let port = from.port() ^ (MAGIC >> 16) as u16;
    let mut attr = Vec::new();
    match from.ip() {
        IpAddr::V4(ip) => {
            attr.extend_from_slice(&[0, 1]);
            attr.extend_from_slice(&port.to_be_bytes());
            let x = u32::from(ip) ^ MAGIC;
            attr.extend_from_slice(&x.to_be_bytes());
        }
        IpAddr::V6(ip) => {
            let mut key = [0u8; 16];
            key[..4].copy_from_slice(&MAGIC.to_be_bytes());
            key[4..].copy_from_slice(txid);
            attr.extend_from_slice(&[0, 2]);
            attr.extend_from_slice(&port.to_be_bytes());
            attr.extend(ip.octets().iter().zip(key).map(|(a, k)| a ^ k));
        }
    }
    let mut out = Vec::with_capacity(20 + 4 + attr.len());
    out.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
    out.extend_from_slice(&((4 + attr.len()) as u16).to_be_bytes());
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.extend_from_slice(txid);
    out.extend_from_slice(&XOR_MAPPED_ADDRESS.to_be_bytes());
    out.extend_from_slice(&(attr.len() as u16).to_be_bytes());
    out.extend_from_slice(&attr);
    Some(out)
}

pub async fn serve(sock: tokio::net::UdpSocket) {
    let mut buf = [0u8; 1500];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf).await else {
            continue;
        };
        if let Some(r) = respond(&buf[..n], from) {
            let _ = sock.send_to(&r, from).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TXID: [u8; 12] = [
        0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
    ];

    fn request() -> Vec<u8> {
        let mut r = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        r.extend_from_slice(&TXID);
        r
    }

    /// The XOR-MAPPED-ADDRESS bytes of the sample responses in RFC 5769
    /// sections 2.2 (IPv4) and 2.3 (IPv6), which use this transaction id.
    #[test]
    fn matches_rfc5769_samples() {
        let r = respond(&request(), "192.0.2.1:32853".parse().unwrap()).unwrap();
        assert_eq!(&r[..2], &[0x01, 0x01]);
        assert_eq!(&r[8..20], &TXID);
        assert_eq!(
            &r[20..],
            &[
                0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43
            ]
        );
        let r = respond(
            &request(),
            "[2001:db8:1234:5678:11:2233:4455:6677]:32853"
                .parse()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            &r[20..],
            &[
                0x00, 0x20, 0x00, 0x14, 0x00, 0x02, 0xa1, 0x47, 0x01, 0x13, 0xa9, 0xfa, 0xa5, 0xd3,
                0xf1, 0x79, 0xbc, 0x25, 0xf4, 0xb5, 0xbe, 0xd2, 0xb9, 0xd9
            ]
        );
    }

    #[test]
    fn ignores_everything_else() {
        let from: SocketAddr = "192.0.2.1:1".parse().unwrap();
        assert!(respond(&[], from).is_none());
        let mut r = request();
        r[1] = 0x11; // not a Binding request
        assert!(respond(&r, from).is_none());
        let mut r = request();
        r[4] = 0; // no magic cookie (old RFC 3489 clients)
        assert!(respond(&r, from).is_none());
        let mut r = request();
        r[3] = 4; // length longer than the datagram
        assert!(respond(&r, from).is_none());
        let mut r = request();
        r[0] = 0x80; // not STUN (e.g. RTP)
        assert!(respond(&r, from).is_none());
    }
}
