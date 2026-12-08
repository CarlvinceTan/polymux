//! PiG's credential JSON: how a stored credential is decoded and re-encoded,
//! byte for byte.
//!
//! A credential is typed fields plus whatever the typed projection does not
//! write (empty fields and provider-owned JSON), written in the order the
//! decoder saw with raw tokens kept verbatim. This mirrors
//! `ai/credential_json.go` and `ai/credential_expiry.go` as PiG v0.7.0 behaves.

use crate::jsjson::{self, Text};
use crate::json;
use std::collections::BTreeMap;

/// A raw field kept as the token the document carried; `None` is the field
/// being absent, which the writer omits.
pub type RawJson = Option<String>;

/// The codec's string fields, as UTF-8 or WTF-8 bytes.
pub fn text(value: &str) -> Text {
    value.as_bytes().to_vec()
}

const OAUTH_CONVENIENCE: [&str; 4] = ["projectId", "accountId", "enterpriseUrl", "scope"];

/// The orders a freshly built credential writes its merged fields with.
const API_KEY_FIRST: [&str; 3] = ["type", "key", "env"];
const REFRESH_FIRST: [&str; 4] = ["type", "refresh", "access", "expires"];

/// The order a credential decoded from JSON writes its properties back in.
/// `keys: None` is Go's nil slice: an order that writes nothing of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Order {
    keys: Option<Vec<Text>>,
    env: Option<Vec<Text>>,
}

impl Order {
    /// The member order of a credential literal a provider builds (`refreshFirstCredentialMembers`
    /// and its kin): these names first, whatever else the credential holds after.
    pub fn literal(names: &[&str]) -> Self {
        Order {
            keys: Some(names.iter().map(|name| text(name)).collect()),
            env: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.keys.is_none() && self.env.is_none()
    }
}

/// The exact (non-integer) form of an OAuth `expires`, which PiG may hold as
/// any JSON value. It applies only while `expires` still equals `projection`;
/// assigning the field replaces it.
#[derive(Debug, Clone)]
pub struct Expiry {
    /// The `JSON.stringify` form of the retained value.
    value: Option<String>,
    /// The exact number the retained value reads as (NaN when absent).
    number: f64,
    projection: i64,
    set: bool,
}

impl Default for Expiry {
    /// Go's zero value: no retained value, free to write the projection.
    fn default() -> Self {
        Expiry {
            value: None,
            number: 0.0,
            projection: 0,
            set: false,
        }
    }
}

impl PartialEq for Expiry {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value && self.projection == other.projection && self.set == other.set
    }
}

impl Expiry {
    /// An `expires` property that was not in the document: `undefined`, so a
    /// credential at zero writes nothing.
    pub fn absent() -> Self {
        Expiry {
            value: None,
            number: f64::NAN,
            projection: 0,
            set: true,
        }
    }

    /// `expiryFromJSON`: the int64 projection and the retained exact value of
    /// one `expires` token.
    fn from_token(raw: Option<&str>) -> Result<(i64, Expiry), String> {
        let Some(raw) = raw else {
            return Ok((0, Expiry::absent()));
        };
        if raw.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
            if let Ok(number) = jsjson::parse_float(raw) {
                if let Some(integer) = exact_int64(number) {
                    return Ok((integer, Expiry::default()));
                }
            }
        }
        let canonical = jsjson::canonicalize(raw)?;
        let number = token_number(raw);
        let projection = expiry_projection(number);
        Ok((
            projection,
            Expiry {
                value: Some(canonical),
                number,
                projection,
                set: true,
            },
        ))
    }

    /// `expiryFromNumber`: the int64 projection and retained exact value of an
    /// in-memory JavaScript number.
    fn from_number(value: f64) -> (i64, Expiry) {
        if let Some(integer) = exact_int64(value) {
            return (integer, Expiry::default());
        }
        let projection = expiry_projection(value);
        let token = if value.is_finite() {
            jsjson::js_number_string(value)
        } else {
            // JSON.stringify writes a non-finite number as null.
            "null".to_owned()
        };
        (
            projection,
            Expiry {
                value: Some(token),
                number: value,
                projection,
                set: true,
            },
        )
    }

    fn current(&self, expires: i64) -> bool {
        self.set && self.projection == expires
    }

    /// `ToNumber(expires)`, the operand of Pi's relational expiry checks. An
    /// absent value is NaN, so both orderings compare false.
    fn millis(&self, expires: i64) -> f64 {
        if self.current(expires) {
            self.number
        } else {
            expires as f64
        }
    }

    /// The `expires` property to write, and whether it is present at all.
    fn to_json(&self, expires: i64) -> Option<String> {
        if self.current(expires) {
            return self.value.clone();
        }
        Some(expires.to_string())
    }
}

