//! Plain HTTP reaches only loopback and private-network hosts. The worker enforces it again at connect time.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

const REFUSED: &str = "plain HTTP is allowed only to loopback and private-network hosts";

fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || (a == 100 && (64..128).contains(&b))
}

fn private_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return private_v4(mapped);
    }
    let first = ip.segments()[0];
    ip.is_loopback() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
}

/// Loopback, RFC 1918, link-local, IPv6 ULA or Tailscale's 100.64.0.0/10.
pub(crate) fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => private_v4(ip),
        IpAddr::V6(ip) => private_v6(ip),
    }
}

/// Whether a plain-HTTP host is private, resolving a name and requiring every address to be.
pub(crate) fn allowed(
    host: &str,
    resolve: impl Fn(&str) -> std::io::Result<Vec<IpAddr>>,
) -> Result<(), String> {
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = match literal.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => resolve(host).map_err(|_| format!("provider host {host} did not resolve"))?,
    };
    if addrs.is_empty() {
        return Err(format!("provider host {host} did not resolve"));
    }
    if addrs.iter().all(|ip| private(*ip)) {
        return Ok(());
    }
    Err(format!("{REFUSED}: {host} is a public address"))
}

/// As `allowed`, resolving through the system.
pub(crate) fn check(host: &str) -> Result<(), String> {
    allowed(host, |name| {
        Ok((name, 0).to_socket_addrs()?.map(|addr| addr.ip()).collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(ips: &'static [&'static str]) -> impl Fn(&str) -> std::io::Result<Vec<IpAddr>> {
        move |_| Ok(ips.iter().map(|ip| ip.parse().unwrap()).collect())
    }

    #[test]
    fn private_hosts_are_allowed() {
        for host in [
            "127.0.0.1",
            "10.0.0.5",
            "172.20.1.1",
            "192.168.1.250",
            "169.254.1.1",
            "100.79.157.110",
            "[fd12::1]",
            "fe80::1",
        ] {
            assert!(allowed(host, named(&[])).is_ok(), "{host}");
        }
        assert!(allowed("nas.local", named(&["192.168.1.9"])).is_ok());
        assert!(allowed("llama", named(&["100.64.0.7", "fd00::7"])).is_ok());
    }

    #[test]
    fn public_hosts_are_refused_with_a_clear_error() {
        for host in [
            "8.8.8.8",
            "100.128.0.1",
            "172.32.0.1",
            "[2606:4700::1111]",
            "::ffff:8.8.8.8",
        ] {
            let error = allowed(host, named(&[])).unwrap_err();
            assert!(
                error.contains("loopback and private-network hosts"),
                "{host}: {error}"
            );
        }
    }

    #[test]
    fn a_name_resolving_to_a_public_address_is_refused() {
        assert!(allowed("sneaky.example", named(&["93.184.216.34"])).is_err());
        assert!(allowed("mixed.local", named(&["192.168.1.9", "93.184.216.34"])).is_err());
        assert!(allowed("gone.local", named(&[])).is_err());
        assert!(allowed("down.local", |_| Err(std::io::ErrorKind::NotFound.into())).is_err());
    }
}
