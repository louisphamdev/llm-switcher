//! The listener is a proxy that every local process can reach, so it refuses a local destination.
//! The test runs on resolved addresses, never on a spelling.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub struct Refusal {
    pub status: u16,
    pub reason: String,
}

fn in_v4(ip: Ipv4Addr, prefix: [u8; 4], bits: u32) -> bool {
    let mask = u32::MAX << (32 - bits);
    u32::from(ip) & mask == u32::from(Ipv4Addr::from(prefix)) & mask
}

/// Loopback, unspecified, private, link-local, shared (cloud metadata lives in both), benchmark and
/// IETF ranges, and the IPv6 forms that carry such an IPv4 address.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => [
            ([0, 0, 0, 0], 8),
            ([127, 0, 0, 0], 8),
            ([10, 0, 0, 0], 8),
            ([172, 16, 0, 0], 12),
            ([192, 168, 0, 0], 16),
            ([169, 254, 0, 0], 16),
            ([100, 64, 0, 0], 10),
            ([198, 18, 0, 0], 15),
            ([192, 0, 0, 0], 24),
        ]
        .into_iter()
        .any(|(prefix, bits)| in_v4(v4, prefix, bits)),
        IpAddr::V6(v6) => {
            let b = v6.octets();
            if v6.is_unspecified() || v6.is_loopback() || b[0] & 0xfe == 0xfc || (b[0] == 0xfe && b[1] & 0xc0 == 0x80) {
                return true;
            }
            let v4 = |i: usize| IpAddr::V4(Ipv4Addr::new(b[i], b[i + 1], b[i + 2], b[i + 3]));
            let mapped = b[..10] == [0; 10] && b[10..12] == [0xff, 0xff];
            let nat64 = b[..4] == [0, 0x64, 0xff, 0x9b] && b[4..12] == [0; 8];
            if mapped || nat64 {
                is_local(v4(12))
            } else {
                b[..2] == [0x20, 0x02] && is_local(v4(2))
            }
        }
    }
}

/// Resolves once. The caller connects to the returned addresses, because a second lookup could
/// answer with a local one. Every answer must be public.
pub async fn check(host: &str, port: u16) -> Result<Vec<SocketAddr>, Refusal> {
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if bare.is_empty() {
        return Err(Refusal { status: 403, reason: "no host".into() });
    }
    let answers: Vec<SocketAddr> = tokio::net::lookup_host((bare, port))
        .await
        .map_err(|e| Refusal { status: 502, reason: format!("cannot resolve: {e}") })?
        .collect();
    verdict(answers)
}

fn verdict(answers: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, Refusal> {
    let local = answers.iter().find(|a| is_local(a.ip())).map(|a| a.ip().to_string());
    if local.is_some() || answers.is_empty() {
        let shown = local.unwrap_or_else(|| "(none)".into());
        return Err(Refusal { status: 403, reason: format!("resolves to local address {shown}") });
    }
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ranges_are_refused_and_their_public_neighbours_are_not() {
        for a in [
            "127.0.0.1", "127.255.0.9", "0.0.0.0", "::1", "::", "::ffff:127.0.0.1", "::ffff:10.1.2.3", "10.0.0.5",
            "192.168.1.10", "172.16.0.1", "172.31.255.254", "169.254.169.254", "fe80::1", "fd00::1", "100.100.100.200",
            "100.64.0.1", "198.18.0.1", "192.0.0.8", "64:ff9b::a9fe:a9fe", "64:ff9b::10.0.0.5", "2002:7f00:1::1", "2002:c0a8:0101::",
        ] {
            assert!(is_local(a.parse().unwrap()), "{a}");
        }
        for a in [
            "172.32.0.1", "11.0.0.1", "193.168.1.10", "8.8.8.8", "2606:4700::1111", "64:ff9b::808:808",
            "2002:0808:0808::1", "100.128.0.1", "::ffff:8.8.8.8",
        ] {
            assert!(!is_local(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn one_local_answer_refuses_the_whole_name() {
        let of = |list: &[&str]| verdict(list.iter().map(|a| SocketAddr::new(a.parse().unwrap(), 443)).collect());
        assert_eq!(of(&["93.184.216.34"]).ok().unwrap().len(), 1);
        assert!(of(&["93.184.216.34", "127.0.0.1"]).err().unwrap().reason.contains("local address 127.0.0.1"));
        assert_eq!(of(&[]).err().unwrap().status, 403);
    }
}