/// A PiG credential: the typed fields, the fields the projection did not
/// write, and the order they were decoded with.
#[derive(Debug, Clone, PartialEq)]
pub struct Credential {
    pub kind: Text,
    pub key: Text,
    pub env: Option<BTreeMap<Text, Text>>,
    pub refresh: Text,
    pub access: Text,
    pub expires: i64,
    pub project_id: Text,
    pub account_id: Text,
    pub enterprise_url: Text,
    pub scope: Text,
    pub available_model_ids: RawJson,
    pub gateway_config: RawJson,
    /// Provider-owned fields the typed projection does not write, each kept as
    /// the compacted token the document carried.
    pub extra: BTreeMap<Text, String>,
    pub expiry: Expiry,
    pub order: Order,
}

impl Default for Credential {
    fn default() -> Self {
        Credential {
            kind: Text::new(),
            key: Text::new(),
            env: None,
            refresh: Text::new(),
            access: Text::new(),
            expires: 0,
            project_id: Text::new(),
            account_id: Text::new(),
            enterprise_url: Text::new(),
            scope: Text::new(),
            available_model_ids: None,
            gateway_config: None,
            extra: BTreeMap::new(),
            expiry: Expiry::default(),
            order: Order::default(),
        }
    }
}

impl Credential {
    /// A freshly built API-key credential, as storing a key writes one.
    pub fn api_key(key: &str) -> Self {
        Credential {
            kind: text("api_key"),
            key: text(key),
            ..Default::default()
        }
    }

    /// The value Pi compares with `Date.now()` to decide an expiry: NaN when the
    /// credential carries no `expires`.
    pub fn expires_millis(&self) -> f64 {
        self.expiry.millis(self.expires)
    }

    /// Stores a JavaScript number as `expires`, a fraction included.
    pub fn set_expires_millis(&mut self, value: f64) {
        let (projection, expiry) = Expiry::from_number(value);
        self.expires = projection;
        self.expiry = expiry;
    }

    pub fn is_api_key(&self) -> bool {
        self.kind == b"api_key"
    }

    pub fn is_oauth(&self) -> bool {
        self.kind == b"oauth"
    }

    pub fn has_extra(&self) -> bool {
        !self.extra.is_empty()
    }

    /// Decodes one stored credential document, as the credential store's
    /// reader does.
    pub fn decoded(doc: &str) -> Result<Credential, String> {
        unmarshal(doc)
    }

    /// Encodes as the credential store's writer does, in the codec's bytes.
    pub fn encoded(&self) -> Result<String, String> {
        marshal(self)
    }
}

// ------------------------------------------------------------------- Decoding

/// The type word Go's decoder names a value with in an error.
fn value_word(value: &jsjson::Value) -> &'static str {
    match value {
        jsjson::Value::Null => "object",
        jsjson::Value::Bool(_) => "bool",
        jsjson::Value::Number(_) => "number",
        jsjson::Value::Str(_) => "string",
        jsjson::Value::Array(_) => "array",
        jsjson::Value::Object(_) => "object",
    }
}

