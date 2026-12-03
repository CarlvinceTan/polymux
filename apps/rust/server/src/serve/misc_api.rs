use crate::{Body, State, fail, read};
use hyper::{HeaderMap, Method, StatusCode, Uri, header};
use polymux_providers::Keychain;
use serde_json::Value;
use std::path::Path;

// Go's activityObject, thread search gate, speech/live and vault status:
// the single reads that answer fully without the runtime slices.
pub(super) fn reply(
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    state: &State,
    settings: &polymux_settings::Store,
    key_dir: &Path,
    data: &Path,
) -> Option<hyper::Response<Body>> {
    let path = uri.path();
    let parts: Vec<_> = path.split('/').collect();
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let query = |name: &str| {
        uri.query().map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default()
        })
    };
    let decoded = |value: &str| {
        percent_encoding::percent_decode_str(value)
            .decode_utf8()
            .map(|value| value.into_owned())
            .unwrap_or_else(|_| value.to_owned())
    };
    let reply = match parts.as_slice() {
        ["", "threads", id, "activity", seq] => activity(state, &decoded(id), seq),
        ["", "threads", id, "search"] => thread_search(state, &decoded(id), query("q")),
        ["", "speech", "live"] => speech_live(headers, settings, key_dir),
        ["", "vault"] => vault(data),
        _ => return None,
    };
    Some(reply)
}

fn activity(state: &State, thread: &str, raw: &str) -> hyper::Response<Body> {
    let Ok(seq) = raw.parse::<i64>() else {
        return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid activity.");
    };
    if seq < 1 {
        return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid activity.");
    }
    let data = match state.lock().unwrap().event_after(thread, seq - 1) {
        Ok(Some(data)) => data,
        Ok(None) => return missing("Activity is no longer available."),
        Err(_) => return server_error(),
    };
    let Ok(event) = serde_json::from_str::<Value>(&data) else {
        return server_error();
    };
    let payload = event.get("payload").filter(|value| value.is_object());
    if event.get("seq").and_then(Value::as_i64) != Some(seq)
        || event.get("type").and_then(Value::as_str) != Some("activity")
        || payload.is_none()
    {
        return missing("Activity is no longer available.");
    }
    let payload = payload.expect("checked above");
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let object = payload
        .get("objectID")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = if kind.starts_with("memory.") {
        // The Rust serve has no memory store yet, so no document is ever found.
        if event.get("agentID").and_then(Value::as_str).is_none() {
            return missing("Memory is no longer available.");
        }
        String::new()
    } else if kind.starts_with("skill.") {
        let path = Path::new(object);
        if !path.is_absolute() || path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            return missing("Skill is no longer available.");
        }
        let mut buffer = Vec::new();
        use std::io::Read;
        let read =
            std::fs::File::open(path).map(|file| file.take(65537).read_to_end(&mut buffer).is_ok());
        match read {
            Err(_) => return missing("Skill is no longer available."),
            Ok(false) => return server_error(),
            Ok(true) if buffer.len() > 65536 => {
                return fail(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "size",
                    "Skill is too large to display.",
                );
            }
            Ok(true) => {}
        }
        String::from_utf8_lossy(&buffer).into_owned()
    } else if kind.starts_with("subagent.") {
        let rows = match state.lock().unwrap().child_messages(object) {
            Ok(rows) => rows,
            Err(_) => return server_error(),
        };
        let parts: Result<Vec<String>, ()> = rows
            .iter()
            .map(|data| {
                serde_json::from_str::<Value>(data)
                    .map(|message| message_text(&message))
                    .map_err(|_| ())
            })
            .collect();
        match parts {
            Ok(parts) => parts.join("\n\n"),
            Err(_) => return server_error(),
        }
    } else {
        return fail(
            StatusCode::BAD_REQUEST,
            "kind",
            "This activity has no document.",
        );
    };
    let title = payload
        .get("objectLabel")
        .and_then(Value::as_str)
        .unwrap_or_default();
    read::json_reply(serde_json::json!({ "title": title, "text": text }).to_string())
}

// message_text mirrors store.Text: text parts, then attachment names and extracted text.
fn message_text(message: &Value) -> String {
    let mut parts = Vec::new();
    for part in message
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(text) = part.get("text").filter(|text| !text.is_null()) {
            parts.push(text.as_str().unwrap_or_default().to_owned());
        }
        if let Some(attachment) = part.get("attachment").filter(|value| !value.is_null()) {
            parts.push(
                attachment
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            );
            if let Some(text) = attachment
                .get("extractedText")
                .filter(|value| !value.is_null())
            {
                parts.push(text.as_str().unwrap_or_default().to_owned());
            }
        }
    }
    parts.join("\n")
}

fn thread_search(state: &State, id: &str, query: Option<String>) -> hyper::Response<Body> {
    let found = {
        let store = state.lock().unwrap();
        store.thread(id)
    };
    match found {
        Ok(Some(_)) => {}
        Ok(None) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => return server_error(),
    }
    let query = query.unwrap_or_default().trim().to_owned();
    if query.len() > 2048 {
        return fail(
            StatusCode::BAD_REQUEST,
            "query",
            "Search query is too long.",
        );
    }
    // The Rust serve runs no index builder, so no thread has indexed content.
    read::json_reply("[]".to_owned())
}

fn speech_live(
    headers: &HeaderMap,
    settings: &polymux_settings::Store,
    key_dir: &Path,
) -> hyper::Response<Body> {
    if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
        return fail(
            StatusCode::FORBIDDEN,
            "native_only",
            "Use the Polymux app to manage settings and speech.",
        );
    }
    let snapshot = settings.snapshot();
    let key = speech_key(
        settings,
        &Keychain::new(key_dir.to_path_buf()),
        &snapshot.live_provider,
    );
    if key.is_empty() {
        return fail(
            StatusCode::CONFLICT,
            "missing_key",
            "Add an API key for this voice provider in Providers.",
        );
    }
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    if !upgrade {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Open a speech WebSocket.",
        );
    }
    // Relaying live audio waits for the speech slice.
    server_error()
}

// speech_key mirrors Server.speechKey: the first stored key of a connected
// provider whose type is the live voice provider.
fn speech_key(settings: &polymux_settings::Store, keys: &Keychain, provider: &str) -> String {
    for setting in settings.providers() {
        if setting.kind != provider {
            continue;
        }
        for connection in polymux_providers::active(&setting).into_iter().flatten() {
            if let Ok(found) = keys.get_scoped(&connection.id)
                && !found.is_empty()
            {
                return String::from_utf8_lossy(&found).into_owned();
            }
        }
    }
    String::new()
}

fn vault(data: &Path) -> hyper::Response<Body> {
    let created = data
        .join("vault")
        .join("vault.kdbx")
        .metadata()
        .is_ok_and(|meta| meta.is_file());
    // Opening a KDBX vault waits for the vault slice, so an existing vault
    // reports unavailable, the state Go shows when it cannot open it.
    let protection = if cfg!(target_os = "macos") {
        "keychain"
    } else {
        "owner-only file"
    };
    read::json_reply(
        serde_json::json!({
            "created": created,
            "available": false,
            "protection": protection,
        })
        .to_string(),
    )
}

fn missing(message: &str) -> hyper::Response<Body> {
    fail(StatusCode::NOT_FOUND, "not_found", message)
}

fn server_error() -> hyper::Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
