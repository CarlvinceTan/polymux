use hyper::{Method, StatusCode, header};
use percent_encoding::percent_decode_str;

// ServeMux parity: every method and pattern Go's server registers, so unhandled
// requests answer with Go's own 405 Allow lists and plain 404 page.
pub(super) const ROUTES: &[(&str, &str)] = &[
    ("DELETE", "/agents/{id}"),
    ("DELETE", "/agents/{id}/routines/{routineID}"),
    ("DELETE", "/network/devices/{id}"),
    ("DELETE", "/plugins/{name}"),
    ("DELETE", "/providers/logins/{login}"),
    ("DELETE", "/providers/{id}"),
    ("DELETE", "/providers/{id}/connections/{connection}"),
    ("DELETE", "/sections/{id}"),
    ("DELETE", "/threads/{id}"),
    ("DELETE", "/vault/items/{id}"),
    ("GET", "/agents"),
    ("GET", "/agents/probe/mcp/status"),
    ("GET", "/agents/{id}"),
    ("GET", "/agents/{id}/configuration"),
    ("GET", "/agents/{id}/history/{peerID}"),
    ("GET", "/agents/{id}/mcp"),
    ("GET", "/agents/{id}/mcp/status"),
    ("GET", "/agents/{id}/proactivity"),
    ("GET", "/agents/{id}/routines"),
    ("GET", "/agents/{id}/routines/{routineID}/runs"),
    ("GET", "/attachments/{id}/content"),
    ("GET", "/attachments/{id}/thumbnail"),
    ("GET", "/client/requests"),
    ("GET", "/health"),
    ("GET", "/maintenance"),
    ("GET", "/mcp/servers"),
    ("GET", "/network"),
    ("GET", "/network/invite"),
    ("GET", "/network/move"),
    ("GET", "/network/peer/state"),
    ("GET", "/notifications"),
    ("GET", "/plugins"),
    ("GET", "/plugins/market"),
    ("GET", "/plugins/{name}/api/{path...}"),
    ("GET", "/plugins/{name}/settings"),
    ("GET", "/plugins/{name}/ui/{path...}"),
    ("GET", "/privacy"),
    ("GET", "/providers"),
    ("GET", "/providers/logins/{login}"),
    ("GET", "/providers/options"),
    ("GET", "/search"),
    ("GET", "/sections"),
    ("GET", "/settings"),
    ("GET", "/sidebar"),
    ("GET", "/sidebar/events"),
    ("GET", "/sidebar/sources/{source}"),
    ("GET", "/sidebar/stream"),
    ("GET", "/speech/live"),
    ("GET", "/threads"),
    ("GET", "/threads/{id}/activity/{seq}"),
    ("GET", "/threads/{id}/draft"),
    ("GET", "/threads/{id}/events"),
    ("GET", "/threads/{id}/messages"),
    ("GET", "/threads/{id}/search"),
    ("GET", "/threads/{id}/stream"),
    ("GET", "/threads/{id}/tool-runs"),
    ("GET", "/transports"),
    ("GET", "/vault"),
    ("GET", "/vault/browser"),
    ("GET", "/vault/items"),
    ("GET", "/vault/items/{id}"),
    ("GET", "/vault/sync"),
    ("PATCH", "/agents/{id}"),
    ("PATCH", "/agents/{id}/avatar"),
    ("PATCH", "/agents/{id}/configuration"),
    ("PATCH", "/agents/{id}/mcp/{name}"),
    ("PATCH", "/agents/{id}/proactivity"),
    ("PATCH", "/agents/{id}/routines/{routineID}"),
    ("PATCH", "/network"),
    ("PATCH", "/network/devices/self"),
    ("PATCH", "/network/devices/{id}"),
    ("PATCH", "/plugins/{name}"),
    ("PATCH", "/providers/{id}"),
    ("PATCH", "/providers/{id}/connections/{connection}"),
    ("PATCH", "/sections/{id}"),
    ("PATCH", "/settings"),
    ("PATCH", "/threads/{id}"),
    ("PATCH", "/threads/{id}/placement"),
    ("PATCH", "/threads/{id}/task"),
    ("POST", "/agents"),
    ("POST", "/agents/{id}/routines"),
    ("POST", "/attachments"),
    ("POST", "/client/requests/{id}"),
    ("POST", "/maintenance"),
    ("POST", "/mcp/servers"),
    ("POST", "/network/devices/{id}/allow"),
    ("POST", "/network/move"),
    ("POST", "/network/move/own"),
    ("POST", "/network/peer/address"),
    ("POST", "/network/peer/link"),
    ("POST", "/network/peer/move/abort"),
    ("POST", "/network/peer/move/check"),
    ("POST", "/network/peer/move/commit"),
    ("POST", "/network/peer/move/receive"),
    ("POST", "/network/peers"),
    ("POST", "/plugins"),
    ("POST", "/providers"),
    ("POST", "/providers/logins"),
    ("POST", "/providers/logins/{login}/answer"),
    ("POST", "/providers/{id}/connections"),
    ("POST", "/providers/{id}/test"),
    ("POST", "/sections"),
    ("POST", "/sidebar/import"),
    ("POST", "/sidebar/reorder"),
    ("POST", "/threads"),
    ("POST", "/threads/{id}/messages"),
    ("POST", "/threads/{id}/messages/{messageID}/answer"),
    ("POST", "/threads/{id}/messages/{messageID}/approval"),
    ("POST", "/threads/{id}/messages/{messageID}/credential"),
    ("POST", "/threads/{id}/read"),
    ("POST", "/threads/{id}/stop"),
    ("POST", "/threads/{id}/voice"),
    ("POST", "/triggers/{id}/events"),
    ("POST", "/vault/cards/{id}/import"),
    ("POST", "/vault/cards/{id}/save"),
    ("POST", "/vault/import"),
    ("POST", "/vault/items/{id}/fill"),
    ("PUT", "/client"),
    ("PUT", "/network/devices/{id}/vault-fill"),
    ("PUT", "/network/icon"),
    ("PUT", "/notifications/device"),
    ("PUT", "/plugins/layout"),
    ("PUT", "/plugins/{name}/settings"),
    ("PUT", "/providers/order"),
    ("PUT", "/providers/{id}/connections/{connection}/key"),
    ("PUT", "/threads/{id}/draft"),
    ("PUT", "/threads/{id}/messages/{messageID}/reaction"),
    ("PUT", "/vault/browser"),
    ("PUT", "/vault/items/{id}"),
    ("PUT", "/vault/sync"),
];