/// Go's `UnmarshalTypeError` for one typed credential field.
fn type_error(word: &str, field: &str, want: &str) -> String {
    format!("json: cannot unmarshal {word} into Go struct field plain.{field} of type {want}")
}

/// `Credential.UnmarshalJSON` for one stored document.
fn unmarshal(doc: &str) -> Result<Credential, String> {
    let parsed = jsjson::parse(doc)?;
    let jsjson::Value::Object(document) = &parsed else {
        // Only `null` decodes into the map without an error, leaving the zero
        // credential; any other shape is Go's map-decode failure.
        if matches!(parsed, jsjson::Value::Null) {
            return Ok(Credential::default());
        }
        return Err(format!(
            "json: cannot unmarshal {} into Go value of type map[string]jsontext.Value",
            value_word(&parsed)
        ));
    };

    // The codec only treats the exact `type` name, never a folded one.
    let oauth =
        matches!(document.get(b"type"), Some(value) if jsjson::text_of(value) == Some(b"oauth"));

    // JSON.parse keeps a repeated key's first position and its last value.
    let (doc_keys, doc_tokens) = jsjson::object_entries(doc)?;
    let mut tokens = doc_tokens.clone();

    let mut credential = Credential::default();
    let mut expires = 0i64;
    let mut expiry = Expiry::default();
    if oauth {
        // Pi stores any JavaScript value in expires, so it is taken out whole
        // before the typed fields decode.
        let (value, kept) = Expiry::from_token(tokens.remove(&text("expires")).as_deref())?;
        expires = value;
        expiry = kept;
        for name in ["key", "apiKey", "env"] {
            tokens.remove(&text(name));
        }
        // Convenience strings project only string values; other shapes stay
        // provider JSON.
        for name in OAUTH_CONVENIENCE {
            let bad =
                matches!(document.get(name.as_bytes()), Some(value) if !jsjson::is_string(value));
            if bad {
                tokens.remove(&text(name));
            }
        }
    } else if tokens.contains_key(&text("expires")) {
        // An API-key credential keeps a value the integer field cannot hold in
        // Extra; the check's own failure is swallowed.
        let keep = match Expiry::from_token(tokens.get(&text("expires")).map(String::as_str)) {
            Ok((_, kept)) => !kept.set,
            Err(_) => false,
        };
        if !keep {
            tokens.remove(&text("expires"));
        }
    }

    decode_typed(document, &tokens, &mut credential)?;
    if oauth {
        credential.kind = jsjson::text_of(document.get(b"type").unwrap())
            .unwrap_or_default()
            .to_vec();
        credential.expires = expires;
        credential.expiry = expiry;
    }

    // Extra: the fields the typed projection does not write, kept as provider
    // JSON. OAuth's projection always writes its token and expires names, so
    // only those three never reach Extra.
    let known = known_fields(&credential);
    for key in doc_keys.iter() {
        if known.iter().any(|name| name.as_bytes() == key.as_slice()) {
            continue;
        }
        if oauth && matches!(key.as_slice(), b"access" | b"refresh" | b"expires") {
            continue;
        }
        credential
            .extra
            .insert(key.clone(), json::compact_escape(&doc_tokens[key]));
    }

    credential.order = retained_order(doc, document, &credential)?;
    Ok(credential)
}

