//! JSON the way Go's encoding/json reads and writes it, for the parts the plugin uses.

use std::fmt;

use serde::Serialize;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// A JSON value that keeps object entries in order, duplicates included, as Go's decoder sees them.
#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Num,
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl<'de> Deserialize<'de> for J {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = J;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_unit<E>(self) -> Result<J, E> {
                Ok(J::Null)
            }

            fn visit_none<E>(self) -> Result<J, E> {
                Ok(J::Null)
            }

            fn visit_bool<E>(self, v: bool) -> Result<J, E> {
                Ok(J::Bool(v))
            }

            fn visit_i64<E>(self, _: i64) -> Result<J, E> {
                Ok(J::Num)
            }

            fn visit_u64<E>(self, _: u64) -> Result<J, E> {
                Ok(J::Num)
            }

            fn visit_f64<E>(self, _: f64) -> Result<J, E> {
                Ok(J::Num)
            }

            fn visit_str<E>(self, v: &str) -> Result<J, E> {
                Ok(J::Str(v.to_string()))
            }

            fn visit_string<E>(self, v: String) -> Result<J, E> {
                Ok(J::Str(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<J, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(J::Arr(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<J, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(J::Obj(entries))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// The first JSON value in the bytes, ignoring whatever follows, like json.Decoder.Decode.
pub fn first_value(bytes: &[u8]) -> Result<J, ()> {
    J::deserialize(&mut serde_json::Deserializer::from_slice(bytes)).map_err(|_| ())
}

/// Sets `target` from a JSON string, leaves it for null, and fails for any other type.
pub fn set_string(target: &mut String, value: &J) -> Result<(), ()> {
    match value {
        J::Str(s) => *target = s.clone(),
        J::Null => {}
        _ => return Err(()),
    }
    Ok(())
}

/// Go matches object keys to field names ignoring case.
pub fn is_key(key: &str, name: &str) -> bool {
    key.eq_ignore_ascii_case(name)
}

/// Writes a value as Go's json.Encoder does: HTML-safe, with U+2028 and U+2029 escaped.
pub fn go_escape(text: String) -> String {
    if !text.contains(['<', '>', '&', '\u{2028}', '\u{2029}']) {
        return text;
    }
    text.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// What json.NewEncoder(w).Encode(value) writes.
pub fn encode(value: &impl Serialize) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    format!("{}\n", go_escape(text))
}

/// What json.MarshalIndent(value, "", "  ") returns.
pub fn indent(value: &impl Serialize) -> String {
    go_escape(serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_string()))
}
