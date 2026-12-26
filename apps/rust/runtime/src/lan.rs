//! Plain HTTP reaches only loopback and private-network hosts.
//!
//! A Settings provider may sit on a LAN or tailnet server, which is plain HTTP, but never on a public host. A name is
//! checked at connect time against every address it resolves to, so a public name cannot pass as a private one.
//! The client follows no redirect, so a private server cannot send a request on to a public one.

use anyhow::{ensure, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

type Lookup = dyn Fn(String) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send>>
    + Send
    + Sync;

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

/// Whether an address is loopback or on a private network: RFC 1918, link-local, IPv6 ULA or Tailscale's 100.64.0.0/10.
pub(crate) fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => private_v4(ip),
        IpAddr::V6(ip) => private_v6(ip),
    }
}

/// The addresses a name resolved to, or why plain HTTP may not use it: every one must be private.
pub(crate) fn vet(host: &str, addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>> {
    ensure!(!addrs.is_empty(), "provider host {host} did not resolve");
    ensure!(
        addrs.iter().all(|addr| private(addr.ip())),
        "{REFUSED}: {host} resolves to a public address"
    );
    Ok(addrs)
}

struct Vetting(Arc<Lookup>);

impl Resolve for Vetting {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let lookup = self.0.clone();
        Box::pin(async move {
            let addrs = lookup(host.clone()).await?;
            let addrs = vet(&host, addrs)?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn system_lookup() -> Arc<Lookup> {
    Arc::new(|host: String| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                (host.as_str(), 0).to_socket_addrs().map(Iterator::collect)
            })
            .await
            .map_err(std::io::Error::other)?
        })
    })
}

fn client_with(lookup: Arc<Lookup>) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .dns_resolver(Arc::new(Vetting(lookup)))
        .build()?)
}

/// A client for plain HTTP to a private host: no proxy, no redirect and a resolver that refuses a public address.
pub(crate) fn client() -> Result<reqwest::Client> {
    client_with(system_lookup())
}

/// Checks a plain-HTTP provider URL before any request: an address must be private, and a name is checked at connect.
pub(crate) fn check(host: &url::Host<&str>) -> Result<()> {
    match host {
        url::Host::Ipv4(ip) => ensure!(private_v4(*ip), "{REFUSED}"),
        url::Host::Ipv6(ip) => ensure!(private_v6(*ip), "{REFUSED}"),
        url::Host::Domain(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn private_networks_are_allowed() {
        for text in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.250",
            "169.254.9.9",
            "100.64.0.1",
            "100.127.255.255",
            "fd00::1",
            "fc12::1",
            "fe80::1",
            "::ffff:192.168.0.2",
        ] {
            assert!(private(ip(text)), "{text}");
        }
    }

    #[test]
    fn public_and_unusual_addresses_are_refused() {
        for text in [
            "8.8.8.8",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "192.169.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "2606:4700::1111",
            "::",
            "::ffff:8.8.8.8",
            "fec0::1",
        ] {
            assert!(!private(ip(text)), "{text}");
        }
    }

    #[test]
    fn a_literal_public_host_is_refused_before_any_request() {
        assert!(check(&url::Host::Ipv4("8.8.8.8".parse().unwrap())).is_err());
        assert!(check(&url::Host::Ipv4("100.64.0.7".parse().unwrap())).is_ok());
        assert!(check(&url::Host::Domain("llama.local")).is_ok());
    }

    #[test]
    fn a_name_resolving_to_a_public_address_is_refused() {
        let public: SocketAddr = "93.184.216.34:0".parse().unwrap();
        let home: SocketAddr = "192.168.1.9:0".parse().unwrap();
        let error = vet("sneaky.example", vec![home, public])
            .unwrap_err()
            .to_string();
        assert!(error.contains("public address"), "{error}");
        assert!(vet("nas.local", vec![home]).is_ok());
        assert!(vet("gone.local", vec![]).is_err());
    }

    async fn serve_once(reply: &'static str) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        port
    }

    fn fixed(addr: &'static str) -> Arc<Lookup> {
        Arc::new(move |_| Box::pin(async move { Ok(vec![addr.parse().unwrap()]) }))
    }

    #[tokio::test]
    async fn the_client_refuses_a_public_name_and_reaches_a_private_one() {
        let port =
            serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").await;
        let url = format!("http://nas.local:{port}/");
        let body = client_with(fixed("127.0.0.1:0"))
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(body.text().await.unwrap(), "ok");
        let refused = client_with(fixed("93.184.216.34:0"))
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();
        assert!(
            format!("{refused:?}").contains("public address"),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_redirect_to_a_public_host_is_not_followed() {
        let port = serve_once(
            "HTTP/1.1 302 Found\r\nlocation: http://public.example/v1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await;
        let url = format!("http://nas.local:{port}/");
        let reply = client_with(fixed("127.0.0.1:0"))
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 302);
        assert_eq!(reply.url().as_str(), url);
    }
}