/// The exact-tagged fields, decoded the way Go's struct decoder decodes them:
/// in the encoder's sorted order, first type mismatch reported, `null` fields
/// left at their zero value.
fn decode_typed(
    document: &jsjson::Object,
    tokens: &BTreeMap<Text, String>,
    credential: &mut Credential,
) -> Result<(), String> {
    // The order the typed-field map encodes in, which is the order its decoder
    // reports the first mismatch from.
    const ORDER: [&str; 12] = [
        "access",
        "accountId",
        "availableModelIds",
        "env",
        "enterpriseUrl",
        "expires",
        "gatewayConfig",
        "key",
        "projectId",
        "refresh",
        "scope",
        "type",
    ];
    let string_field = |name: &str, value: &jsjson::Value| -> Option<Result<Text, String>> {
        match value {
            jsjson::Value::Str(_) => Some(Ok(jsjson::text_of(value).unwrap().to_vec())),
            jsjson::Value::Null => None,
            other => Some(Err(type_error(value_word(other), name, "string"))),
        }
    };
    for name in ORDER {
        if !tokens.contains_key(name.as_bytes()) {
            continue;
        }
        let Some(value) = document.get(name.as_bytes()) else {
            continue;
        };
        match name {
            "type" => match value {
                jsjson::Value::Str(_) => credential.kind = jsjson::text_of(value).unwrap().to_vec(),
                jsjson::Value::Null => {}
                other => return Err(type_error(value_word(other), "type", "ai.CredentialType")),
            },
            "key" => credential.key = string_field(name, value).transpose()?.unwrap_or_default(),
            "env" => match value {
                jsjson::Value::Object(object) => {
                    let slot = credential.env.get_or_insert_default();
                    for key in object.keys() {
                        let value = object.get(key).unwrap();
                        match value {
                            jsjson::Value::Str(_) => {
                                slot.insert(key.clone(), jsjson::text_of(value).unwrap().to_vec());
                            }
                            jsjson::Value::Null => {
                                slot.insert(key.clone(), Text::new());
                            }
                            other => return Err(type_error(value_word(other), "env", "string")),
                        }
                    }
                }
                jsjson::Value::Null => {}
                other => return Err(type_error(value_word(other), "env", "map[string]string")),
            },
            "expires" => {
                // Only exact-integer numeric tokens reach the typed field, so
                // a spelling the int64 reader refuses is this error.
                if let jsjson::Value::Number(token) = value {
                    if token.contains(['.', 'e', 'E']) {
                        return Err(format!(
                            "json: cannot unmarshal number {token} into Go struct field plain.expires of type int64"
                        ));
                    }
                    credential.expires = token
                        .parse::<i64>()
                        .map_err(|_| {
                            format!(
                                "json: cannot unmarshal number {token} into Go struct field plain.expires of type int64"
                            )
                        })?;
                }
            }
            "availableModelIds" => {
                credential.available_model_ids = Some(json::compact_escape(&tokens[&text(name)]));
            }
            "gatewayConfig" => {
                credential.gateway_config = Some(json::compact_escape(&tokens[&text(name)]));
            }
            "projectId" => {
                credential.project_id = string_field(name, value).transpose()?.unwrap_or_default()
            }
            "accountId" => {
                credential.account_id = string_field(name, value).transpose()?.unwrap_or_default()
            }
            "enterpriseUrl" => {
                credential.enterprise_url =
                    string_field(name, value).transpose()?.unwrap_or_default()
            }
            "refresh" => {
                credential.refresh = string_field(name, value).transpose()?.unwrap_or_default()
            }
            "access" => {
                credential.access = string_field(name, value).transpose()?.unwrap_or_default()
            }
            "scope" => {
                credential.scope = string_field(name, value).transpose()?.unwrap_or_default()
            }
            _ => {}
        }
    }
    Ok(())
}

/// The field names the typed projection writes, which is the set Extra is
/// measured against.
fn known_fields(credential: &Credential) -> Vec<&'static str> {
    let mut known = vec!["type"];
    if !credential.key.is_empty() {
        known.push("key");
    }
    if credential.env.as_ref().is_some_and(|env| !env.is_empty()) {
        known.push("env");
    }
    for (name, value) in [
        ("refresh", &credential.refresh),
        ("access", &credential.access),
        ("projectId", &credential.project_id),
        ("accountId", &credential.account_id),
        ("enterpriseUrl", &credential.enterprise_url),
        ("scope", &credential.scope),
    ] {
        if !value.is_empty() {
            known.push(name);
        }
    }
    if credential.expires != 0 {
        known.push("expires");
    }
    if credential.available_model_ids.is_some() {
        known.push("availableModelIds");
    }
    if credential.gateway_config.is_some() {
        known.push("gatewayConfig");
    }
    known
}

