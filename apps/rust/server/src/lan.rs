//! Go's `apps/server/cmd/polymux/lan.go`: which of this host's addresses a paired device
//! should dial and which ones Bonjour advertises.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub(crate) struct Interface {
    name: String,
    up: bool,
    loopback: bool,
    addrs: Vec<IpAddr>,
}

/// Every adapter with its addresses, as Go reads them on Windows.
#[cfg(windows)]
pub(crate) fn interfaces() -> Vec<Interface> {
    crate::sys::adapters()
        .into_iter()
        .map(|adapter| Interface {
            name: adapter.name,
            up: adapter.up,
            loopback: adapter.loopback,
            addrs: adapter.addrs,
        })
        .collect()
}

/// Every interface with its addresses, as `net.Interfaces` and `Addrs` report them.
#[cfg(unix)]
pub(crate) fn interfaces() -> Vec<Interface> {
    let mut list: Vec<Interface> = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list freed below; entries are read only before the free.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return list;
    }
    let mut at = head;
    while !at.is_null() {
        // SAFETY: `at` is a live node of the list getifaddrs returned.
        let entry = unsafe { &*at };
        at = entry.ifa_next;
        // SAFETY: ifa_name is a NUL-terminated string owned by the list.
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let flags = entry.ifa_flags as i32;
        let position = match list.iter().position(|known| known.name == name) {
            Some(position) => position,
            None => {
                list.push(Interface {
                    name,
                    up: flags & libc::IFF_UP != 0,
                    loopback: flags & libc::IFF_LOOPBACK != 0,
                    addrs: Vec::new(),
                });
                list.len() - 1
            }
        };
        if entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: the family field is valid for any sockaddr; the casts follow it.
        let ip = match i32::from(unsafe { (*entry.ifa_addr).sa_family }) {
            libc::AF_INET => {
                let raw = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
                Some(IpAddr::V4(Ipv4Addr::from(
                    raw.sin_addr.s_addr.to_ne_bytes(),
                )))
            }
            libc::AF_INET6 => {
                let raw = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in6) };
                Some(IpAddr::V6(Ipv6Addr::from(raw.sin6_addr.s6_addr)))
            }
            _ => None,
        };
        list[position].addrs.extend(ip);
    }
    // SAFETY: `head` came from getifaddrs and nothing borrows the list any more.
    unsafe { libc::freeifaddrs(head) };
    list
}

/// Go's `addressRank`: lower is better, 0 means not a LAN address and 6 a overlay network.
fn address_rank(ip: IpAddr) -> u8 {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            if a == 100 && (64..128).contains(&b) {
                6
            } else if a == 192 && b == 168 {
                1
            } else if a == 10 {
                2
            } else if a == 172 && (16..32).contains(&b) {
                3
            } else if a == 169 && b == 254 {
                5
            } else {
                0
            }
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            if seg[0] == 0xfd7a && seg[1] == 0x115c && seg[2] == 0xa1e0 {
                6
            } else if seg[0] & 0xfe00 == 0xfc00 {
                4
            } else if seg[0] & 0xffc0 == 0xfe80 {
                5
            } else {
                0
            }
        }
    }
}

/// Go's `interfaceRank`: physical links first, virtual and overlay ones last.
fn interface_rank(name: &str) -> u8 {
    const VIRTUAL: [&str; 10] = [
        "bridge",
        "docker",
        "vmnet",
        "utun",
        "vboxnet",
        "tailscale",
        "tun",
        "tap",
        "veth",
        "br-",
    ];
    if VIRTUAL.iter().any(|prefix| name.starts_with(prefix)) {
        2
    } else if ["en", "wlan", "eth"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        0
    } else {
        1
    }
}

