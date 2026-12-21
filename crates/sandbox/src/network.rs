//! ネットワーク接続先の許可表現です。
//!
//! bubblewrap のネットワーク名前空間は全許可か全拒否のため、v0.1 の OS レベル
//! 強制は既定で全拒否です。この型は設定と将来のプロキシが利用する許可リストです。

mod public_read;
pub use public_read::PublicRead;
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

pub(crate) fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_global_v4(v4),
            None => is_global_v6(v6),
        },
    }
}

fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || a >= 240)
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80
        || (first == 0x2001 && ip.segments()[1] == 0x0db8))
}

/// A reviewed shell request has no provider domain allowlist. Apply a
/// stricter public unicast filter on top of the shared egress baseline.
/// Reject translation and transition ranges rather than reclassifying
/// embedded addresses.
pub fn public_destination(ip: IpAddr) -> bool {
    if !is_global(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => !matches!(
            v4.octets(),
            [192, 0, 0, _] | [192, 88, 99, _] | [198, 18..=19, _, _]
        ),
        IpAddr::V6(v6) => {
            let [a, b, ..] = v6.segments();
            (a & 0xe000) == 0x2000
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x01ff) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

/// 接続を許可するホスト名の集合。
#[derive(Debug, Clone, Default)]
pub struct NetworkPolicy {
    hosts: HashSet<String>,
}

impl NetworkPolicy {
    pub fn deny_all() -> Self {
        Self::default()
    }

    pub fn providers_only() -> Self {
        Self::deny_all()
            .with_host("api.openai.com")
            .with_host("api.anthropic.com")
    }

    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.hosts.insert(host.into());
        self
    }

    pub fn is_allowed(&self, host: &str) -> bool {
        self.hosts.contains(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_destinations_must_be_global_unicast_without_embedded_addresses() {
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.1",
            "192.168.0.1",
            "100.64.1.2",
            "169.254.169.254",
            "192.0.0.9",
            "192.88.99.2",
            "203.0.113.10",
            "198.19.255.255",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:1.1.1.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
            "2001::a",
            "2002:7f00:1::1",
            "3fff:1::a",
        ] {
            assert!(!public_destination(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_destination(ip.parse().unwrap()), "{ip}");
        }
    }

    // Given: 全拒否方針 / When: 任意ホストを確認 / Then: 拒否される
    #[test]
    fn deny_all_rejects_hosts() {
        assert!(!NetworkPolicy::deny_all().is_allowed("api.openai.com"));
    }

    // Given: プロバイダ限定方針 / When: 既定ホストを確認 / Then: 二つだけ許可される
    #[test]
    fn providers_only_allows_known_hosts() {
        let policy = NetworkPolicy::providers_only();
        assert!(policy.is_allowed("api.openai.com"));
        assert!(policy.is_allowed("api.anthropic.com"));
        assert!(!policy.is_allowed("example.com"));
    }

    // Given: 追加ホスト / When: 許可状態を確認 / Then: 追加したホストが許可される
    #[test]
    fn with_host_adds_allowlist_entry() {
        assert!(
            NetworkPolicy::deny_all()
                .with_host("example.com")
                .is_allowed("example.com")
        );
    }
}