/// `decodedCredentialOrder(...).retainedFor(marshalFields)`: the document's
/// own order, dropped when every field already follows the codec's order.
fn retained_order(
    doc: &str,
    document: &jsjson::Object,
    credential: &Credential,
) -> Result<Order, String> {
    let (keys, doc_tokens) = jsjson::object_entries(doc)?;
    let env = match document.get(b"env") {
        Some(value) if matches!(value, jsjson::Value::Object(_)) => {
            jsjson::object_entries(&doc_tokens[&text("env")])
                .ok()
                .map(|(keys, _)| keys)
        }
        _ => None,
    };
    let order = Order {
        keys: (!keys.is_empty()).then_some(keys),
        env,
    };
    if order.is_empty() {
        return Ok(order);
    }
    let encode = marshal_fields(credential)?;
    let (encode_keys, values) = jsjson::object_entries(&encode)?;
    if ordered_keys(order.keys.as_deref().unwrap_or_default(), &encode_keys) != encode_keys {
        return Ok(order);
    }
    if let Some(env_order) = &order.env {
        if let Some(raw) = values.get(b"env".as_slice()) {
            if raw.trim_start().starts_with('{') {
                let (env_keys, _) = jsjson::object_entries(raw)?;
                if ordered_keys(env_order, &env_keys) != env_keys {
                    return Ok(order);
                }
            }
        }
    }
    Ok(Order::default())
}

// ------------------------------------------------------------------- Encoding

/// `Credential.marshalFields`: the typed fields in codec order, with provider
/// fields merged in when there are any, and a fresh credential laid out in the
/// order Pi's credential literals write.
fn marshal_fields(credential: &Credential) -> Result<String, String> {
    fn raw_token(raw: &str) -> Result<String, String> {
        jsjson::parse(raw)?;
        Ok(json::compact_escape(raw))
    }
    let mut plain: Vec<(&str, String)> = Vec::new();
    plain.push(("type", jsjson::quote(&credential.kind)));
    if !credential.key.is_empty() {
        plain.push(("key", jsjson::quote(&credential.key)));
    }
    if let Some(env) = credential.env.as_ref().filter(|env| !env.is_empty()) {
        let mut out = String::from('{');
        for (index, (name, value)) in env.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&jsjson::quote(name));
            out.push(':');
            out.push_str(&jsjson::quote(value));
        }
        out.push('}');
        plain.push(("env", out));
    }
    if !credential.refresh.is_empty() {
        plain.push(("refresh", jsjson::quote(&credential.refresh)));
    }
    if !credential.access.is_empty() {
        plain.push(("access", jsjson::quote(&credential.access)));
    }
    if credential.expires != 0 {
        plain.push(("expires", credential.expires.to_string()));
    }
    for (name, value) in [
        ("projectId", &credential.project_id),
        ("accountId", &credential.account_id),
        ("enterpriseUrl", &credential.enterprise_url),
        ("scope", &credential.scope),
    ] {
        if !value.is_empty() {
            plain.push((name, jsjson::quote(value)));
        }
    }
    if let Some(raw) = &credential.available_model_ids {
        plain.push(("availableModelIds", raw_token(raw)?));
    }
    if let Some(raw) = &credential.gateway_config {
        plain.push(("gatewayConfig", raw_token(raw)?));
    }

    if credential.extra.is_empty() && !credential.is_oauth() {
        return Ok(render_fields(
            plain
                .iter()
                .map(|(name, value)| (name.as_bytes(), value.as_str())),
        ));
    }

    let mut merged: BTreeMap<Text, String> = credential.extra.clone();
    for (name, value) in plain {
        merged.insert(text(name), value);
    }
    if credential.is_oauth() {
        // Pi's OAuth shape requires these fields even when empty or expired.
        merged.insert(text("access"), jsjson::quote(&credential.access));
        merged.insert(text("refresh"), jsjson::quote(&credential.refresh));
        merged.remove(b"expires".as_slice());
        if let Some(value) = credential.expiry.to_json(credential.expires) {
            merged.insert(text("expires"), value);
        }
    }
    for value in merged.values_mut() {
        *value = raw_token(value)?;
    }
    let encode = render_fields(
        merged
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_str())),
    );
    match credential.kind.as_slice() {
        b"api_key" => apply_names(&API_KEY_FIRST, &encode),
        b"oauth" => apply_names(&REFRESH_FIRST, &encode),
        _ => Ok(encode),
    }
}

