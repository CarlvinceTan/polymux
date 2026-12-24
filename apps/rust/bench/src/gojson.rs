//! JSON as Go's encoding/json writes it, so tool results and result files read the same as the Go bench's.
use serde::{Deserialize, Serialize, Serializer};
use serde_json::ser::PrettyFormatter;

/// A float as Go prints it: whole numbers carry no fraction.
pub fn float<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

pub fn floats<S: Serializer>(values: &[f64], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(values.iter().map(|value| Float(*value)))
}

#[derive(Clone, Copy)]
pub struct Float(pub f64);

impl Serialize for Float {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        float(&self.0, serializer)
    }
}

/// An empty list as Go's nil slice: null.
pub fn nil<T: Serialize, S: Serializer>(items: &[T], serializer: S) -> Result<S::Ok, S::Error> {
    if items.is_empty() {
        serializer.serialize_none()
    } else {
        serializer.collect_seq(items)
    }
}

/// Reads a list Go may have written as null.
pub fn nullable<'de, T: serde::Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

// Go escapes these inside strings; they appear nowhere else in JSON.
fn escape(json: String) -> String {
    if !json.contains(['<', '>', '&', '\u{2028}', '\u{2029}']) {
        return json;
    }
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub fn encode<T: Serialize + ?Sized>(value: &T) -> String {
    escape(serde_json::to_string(value).unwrap_or_default())
}

/// Go's MarshalIndent with a one-space indent.
pub fn indent<T: Serialize + ?Sized>(value: &T) -> String {
    let mut out = Vec::new();
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut out, PrettyFormatter::with_indent(b" "));
    if value.serialize(&mut serializer).is_err() {
        return String::new();
    }
    escape(String::from_utf8(out).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_go() {
        assert_eq!(
            encode(
                &json!({"from": "IT <it@cobalt.edu>", "n": Float(-2150.0), "rate": Float(1.52)})
            ),
            r#"{"from":"IT \u003cit@cobalt.edu\u003e","n":-2150,"rate":1.52}"#
        );
        assert_eq!(indent(&json!({"a": [1]})), "{\n \"a\": [\n  1\n ]\n}");
    }
}
