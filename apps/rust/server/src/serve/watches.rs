//! Go's `watch.go`: polls due HTTP content watches, bounds and normalises what
//! they return, and records the reading so a changed watch wakes its bot.
use super::{Http, Result};
use html5ever::{ParseOpts, parse_document, tendril::TendrilSink};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinSet};

const LIMIT: usize = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(10);
const CONCURRENCY: usize = 4;

/// Polls due watches every fifteen seconds while the server runs.
pub(super) async fn run(http: Arc<Http>, mut stop: watch::Receiver<bool>) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.tick().await;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        check(&http).await;
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
            _ = tick.tick() => {}
        }
    }
}

/// One poll pass, holding admission so a drain waits for its fetches.
async fn check(http: &Http) {
    // A sealed or draining server starts no new watch fetches.
    let permit = match http.maintenance.as_ref() {
        Some(maintenance) => maintenance.admit(),
        None => None,
    };
    if http.maintenance.is_some() && permit.is_none() {
        return;
    }
    let now = now_seconds();
    let due = {
        let store = http.state.lock().unwrap();
        store.due_watches(now)
    };
    let due = match due {
        Ok(due) => due,
        Err(error) => {
            eprintln!("read content watches: {error}");
            return;
        }
    };
    let mut queue = due.into_iter();
    loop {
        let batch: Vec<_> = queue.by_ref().take(CONCURRENCY).collect();
        if batch.is_empty() {
            break;
        }
        let mut tasks = JoinSet::new();
        for routine in batch {
            tasks.spawn(async move {
                let (content, error) = read(&routine).await;
                (routine, content, error)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let Ok((routine, content, error)) = joined else {
                continue;
            };
            let mut store = http.state.lock().unwrap();
            if let Err(error) =
                store.check_watch(&routine, content.as_deref(), error.as_deref(), now)
            {
                eprintln!("save content watch: {error}");
            }
        }
    }
}

/// Fetches one watch and normalises it to the text a change is compared over.
async fn read(watch: &polymux_store::DueWatch) -> (Option<String>, Option<String>) {
    let Some(data) = watch.watch.as_ref() else {
        return (None, Some("invalid watch URL".to_owned()));
    };
    let public = !local(&data.url).await;
    let Ok(client) = client(public) else {
        return (None, Some("watch request failed".to_owned()));
    };
    let mut response = match client
        .get(&data.url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/html, text/plain",
        )
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return (None, Some("watch request failed".to_owned())),
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return (None, Some(format!("watch returned HTTP {status}")));
    }
    let kind = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let large = || Some("watch response must be UTF-8 and at most 1 MiB".to_owned());
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > LIMIT {
                    return (None, large());
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return (None, Some("watch response could not be read".to_owned())),
        }
    }
    let Ok(text) = String::from_utf8(body.clone()) else {
        return (None, large());
    };
    let pointers = data.pointers.as_deref().unwrap_or_default();
    if !pointers.is_empty() || kind.contains("json") || json_valid(&body) {
        return match watch_json(&body, pointers) {
            Ok(text) => (Some(text), None),
            Err(error) => (None, Some(error)),
        };
    }
    if kind.contains("html") {
        return (Some(html_text(&text)), None);
    }
    if !kind.is_empty() && !kind.starts_with("text/") {
        return (
            None,
            Some("watch response must be JSON, HTML, or text".to_owned()),
        );
    }
    (Some(fields(&text)), None)
}

/// Selects JSON pointers or the whole document, bounded to 1 MiB.
fn watch_json(body: &[u8], pointers: &[String]) -> std::result::Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "watch response is not valid JSON".to_owned())?;
    let selected = if pointers.is_empty() {
        value
    } else {
        let mut map = serde_json::Map::new();
        for pointer in pointers {
            let (item, present) = json_pointer(&value, pointer);
            map.insert(
                pointer.clone(),
                serde_json::json!({"present": present, "value": item}),
            );
        }
        serde_json::Value::Object(map)
    };
    let data = serde_json::to_string(&selected).unwrap_or_default();
    if data.len() > LIMIT {
        return Err("selected watch content exceeds 1 MiB".to_owned());
    }
    Ok(data)
}

/// RFC 6901 pointer selection, matching Go's `jsonPointer`.
fn json_pointer(value: &serde_json::Value, pointer: &str) -> (serde_json::Value, bool) {
    let missing = || (serde_json::Value::Null, false);
    if pointer.is_empty() {
        return (value.clone(), true);
    }
    let mut current = value;
    for token in pointer.strip_prefix('/').unwrap_or(pointer).split('/') {
        let token = token.replace("~1", "/").replace("~0", "~");
        match current {
            serde_json::Value::Object(map) => match map.get(&token) {
                Some(item) => current = item,
                None => return missing(),
            },
            serde_json::Value::Array(items) => {
                if token.is_empty() || token.bytes().any(|byte| !byte.is_ascii_digit()) {
                    return missing();
                }
                if token.len() > 1 && token.starts_with('0') {
                    return missing();
                }
                let Ok(index) = token.parse::<usize>() else {
                    return missing();
                };
                match items.get(index) {
                    Some(item) => current = item,
                    None => return missing(),
                }
            }
            _ => return missing(),
        }
    }
    (current.clone(), true)
}

/// Extracts visible text from HTML, skipping script, style, noscript and template.
fn html_text(body: &str) -> String {
    let dom = parse_document(RcDom::default(), ParseOpts::default()).one(body);
    let mut out = String::new();
    let mut stack: Vec<Handle> = dom.document.children.borrow().clone();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if let NodeData::Element { name, .. } = &node.data {
            if matches!(
                name.local.as_ref(),
                "script" | "style" | "noscript" | "template"
            ) {
                continue;
            }
        }
        if let NodeData::Text { contents } = &node.data {
            out.push_str(&contents.borrow());
            out.push(' ');
        }
        let children: Vec<Handle> = node.children.borrow().clone();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    fields(&out)
}