/// Writes `{"k":token,…}` from fields and their raw tokens.
fn render_fields<'a>(fields: impl Iterator<Item = (&'a [u8], &'a str)>) -> String {
    let mut out = String::from('{');
    for (index, (name, value)) in fields.enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&jsjson::quote(name));
        out.push(':');
        out.push_str(value);
    }
    out.push('}');
    out
}

/// `credentialKeyOrder.apply` for one of the literal orders.
fn apply_names(first: &[&str], data: &str) -> Result<String, String> {
    let first: Vec<Text> = first.iter().map(|name| text(name)).collect();
    let (keys, values) = jsjson::object_entries(data)?;
    jsjson::write_ordered(&ordered_keys(&first, &keys), &values)
}

/// `orderedKeys`: the named keys that are present, in that order, the others
/// after them, integer-like keys first as a JavaScript object lists them.
fn ordered_keys(first: &[Text], present: &[Text]) -> Vec<Text> {
    let mut keys: Vec<Text> = Vec::new();
    for key in first {
        if present.contains(key) && !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    for key in present {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    jsjson::javascript_key_order(&keys)
}

/// `Credential.marshalTyped`: the fields, laid out in the order the credential
/// was decoded with.
fn marshal(credential: &Credential) -> Result<String, String> {
    let data = marshal_fields(credential)?;
    if credential.order.is_empty() {
        return Ok(data);
    }
    let (keys, mut values) = jsjson::object_entries(&data)?;
    if let Some(env_order) = &credential.order.env {
        if let Some(raw) = values.get(b"env".as_slice()) {
            if raw.trim_start().starts_with('{') {
                let (env_keys, env_values) = jsjson::object_entries(raw)?;
                let ordered = ordered_keys(env_order, &env_keys);
                values.insert(text("env"), jsjson::write_ordered(&ordered, &env_values)?);
            }
        }
    }
    let ordered = ordered_keys(credential.order.keys.as_deref().unwrap_or_default(), &keys);
    jsjson::write_ordered(&ordered, &values)
}

// ------------------------------------------------------------------- Expiry

/// Only safe integers: JavaScript writes a larger one with its own digits.
fn exact_int64(number: f64) -> Option<i64> {
    const TWO_53: f64 = 9007199254740992.0;
    if number != number.trunc() || number < -TWO_53 || number > TWO_53 {
        return None;
    }
    Some(number as i64)
}

/// `ToNumber` of a token for the int64 expiry projection.
fn token_number(raw: &str) -> f64 {
    use jsjson::Value;
    fn project(value: &Value) -> f64 {
        match value {
            Value::Null | Value::Bool(false) => 0.0,
            Value::Bool(true) => 1.0,
            Value::Number(token) => token.parse().unwrap_or(f64::NAN),
            Value::Str(bytes) => std::str::from_utf8(bytes).map_or(f64::NAN, string_number),
            Value::Array(items) => match items.as_slice() {
                [] => 0.0,
                // A single null joins as empty text. Booleans join as words.
                [Value::Bool(_)] => f64::NAN,
                [item] => project(item),
                _ => f64::NAN,
            },
            Value::Object(_) => f64::NAN,
        }
    }
    jsjson::parse(raw).map_or(f64::NAN, |value| project(&value))
}

fn string_number(value: &str) -> f64 {
    let value =
        value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    if value.is_empty() {
        return 0.0;
    }
    let radix = match value.as_bytes() {
        [b'0', b'x' | b'X', ..] => 16,
        [b'0', b'o' | b'O', ..] => 8,
        [b'0', b'b' | b'B', ..] => 2,
        _ => 0,
    };
    if radix != 0 {
        let digits = value[2..].trim_start_matches('0');
        if value.len() == 2 || digits.starts_with('+') {
            return f64::NAN;
        }
        if digits.is_empty() {
            return 0.0;
        }
        // Larger unsigned values project to zero regardless of their rounding.
        return u64::from_str_radix(digits, radix).map_or(f64::NAN, |n| n as f64);
    }
    match value {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')) =>
        {
            value.parse().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}

fn expiry_projection(number: f64) -> i64 {
    const TWO_63: f64 = 9223372036854775808.0;
    if !number.is_finite() || number < -TWO_63 || number >= TWO_63 {
        return 0;
    }
    number.trunc() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_reads_as_the_number_pi_compares() {
        let read = |doc: &str| unmarshal(doc).unwrap().expires_millis();
        assert_eq!(read(r#"{"type":"oauth","expires":1700000000000}"#), 1.7e12);
        assert_eq!(read(r#"{"type":"oauth","expires":1.5}"#), 1.5);
        assert_eq!(read(r#"{"type":"oauth","expires":"42"}"#), 42.0);
        assert!(
            read(r#"{"type":"oauth"}"#).is_nan(),
            "absent expires never expires"
        );
        let mut credential = Credential::default();
        credential.set_expires_millis(2.5);
        assert_eq!(credential.expires_millis(), 2.5);
        assert_eq!(credential.expires, 2);
        credential.set_expires_millis(10.0);
        assert_eq!(credential.expires_millis(), 10.0);
        credential.set_expires_millis(f64::INFINITY);
        assert_eq!(credential.expires_millis(), f64::INFINITY);
    }

    #[test]
    fn a_provider_literal_orders_the_members_it_names_first() {
        let mut credential = Credential {
            kind: text("oauth"),
            access: text("a"),
            refresh: text("r"),
            account_id: text("acct"),
            ..Default::default()
        };
        credential.set_expires_millis(5.0);
        credential.order = Order::literal(&["type", "access", "refresh", "expires"]);
        assert_eq!(
            credential.encoded().unwrap(),
            r#"{"type":"oauth","access":"a","refresh":"r","expires":5,"accountId":"acct"}"#
        );
    }

    fn api_key(key: &str) -> Credential {
        Credential {
            kind: text("api_key"),
            key: text(key),
            ..Default::default()
        }
    }

    #[test]
    fn a_fresh_credential_writes_the_codecs_order() {
        assert_eq!(
            api_key("k").encoded().unwrap(),
            r#"{"type":"api_key","key":"k"}"#
        );
        assert_eq!(Credential::default().encoded().unwrap(), r#"{"type":""}"#);
        let sign_in = Credential {
            kind: text("oauth"),
            access: text("a"),
            expires: 123,
            ..Default::default()
        };
        assert_eq!(
            sign_in.encoded().unwrap(),
            r#"{"type":"oauth","refresh":"","access":"a","expires":123}"#,
            "an OAuth credential always writes its tokens"
        );
    }

    #[test]
    fn a_fresh_credential_with_extra_fields_sorts_its_members() {
        let mut credential = api_key("k");
        credential.env = Some(BTreeMap::from([
            (text("B"), text("2")),
            (text("A"), text("1")),
        ]));
        credential.extra.insert(text("x"), "1".to_owned());
        credential
            .extra
            .insert(text("availableModelIds"), "[]".to_owned());
        assert_eq!(
            credential.encoded().unwrap(),
            r#"{"type":"api_key","key":"k","env":{"A":"1","B":"2"},"availableModelIds":[],"x":1}"#
        );
    }

    #[test]
    fn escapes_match_gos_encoder() {
        let credential = Credential {
            kind: text("oauth"),
            refresh: "\u{2028}x".as_bytes().to_vec(),
            access: "a<b>&c".as_bytes().to_vec(),
            ..Default::default()
        };
        assert_eq!(
            credential.encoded().unwrap(),
            "{\"type\":\"oauth\",\"refresh\":\"\\u2028x\",\
\"access\":\"a\\u003cb\\u003e\\u0026c\",\"expires\":0}"
        );
    }

    #[test]
    fn a_decoded_document_keeps_its_fields_and_order() {
        let credential =
            Credential::decoded(r#"{"TYPE":"api_key","Key":"folded","EXPIRES":0}"#).unwrap();
        assert_eq!(
            credential.kind,
            Text::new(),
            "a folded name never reaches its field"
        );
        assert_eq!(
            credential.encoded().unwrap(),
            r#"{"TYPE":"api_key","Key":"folded","EXPIRES":0,"type":""}"#
        );

        let keyed = Credential::decoded(r#"{"env":{"b":"2","a":"1"},"type":"api_key"}"#).unwrap();
        assert_eq!(
            keyed.encoded().unwrap(),
            r#"{"env":{"b":"2","a":"1"},"type":"api_key"}"#,
            "a decoded credential writes its decoded member order"
        );
    }

    #[test]
    fn expiry_keeps_the_value_the_document_carried() {
        let credential = Credential::decoded(r#"{"type":"oauth","expires":1.5}"#).unwrap();
        assert_eq!(credential.expires, 1);
        assert_eq!(
            credential.encoded().unwrap(),
            r#"{"type":"oauth","expires":1.5,"refresh":"","access":""}"#
        );
        let absent = Credential::decoded(r#"{"type":"oauth"}"#).unwrap();
        assert_eq!(
            absent.encoded().unwrap(),
            r#"{"type":"oauth","refresh":"","access":""}"#
        );
        let big = Credential::decoded(r#"{"type":"oauth","expires":1e400}"#).unwrap();
        assert_eq!(
            big.encoded().unwrap(),
            r#"{"type":"oauth","expires":null,"refresh":"","access":""}"#
        );
    }

    #[test]
    fn documents_the_decoder_cannot_read() {
        assert_eq!(Credential::decoded("null").unwrap(), Credential::default());
        for bad in ["[]", "true", "3", "\"hi\"", "{not json"] {
            assert!(Credential::decoded(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_empty_typed_field_stays_as_provider_json() {
        let credential = Credential::decoded(r#"{"type":"api_key","expires":0}"#).unwrap();
        assert_eq!(
            credential.encoded().unwrap(),
            r#"{"type":"api_key","expires":0}"#
        );
        let credential = Credential::decoded(r#"{"env":null,"type":"api_key","key":"k"}"#).unwrap();
        assert_eq!(
            credential.encoded().unwrap(),
            r#"{"env":null,"type":"api_key","key":"k"}"#
        );
    }

    #[test]
    fn a_round_trip_survives_typical_credentials() {
        for doc in [
            r#"{"type":"api_key","key":"k"}"#,
            r#"{"type":"oauth","expires":5,"refresh":"r","access":"a"}"#,
            r#"{"type":"api_key","env":{"A":"1"},"key":"k"}"#,
            r#"{"type":"","accountId":"a","scope":"s read"}"#,
        ] {
            let credential = Credential::decoded(doc).unwrap();
            assert_eq!(credential.encoded().unwrap(), doc, "{doc}");
        }
        let signed_in = Credential::decoded(
            r#"{"type":"oauth","availableModelIds":[],"gatewayConfig":{"tiers":["a"]}}"#,
        )
        .unwrap();
        assert_eq!(
            signed_in.encoded().unwrap(),
            r#"{"type":"oauth","availableModelIds":[],"gatewayConfig":{"tiers":["a"]},"refresh":"","access":""}"#,
            "an OAuth credential gains the tokens the codec requires"
        );
    }
}