pub(super) enum Lookup {
    // No pattern matches: ServeMux answers with its plain 404 page.
    Absent,
    // A pattern matches but not this method: 405 with the Allow list.
    Disallowed(&'static str),
    Registered,
}

pub(super) fn lookup(method: &Method, path: &str) -> Lookup {
    // ServeMux matches the unescaped path and retries the escaped one when
    // nothing matches, so an escaped slash stays inside one segment.
    let decoded = percent_decode_str(path)
        .decode_utf8()
        .unwrap_or(std::borrow::Cow::Borrowed(path));
    for (index, candidate) in [&*decoded, path].into_iter().enumerate() {
        if index == 1 && candidate == &*decoded {
            continue;
        }
        let mut methods: Vec<&'static str> = Vec::new();
        for (route, pattern) in ROUTES {
            if !matches(pattern, candidate) || methods.contains(route) {
                continue;
            }
            methods.push(route);
        }
        if methods.is_empty() {
            continue;
        }
        methods.sort_unstable();
        let name = method.as_str();
        // ServeMux routes HEAD to GET handlers but keeps OPTIONS unregistered
        // unless a pattern names it, so OPTIONS always lands in the 405 side.
        let known = methods.iter().any(|route| *route == name)
            || name == "HEAD" && methods.contains(&"GET");
        if known {
            return Lookup::Registered;
        }
        let allow = allow_list(&methods);
        return Lookup::Disallowed(leak(allow));
    }
    Lookup::Absent
}

fn allow_list(methods: &[&'static str]) -> String {
    let mut list: Vec<&str> = methods.to_vec();
    if list.contains(&"GET") && !list.contains(&"HEAD") {
        list.push("HEAD");
    }
    list.sort_unstable();
    list.join(", ")
}

fn leak(list: String) -> &'static str {
    Box::leak(list.into_boxed_str())
}

// ServeMux segment match: {name} takes one non-empty segment, {name...} the
// trailing remainder of at least one byte, and every other segment must match
// literally.
fn matches(pattern: &str, path: &str) -> bool {
    let wanted: Vec<&str> = pattern.split('/').collect();
    let given: Vec<&str> = path.split('/').collect();
    for (index, segment) in wanted.iter().enumerate() {
        let Some(name) = segment.strip_prefix('{').filter(|name| name.ends_with('}')) else {
            if given.get(index) != Some(segment) {
                return false;
            }
            continue;
        };
        if name.ends_with("...}") {
            return given.len() > index && !(given.len() == index + 1 && given[index].is_empty());
        }
        if given.get(index).is_none_or(|value| value.is_empty()) {
            return false;
        }
    }
    wanted.len() == given.len()
}

pub(super) fn refuse(lookup: Lookup) -> Option<crate::Response<crate::Body>> {
    match lookup {
        Lookup::Registered => None,
        Lookup::Absent => Some(crate::response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            crate::full("404 page not found\n"),
        )),
        Lookup::Disallowed(allow) => {
            let mut reply = crate::response(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                crate::full("Method Not Allowed\n"),
            );
            reply
                .headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static(allow));
            Some(reply)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_method_gets_the_registered_allow_list() {
        assert!(matches!(
            lookup(&Method::PUT, "/agents"),
            Lookup::Disallowed("GET, HEAD, POST")
        ));
        assert!(matches!(
            lookup(&Method::GET, "/threads/assistant"),
            Lookup::Disallowed("DELETE, PATCH")
        ));
        assert!(matches!(
            lookup(&Method::DELETE, "/threads/assistant/draft"),
            Lookup::Disallowed("GET, HEAD, PUT")
        ));
        // Go never registers OPTIONS on its own: an OPTIONS request to a
        // registered path is a method mismatch like any other.
        assert!(matches!(
            lookup(&Method::OPTIONS, "/agents"),
            Lookup::Disallowed("GET, HEAD, POST")
        ));
    }

    #[test]
    fn registered_paths_and_methods_pass_through() {
        assert!(matches!(
            lookup(&Method::GET, "/agents"),
            Lookup::Registered
        ));
        assert!(matches!(
            lookup(&Method::HEAD, "/agents"),
            Lookup::Registered
        ));
        assert!(matches!(
            lookup(&Method::OPTIONS, "/threads/assistant/messages"),
            Lookup::Disallowed("GET, HEAD, POST")
        ));
        assert!(matches!(
            lookup(&Method::GET, "/agents/assistant/mcp/status"),
            Lookup::Registered
        ));
        assert!(matches!(
            lookup(&Method::GET, "/agents/probe/mcp/status"),
            Lookup::Registered
        ));
        assert!(matches!(
            lookup(&Method::GET, "/plugins/p1/ui/deep/path"),
            Lookup::Registered
        ));
    }

    #[test]
    fn unregistered_paths_are_plain_not_found() {
        assert!(matches!(
            lookup(&Method::GET, "/sidebar/sources"),
            Lookup::Absent
        ));
        assert!(matches!(
            lookup(&Method::GET, "/plugins/p1/api/"),
            Lookup::Absent
        ));
        assert!(matches!(
            lookup(&Method::GET, "/agents/custom%2Fchild"),
            Lookup::Registered
        ));
        assert!(matches!(lookup(&Method::GET, "/"), Lookup::Absent));
        assert!(matches!(lookup(&Method::GET, "/agents/"), Lookup::Absent));
    }
}