fn fields(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn json_valid(body: &[u8]) -> bool {
    let mut stream = serde_json::Deserializer::from_slice(body);
    let value: std::result::Result<serde_json::Value, _> =
        serde::Deserialize::deserialize(&mut stream);
    value.is_ok() && stream.end().is_ok()
}

/// Whether a watch URL names a local service, by address or by DNS.
async fn local(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return !public_ip(ip);
    }
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    match tokio::net::lookup_host((host, port)).await {
        Ok(addrs) => addrs.into_iter().any(|addr| !public_ip(addr.ip())),
        Err(_) => false,
    }
}

/// Go's `publicIP`: not loopback, private, link-local, unspecified, multicast or
/// a Tailscale carrier-NAT peer (100.64.0.0/10).
fn public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            let carrier = octets[0] == 100 && (64..128).contains(&octets[1]);
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_broadcast()
                || carrier)
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            let unique = segments[0] & 0xfe00 == 0xfc00;
            let link = segments[0] & 0xffc0 == 0xfe80;
            let mapped = ip
                .to_ipv4_mapped()
                .is_some_and(|v4| !public_ip(IpAddr::V4(v4)));
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || unique
                || link
                || mapped)
        }
    }
}

/// A client that follows redirects only where the watched URL could reach them.
fn client(public_only: bool) -> std::result::Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .connect_timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let first = attempt.previous().first().cloned();
            let target = attempt.url().clone();
            let supported = attempt.previous().len() < 5
                && target.username().is_empty()
                && matches!(target.scheme(), "http" | "https");
            let local = match first {
                _ if public_only => true,
                Some(first) => first.host_str() == target.host_str(),
                None => true,
            };
            if supported && local {
                attempt.follow()
            } else {
                attempt.error("unsupported watch redirect")
            }
        }));
    builder = if public_only {
        builder.dns_resolver(Arc::new(PublicOnly))
    } else {
        builder.dns_resolver(Arc::new(Anywhere))
    };
    builder.build()
}

/// Resolves a public watch's host and refuses any answer a local URL could reach.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs = Anywhere.resolve(name).await?;
            let kept: Vec<_> = addrs.collect();
            if kept.is_empty() || kept.iter().any(|addr| !public_ip(addr.ip())) {
                return Err("watch redirect reached a local address".into());
            }
            Ok(Box::new(kept.into_iter()) as Addrs)
        })
    }
}

/// The system resolver, for a local watch or a service the user trusts.
struct Anywhere;

impl Resolve for Anywhere {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            Ok(Box::new(addrs.collect::<Vec<_>>().into_iter()) as Addrs)
        })
    }
}

fn now_seconds() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_pointers_follow_rfc6901() {
        let value: serde_json::Value =
            serde_json::from_str(r#"{"price":80,"items":[{"status":"ok"}],"a/b":1,"m~n":2}"#)
                .unwrap();
        assert_eq!(json_pointer(&value, ""), (value.clone(), true));
        assert_eq!(
            json_pointer(&value, "/price"),
            (serde_json::json!(80), true)
        );
        assert_eq!(
            json_pointer(&value, "/items/0/status"),
            (serde_json::json!("ok"), true)
        );
        // Missing fields and bad array indices report absence.
        assert_eq!(
            json_pointer(&value, "/missing"),
            (serde_json::Value::Null, false)
        );
        assert_eq!(
            json_pointer(&value, "/items/x"),
            (serde_json::Value::Null, false)
        );
        assert_eq!(
            json_pointer(&value, "/items/01"),
            (serde_json::Value::Null, false)
        );
        assert_eq!(
            json_pointer(&value, "/items/9"),
            (serde_json::Value::Null, false)
        );
        // ~1 is "/" and ~0 is "~" after splitting.
        assert_eq!(json_pointer(&value, "/a~1b"), (serde_json::json!(1), true));
        assert_eq!(json_pointer(&value, "/m~0n"), (serde_json::json!(2), true));
    }

    #[test]
    fn watch_json_selects_only_the_named_pointers() {
        let body = br#"{"price":80,"fetchedAt":"now","items":[1,2]}"#;
        let all = watch_json(body, &[]).unwrap();
        assert!(all.contains("fetchedAt"));
        let selected = watch_json(body, &["/price".to_owned(), "/missing".to_owned()]).unwrap();
        assert_eq!(
            selected,
            "{\"/price\":{\"present\":true,\"value\":80},\"/missing\":{\"present\":false,\"value\":null}}"
        );
        assert!(watch_json(b"not json", &[]).is_err());
    }

    #[test]
    fn html_text_skips_scripts_and_styles() {
        let text = html_text(
            "<html><head><style>.a{}</style></head><body><h1>Plum</h1>\
             <script>alert('x')</script><noscript>off</noscript><template>t</template>\
             <p>Ripe now.</p></body></html>",
        );
        assert_eq!(text, "Plum Ripe now.");
        assert!(!text.contains("alert") && !text.contains("off") && !text.contains(".a"));
    }

    #[test]
    fn public_ips_exclude_local_ranges() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip} should be local");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700::1111"] {
            assert!(public_ip(ip.parse().unwrap()), "{ip} should be public");
        }
    }

    #[test]
    fn text_watches_collapse_whitespace() {
        assert_eq!(fields(" a \n b\t c "), "a b c");
    }
}
