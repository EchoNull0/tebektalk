//! The client's address when a reverse proxy sits in front.
//!
//! Behind a proxy every connection comes from the proxy, so per-address
//! limits (failed sign-ins, inquiry mail) would lump everyone together. With
//! `--trusted-proxies`, a connection from a listed proxy is attributed to the
//! address in `X-Forwarded-For` that the proxies vouch for: the right-most
//! entry that is not itself a trusted proxy. Entries further left were written
//! by the client and are ignored, so a client cannot pick its own address.
//!
//! Copyright (c) TEBEKNET LLC. AGPL-3.0-only; commercial licences available.

use std::net::IpAddr;

/// Address ranges whose `X-Forwarded-For` is believed.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies(Vec<(IpAddr, u8)>);

impl TrustedProxies {
    /// Parses a comma-separated list of addresses and CIDR ranges, e.g.
    /// `127.0.0.1,10.0.0.0/8,fd00::/8`.
    pub fn parse(list: &str) -> Result<TrustedProxies, String> {
        let mut out = Vec::new();
        for item in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (addr, bits) = match item.split_once('/') {
                Some((a, b)) => (a, Some(b)),
                None => (item, None),
            };
            let ip: IpAddr = addr
                .parse()
                .map_err(|_| format!("{item}: not an address or CIDR range"))?;
            let ip = ip.to_canonical();
            let max = if ip.is_ipv4() { 32 } else { 128 };
            let bits = match bits {
                None => max,
                Some(b) => b
                    .parse::<u8>()
                    .ok()
                    .filter(|&b| b <= max)
                    .ok_or_else(|| format!("{item}: prefix length 0..={max}"))?,
            };
            out.push((ip, bits));
        }
        if out.is_empty() {
            return Err("no addresses given".to_string());
        }
        Ok(TrustedProxies(out))
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0.iter().any(|&(net, bits)| in_range(ip, net, bits))
    }

    /// The client behind `peer`, given the request's `X-Forwarded-For`
    /// values (all of them, in order).
    pub fn client_ip<'a>(
        &self,
        peer: IpAddr,
        forwarded_for: impl Iterator<Item = &'a str>,
    ) -> IpAddr {
        let mut client = peer.to_canonical();
        if !self.contains(client) {
            return client;
        }
        let hops: Vec<&str> = forwarded_for.flat_map(|v| v.split(',')).collect();
        for hop in hops.iter().rev() {
            let Some(ip) = parse_hop(hop) else {
                // Garbage from somewhere: stop at the last address vouched for.
                return client;
            };
            client = ip;
            if !self.contains(ip) {
                return ip;
            }
        }
        client
    }
}

/// One `X-Forwarded-For` entry: `1.2.3.4`, `2001:db8::1`, `[2001:db8::1]`,
/// or with a port (`1.2.3.4:5678`, `[2001:db8::1]:5678`).
fn parse_hop(hop: &str) -> Option<IpAddr> {
    let hop = hop.trim();
    if let Ok(ip) = hop.parse::<IpAddr>() {
        return Some(ip.to_canonical());
    }
    if let Some(rest) = hop.strip_prefix('[') {
        let (inner, _) = rest.split_once(']')?;
        return inner.parse::<IpAddr>().ok().map(|ip| ip.to_canonical());
    }
    hop.parse::<std::net::SocketAddr>()
        .ok()
        .map(|a| a.ip().to_canonical())
}

fn in_range(ip: IpAddr, net: IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn ranges() {
        let t = TrustedProxies::parse("10.0.0.0/8, 127.0.0.1 ,fd00::/8").unwrap();
        assert!(t.contains(ip("10.1.2.3")));
        assert!(!t.contains(ip("11.0.0.1")));
        assert!(t.contains(ip("127.0.0.1")));
        assert!(!t.contains(ip("127.0.0.2")));
        assert!(t.contains(ip("::ffff:10.9.9.9")));
        assert!(t.contains(ip("fd12::1")));
        assert!(!t.contains(ip("fe80::1")));
        assert!(
            TrustedProxies::parse("0.0.0.0/0")
                .unwrap()
                .contains(ip("8.8.8.8"))
        );
        assert!(TrustedProxies::parse("10.0.0.0/33").is_err());
        assert!(TrustedProxies::parse("proxy.local").is_err());
        assert!(TrustedProxies::parse(" , ").is_err());
    }

    #[test]
    fn client_from_header() {
        let t = TrustedProxies::parse("10.0.0.0/8").unwrap();
        // Not from a proxy: the header is ignored.
        assert_eq!(
            t.client_ip(ip("8.8.8.8"), ["1.1.1.1"].into_iter()),
            ip("8.8.8.8")
        );
        // From the proxy: the address it appended.
        assert_eq!(
            t.client_ip(ip("10.0.0.5"), ["1.1.1.1"].into_iter()),
            ip("1.1.1.1")
        );
        // A client-written entry on the left does not win.
        assert_eq!(
            t.client_ip(ip("10.0.0.5"), ["6.6.6.6, 2.2.2.2"].into_iter()),
            ip("2.2.2.2")
        );
        // Chained proxies, split over two headers.
        assert_eq!(
            t.client_ip(ip("10.0.0.5"), ["6.6.6.6, 2.2.2.2", "10.0.0.9"].into_iter()),
            ip("2.2.2.2")
        );
        // Ports and brackets.
        assert_eq!(
            t.client_ip(ip("10.0.0.5"), ["[2001:db8::1]:443"].into_iter()),
            ip("2001:db8::1")
        );
        assert_eq!(
            t.client_ip(ip("10.0.0.5"), ["3.3.3.3:80"].into_iter()),
            ip("3.3.3.3")
        );
        // Garbage: stay with the last vouched-for address.
        assert_eq!(
            t.client_ip(ip("10.0.0.5"), ["4.4.4.4, unknown, 10.0.0.7"].into_iter()),
            ip("10.0.0.7")
        );
        // No header: the proxy itself.
        assert_eq!(t.client_ip(ip("10.0.0.5"), [].into_iter()), ip("10.0.0.5"));
        // IPv4-mapped peer from a dual-stack listener.
        assert_eq!(
            t.client_ip(ip("::ffff:10.0.0.5"), ["5.5.5.5"].into_iter()),
            ip("5.5.5.5")
        );
    }
}