/// Go's `lanFilter`.
fn filter(interfaces: &[Interface], route: &str, host: bool) -> Vec<String> {
    struct Candidate {
        address: String,
        name: String,
        rank: u8,
    }
    let mut candidates = Vec::new();
    for interface in interfaces {
        if !interface.up || interface.loopback || host && interface_rank(&interface.name) == 2 {
            continue;
        }
        for &ip in &interface.addrs {
            let ip = match ip {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
                v4 => v4,
            };
            let rank = address_rank(ip);
            if rank == 0 || ip.is_loopback() || host && rank == 6 {
                continue;
            }
            let address = match ip {
                IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80 => {
                    format!("{ip}%{}", interface.name)
                }
                _ => ip.to_string(),
            };
            candidates.push(Candidate {
                address,
                name: interface.name.clone(),
                rank,
            });
        }
    }
    candidates.sort_by(|a, b| {
        if host {
            let (first, second) = (a.name == route, b.name == route);
            if first != second {
                return second.cmp(&first);
            }
            let (first, second) = (interface_rank(&a.name), interface_rank(&b.name));
            if first != second {
                return first.cmp(&second);
            }
        }
        a.rank.cmp(&b.rank).then_with(|| a.address.cmp(&b.address))
    });
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.address.clone()))
        .map(|candidate| candidate.address)
        .collect()
}

/// Go's `lanAddrs`: every address worth advertising, best first.
pub(crate) fn lan_addrs() -> Vec<String> {
    filter(&interfaces(), "", false)
}

