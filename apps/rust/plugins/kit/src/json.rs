//! JSON helpers that reproduce Go's `encoding/json` behaviour the plugin API relies on.

use serde_json::value::RawValue;
use serde_json::{Map, Value};

/// Serializes like Go's `json.Marshal`: compact, with `<`, `>`, `&`, U+2028 and U+2029 escaped.
pub fn go_json<T: serde::Serialize + ?Sized>(value: &T) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

/// Removes insignificant whitespace from JSON text, as Go does when it marshals a `RawMessage`.
pub fn compact(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let (mut quoted, mut escaped) = (false, false);
    for ch in raw.chars() {
        if quoted {
            out.push(ch);
            match (escaped, ch) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => quoted = false,
                _ => {}
            }
        } else if !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            quoted = ch == '"';
            out.push(ch);
        }
    }
    out
}

/// A compacted copy of raw JSON, ready to embed in an answer.
pub fn compacted(raw: &RawValue) -> Box<RawValue> {
    RawValue::from_string(compact(raw.get())).unwrap_or_else(|_| null())
}

pub fn null() -> Box<RawValue> {
    RawValue::from_string("null".into()).unwrap()
}

/// For `#[serde(default, deserialize_with)]` fields that keep raw JSON, `null` included.
pub fn raw_field<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    use serde::Deserialize;
    Box::<RawValue>::deserialize(deserializer).map(Some)
}

/// The first JSON value in a body, as Go's `Decoder.Decode` reads it: anything after it is ignored.
pub fn first_value(body: &[u8]) -> Option<Value> {
    serde_json::Deserializer::from_slice(body)
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// Turns whole floats into integers, so `7.0` is sent on as `7` like Go prints a float64.
pub fn go_numbers(value: &mut Value) {
    match value {
        Value::Number(n) => {
            if let Some(f) = n.as_f64()
                && !n.is_i64()
                && !n.is_u64()
                && f.fract() == 0.0
                && f.abs() < 1e15
            {
                *value = Value::from(f as i64);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(go_numbers),
        Value::Object(map) => map.values_mut().for_each(go_numbers),
        _ => {}
    }
}

/// A JSON object read the lenient way Go decodes into a struct: keys match exactly or ignoring
/// ASCII case, and a field of the wrong type is skipped instead of failing the rest.
#[derive(Default)]
pub struct Fields(pub Map<String, Value>);

impl Fields {
    /// Reads a request body. A `null` body is empty; anything but an object is refused.
    pub fn from_body(body: &[u8]) -> Option<Fields> {
        match first_value(body)? {
            Value::Null => Some(Fields::default()),
            Value::Object(map) => Some(Fields(map)),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).or_else(|| {
            self.0
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| value)
        })
    }

    /// A string field: empty when absent or null, `None` when it has another type.
    pub fn text(&self, key: &str) -> Option<String> {
        match self.get(key) {
            None | Some(Value::Null) => Some(String::new()),
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => None,
        }
    }

    /// A string field, empty when absent or of another type.
    pub fn text_or_empty(&self, key: &str) -> String {
        self.text(key).unwrap_or_default()
    }

    pub fn flag(&self, key: &str) -> bool {
        matches!(self.get(key), Some(Value::Bool(true)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marshals_like_go() {
        let text = go_json(&serde_json::json!({"b": "<&>", "a": 1}));
        assert_eq!(text, "{\"a\":1,\"b\":\"\\u003c\\u0026\\u003e\"}");
    }

    #[test]
    fn compacts_outside_strings_only() {
        assert_eq!(
            compact("{ \"a\" : \"x y\\\" z\",\n \"b\": [1, 2] }"),
            r#"{"a":"x y\" z","b":[1,2]}"#
        );
    }

    #[test]
    fn reads_the_first_value_only() {
        assert!(first_value(br#"{"a":1} trailing"#).is_some());
        assert!(first_value(b"").is_none());
        assert!(first_value(b"{").is_none());
    }

    #[test]
    fn fields_match_case_insensitively() {
        let fields = Fields::from_body(br#"{"Tool":"x","n":1}"#).unwrap();
        assert_eq!(fields.text("tool"), Some("x".into()));
        assert_eq!(fields.text("n"), None);
        assert!(Fields::from_body(b"[]").is_none());
        assert!(Fields::from_body(b"null").is_some());
    }

    #[test]
    fn whole_floats_become_integers() {
        let mut value: Value = serde_json::from_str(r#"{"pid":7.0,"x":1.5}"#).unwrap();
        go_numbers(&mut value);
        assert_eq!(value.to_string(), r#"{"pid":7,"x":1.5}"#);
    }
}
