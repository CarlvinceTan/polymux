use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

// Go's JSON reader matches struct fields case-insensitively and leaves scalars
// unchanged when their input is null. Unknown fields are ignored.
macro_rules! object {
    ($name:ident { $($(#[$attr:meta])* $field:ident : $ty:ty => $key:literal $($null:ident)?),* $(,)? }) => {
        #[derive(Clone, Debug, Default, PartialEq, Serialize)]
        pub(crate) struct $name {
            $($(#[$attr])* #[serde(rename = $key)] pub $field: $ty,)*
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
                struct Visitor;
                impl<'de> serde::de::Visitor<'de> for Visitor {
                    type Value = $name;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        write!(f, "a JSON object or null")
                    }

                    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                        Ok($name::default())
                    }

                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                        let mut item = $name::default();
                        while let Some(key) = map.next_key::<String>()? {
                            $(if key.eq_ignore_ascii_case($key) {
                                object!(@set item.$field, map, $ty, $($null)?);
                                continue;
                            })*
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                        Ok(item)
                    }
                }
                decoder.deserialize_any(Visitor)
            }
        }
    };
    (@set $item:ident.$field:ident, $map:ident, $ty:ty, nullable) => {
        $item.$field = $map.next_value::<$ty>()?;
    };
    (@set $item:ident.$field:ident, $map:ident, $ty:ty, raw) => {
        $item.$field = $map.next_value::<$ty>()?;
    };
    (@set $item:ident.$field:ident, $map:ident, $ty:ty,) => {
        if let Some(value) = $map.next_value::<Option<$ty>>()? {
            $item.$field = value;
        }
    };
}
pub(crate) use object;

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

// Go's encoding/json writes shortest 'f' decimals, switching to 'e' below
// 1e-6 and from 1e21, with a signed exponent.
fn go_number(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude != 0.0 && (magnitude < 1e-6 || magnitude >= 1e21) {
        let text = format!("{value:e}");
        let (mantissa, exponent) = text.split_once('e').expect("exponent form");
        let (sign, digits) = match exponent.strip_prefix('-') {
            Some(digits) => ("-", digits),
            None => ("+", exponent.trim_start_matches('+')),
        };
        return format!("{mantissa}e{sign}{}", digits.trim_start_matches('0'));
    }
    format!("{value}")
}

pub(crate) fn write_float<S: serde::Serializer>(
    value: &f64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let raw = RawValue::from_string(go_number(*value)).map_err(serde::ser::Error::custom)?;
    raw.serialize(serializer)
}

object!(Block {
    kind: String => "kind",
    #[serde(skip_serializing_if = "String::is_empty")]
    text: String => "text",
    #[serde(skip_serializing_if = "String::is_empty")]
    symbol: String => "symbol",
    #[serde(skip_serializing_if = "is_zero", serialize_with = "write_float")]
    value: f64 => "value",
    #[serde(skip_serializing_if = "String::is_empty")]
    tint: String => "tint",
});

object!(Detail {
    label: String => "label",
    value: String => "value",
});

object!(Node {
    id: String => "id",
    title: String => "title",
    #[serde(skip_serializing_if = "String::is_empty")]
    parent: String => "parent",
    #[serde(skip_serializing_if = "String::is_empty")]
    kind: String => "kind",
    #[serde(skip_serializing_if = "String::is_empty")]
    subtitle: String => "subtitle",
    #[serde(skip_serializing_if = "String::is_empty")]
    symbol: String => "symbol",
    #[serde(skip_serializing_if = "String::is_empty")]
    agent_id: String => "agentID",
    #[serde(skip_serializing_if = "String::is_empty")]
    preview: String => "preview",
    #[serde(skip_serializing_if = "String::is_empty")]
    shape: String => "shape",
    #[serde(skip_serializing_if = "String::is_empty")]
    tint: String => "tint",
    #[serde(skip_serializing_if = "String::is_empty")]
    state: String => "state",
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blocks: Vec<Block> => "blocks",
    #[serde(skip_serializing_if = "Vec::is_empty")]
    details: Vec<Detail> => "details",
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chats: Vec<String> => "chats",
    #[serde(skip_serializing_if = "String::is_empty")]
    updated_at: String => "updatedAt",
});

object!(Wire {
    id: String => "id",
    from: String => "from",
    to: String => "to",
    #[serde(skip_serializing_if = "String::is_empty")]
    direction: String => "direction",
    #[serde(skip_serializing_if = "String::is_empty")]
    line: String => "line",
    #[serde(skip_serializing_if = "String::is_empty")]
    state: String => "state",
    #[serde(skip_serializing_if = "String::is_empty")]
    label: String => "label",
    #[serde(skip_serializing_if = "String::is_empty")]
    carries: String => "carries",
    #[serde(skip_serializing_if = "Vec::is_empty")]
    details: Vec<Detail> => "details",
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chats: Vec<String> => "chats",
    #[serde(skip_serializing_if = "String::is_empty")]
    updated_at: String => "updatedAt",
});

object!(Report {
    nodes: Vec<Node> => "nodes",
    wires: Vec<Wire> => "wires",
    remove: Vec<String> => "remove",
});

// Go's RawMessage keeps a JSON null, which an Option would fold into a missing
// field: absent args fail to read, while null reads an empty report.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct Args(pub Option<serde_json::Value>);

impl<'de> Deserialize<'de> for Args {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        Ok(Self(Some(serde_json::Value::deserialize(decoder)?)))
    }
}

object!(ToolCall {
    chat: String => "chat",
    agent: String => "agent",
    args: Args => "args" raw,
});

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct Graph {
    pub revision: i64,
    pub nodes: Vec<Node>,
    pub wires: Vec<Wire>,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn json(value: &impl Serialize) -> String {
    let text = serde_json::to_string(value).expect("Canvas values serialize");
    text.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_like_go() {
        for (value, text) in [
            (1.0, "1"),
            (0.1, "0.1"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.25e21, "1.25e+21"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.25e-7, "1.25e-7"),
        ] {
            assert_eq!(go_number(value), text, "{value}");
        }
    }

    #[test]
    fn json_escapes_like_go() {
        let value = serde_json::json!({"text": "<a>&\u{2028}\u{2029}"});
        assert_eq!(
            json(&value),
            r#"{"text":"\u003ca\u003e\u0026\u2028\u2029"}"#
        );
    }

    #[test]
    fn args_keep_a_json_null() {
        let absent: ToolCall = serde_json::from_str(r#"{"chat":"c","agent":"a"}"#).unwrap();
        assert!(absent.args.0.is_none());
        let null: ToolCall =
            serde_json::from_str(r#"{"CHAT":"c","AGENT":"a","ARGS":null}"#).unwrap();
        assert_eq!(null.chat, "c");
        assert_eq!(null.agent, "a");
        assert_eq!(null.args.0, Some(serde_json::Value::Null));
        let report: Report = serde_json::from_value(null.args.0.unwrap()).unwrap();
        assert!(report.nodes.is_empty());
    }

    #[test]
    fn fields_ignore_case_and_null_scalars() {
        let node: Node = serde_json::from_str(
            r#"{"ID":"a","TITLE":"First","TITLE":null,"blocks":[{"KIND":"text","VALUE":1}]}"#,
        )
        .unwrap();
        assert_eq!(node.id, "a");
        assert_eq!(node.title, "First");
        assert_eq!(node.blocks[0].value, 1.0);
        assert_eq!(
            json(&node),
            r#"{"id":"a","title":"First","blocks":[{"kind":"text","value":1}]}"#
        );
    }
}