/// Go's `defaultRoute`: the interface the default route leaves by.
fn default_route() -> String {
    #[cfg(target_os = "linux")]
    {
        let data = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
        for line in data.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() > 3
                && fields[1] == "00000000"
                && u32::from_str_radix(fields[3], 16).is_ok_and(|flags| flags & 1 != 0)
            {
                return fields[0].to_owned();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let child = Command::new("/sbin/route")
            .args(["-n", "get", "default"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(200);
            let finished = loop {
                match child.try_wait() {
                    Ok(Some(_)) => break true,
                    Ok(None) if std::time::Instant::now() < end => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    _ => break false,
                }
            };
            if !finished {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
            let mut text = String::new();
            if let Some(mut out) = child.stdout.take() {
                let _ = out.read_to_string(&mut text);
            }
            let fields: Vec<&str> = text.split_whitespace().collect();
            for (at, field) in fields.iter().enumerate() {
                if *field == "interface:" && at + 1 < fields.len() {
                    return fields[at + 1].to_owned();
                }
            }
        }
    }
    String::new()
}

/// Go's `lanHost`: the address other devices dial, or loopback when there is none.
pub(crate) fn lan_host() -> String {
    filter(&interfaces(), &default_route(), true)
        .into_iter()
        .next()
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// Go's `advertisedIPs`: a specific bind advertises itself, an unspecified one every LAN address.
pub(crate) fn advertised_ips(bind: IpAddr, addrs: Vec<String>) -> Vec<String> {
    let addrs = if bind.is_unspecified() {
        addrs
    } else {
        vec![bind.to_string()]
    };
    addrs
        .into_iter()
        .filter_map(|address| {
            let ip: IpAddr = address.split('%').next()?.parse().ok()?;
            let ip = match ip {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
                v4 => v4,
            };
            let link_local = matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80);
            (!(link_local || address_rank(ip) == 6)).then(|| ip.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, up: bool, loopback: bool, addrs: &[&str]) -> Interface {
        Interface {
            name: name.to_owned(),
            up,
            loopback,
            addrs: addrs
                .iter()
                .map(|address| address.parse().expect("an address"))
                .collect(),
        }
    }

    fn up(name: &str, addrs: &[&str]) -> Interface {
        iface(name, true, false, addrs)
    }

    fn host(interfaces: &[Interface], route: &str) -> String {
        filter(interfaces, route, true)
            .into_iter()
            .next()
            .unwrap_or_else(|| "127.0.0.1".to_owned())
    }

    /// Go's `TestLANSelection`, case for case.
    #[test]
    fn selection_matches_go() {
        type Case = (
            &'static str,
            Vec<Interface>,
            &'static str,
            &'static str,
            Vec<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "loopback",
                vec![iface("lo0", true, true, &["127.0.0.1", "192.168.1.1"])],
                "",
                "127.0.0.1",
                vec![],
            ),
            (
                "public",
                vec![up("en0", &["8.8.8.8", "2001:4860::1"])],
                "",
                "127.0.0.1",
                vec![],
            ),
            (
                "docker versus LAN",
                vec![up("docker0", &["172.17.0.1"]), up("en0", &["192.168.1.5"])],
                "",
                "192.168.1.5",
                vec!["192.168.1.5", "172.17.0.1"],
            ),
            (
                "tailscale only",
                vec![up("en0", &["100.64.0.5", "fd7a:115c:a1e0::1"])],
                "",
                "127.0.0.1",
                vec!["100.64.0.5", "fd7a:115c:a1e0::1"],
            ),
            (
                "address ranking",
                vec![up(
                    "en0",
                    &[
                        "fe80::1",
                        "fd00::1",
                        "172.16.0.1",
                        "10.0.0.1",
                        "192.168.0.1",
                    ],
                )],
                "",
                "192.168.0.1",
                vec![
                    "192.168.0.1",
                    "10.0.0.1",
                    "172.16.0.1",
                    "fd00::1",
                    "fe80::1%en0",
                ],
            ),
            (
                "default route",
                vec![up("en0", &["192.168.0.1"]), up("eth0", &["10.0.0.1"])],
                "eth0",
                "10.0.0.1",
                vec!["192.168.0.1", "10.0.0.1"],
            ),
            (
                "virtual route skipped",
                vec![up("utun0", &["192.168.0.1"]), up("en0", &["10.0.0.1"])],
                "utun0",
                "10.0.0.1",
                vec!["192.168.0.1", "10.0.0.1"],
            ),
            (
                "physical preference",
                vec![up("other0", &["192.168.0.1"]), up("wlan0", &["10.0.0.1"])],
                "",
                "10.0.0.1",
                vec!["192.168.0.1", "10.0.0.1"],
            ),
            (
                "down interface",
                vec![iface("en0", false, false, &["192.168.0.1"])],
                "",
                "127.0.0.1",
                vec![],
            ),
        ];
        for (name, interfaces, route, want, hints) in cases {
            assert_eq!(host(&interfaces, route), want, "{name}: host");
            assert_eq!(filter(&interfaces, "", false), hints, "{name}: hints");
        }
    }

    /// Go's `TestAdvertisedIPs`.
    #[test]
    fn advertised_addresses_match_go() {
        let addrs = || {
            [
                "192.168.1.5",
                "fd00::1",
                "100.64.0.5",
                "fd7a:115c:a1e0::1",
                "fe80::1%en0",
                "fe80::2",
                "invalid",
            ]
            .map(str::to_owned)
            .to_vec()
        };
        let bind = |text: &str| text.parse::<IpAddr>().expect("a bind address");
        assert_eq!(
            advertised_ips(bind("0.0.0.0"), addrs()),
            ["192.168.1.5", "fd00::1"]
        );
        assert_eq!(
            advertised_ips(bind("192.168.1.8"), addrs()),
            ["192.168.1.8"]
        );
        assert_eq!(advertised_ips(bind("fd00::2"), addrs()), ["fd00::2"]);
        assert!(advertised_ips(bind("100.64.0.5"), addrs()).is_empty());
        assert!(advertised_ips(bind("fe80::1"), addrs()).is_empty());
        let filtered = ["100.64.0.5", "fd7a:115c:a1e0::1", "fe80::1%en0"]
            .map(str::to_owned)
            .to_vec();
        assert!(advertised_ips(bind("0.0.0.0"), filtered).is_empty());
        assert!(advertised_ips(bind("0.0.0.0"), Vec::new()).is_empty());
    }

    /// This machine's own addresses, ranked and never loopback, as Go's `TestLANAddrs` asks.
    #[test]
    fn live_addresses_are_ranked_lan_addresses() {
        let addrs = lan_addrs();
        let ranks: Vec<u8> = addrs
            .iter()
            .map(|address| address_rank(address.split('%').next().unwrap().parse().unwrap()))
            .collect();
        assert!(ranks.windows(2).all(|pair| pair[0] <= pair[1]), "{addrs:?}");
        assert!(ranks.iter().all(|rank| *rank != 0), "{addrs:?}");
    }
}
