//! Go's tool-argument validation (Pi's `validateToolArguments`): pi-schema coerces the arguments towards the tool's
//! schema (a number sent as "42", one value for an array, a null for an omitted optional property), then explains what
//! still fails. The tool receives the coerced arguments; a failure is the text Pi's harness shows the model.
//!
//! Only the keywords the tools' schemas use are read: `type` (a name or a list), `enum`, `const`,
//! `properties`, `required`, `additionalProperties`, `items`, the length, size and range limits and `pattern`. A schema with a
//! union, reference or condition is checked on the rest.

use serde_json::{Map, Number, Value};

/// The tools whose Go schema lists its properties in the order its author wrote them.
const AUTHORED: [&str; 7] = ["bash", "edit", "find", "ls", "read", "tool_search", "write"];

/// One failing keyword: a JSON Pointer to the value and what is wrong with it.
struct Failure {
    path: String,
    message: String,
}

/// Parses `arguments` against `schema`: the arguments to run the tool with when they changed (`None` when they
/// stand as sent), or the refusal the model reads.
pub(super) fn parse(tool: &str, schema: &Value, arguments: &str) -> Result<Option<String>, String> {
    // Go marshals a schema built as a map with its keys sorted; only the tools that author theirs keep their order.
    let sorted = !AUTHORED.contains(&tool);
    let Ok(sent) = serde_json::from_str::<Value>(arguments) else {
        return Err(format!(
            "Validation failed for tool \"{tool}\":\n  - invalid JSON\n\nReceived arguments:\n{arguments}"
        ));
    };
    let coerced = coerce(schema, sent.clone());
    let mut failures = Vec::new();
    walk(schema, &coerced, "", sorted, &mut failures);
    if !failures.is_empty() {
        let mut message = format!("Validation failed for tool \"{tool}\":\n");
        for (index, failure) in failures.iter().enumerate() {
            if index > 0 {
                message.push('\n');
            }
            message.push_str("  - ");
            message.push_str(&dotted(&failure.path));
            message.push_str(": ");
            message.push_str(&failure.message);
        }
        message.push_str("\n\nReceived arguments:\n");
        message.push_str(&pretty(&sent, arguments));
        return Err(message);
    }
    Ok((coerced != sent).then(|| serde_json::to_string(&js_numbers(coerced)).unwrap_or_default()))
}

/// Go's `validationPath`: `/edits/0/oldText` is `edits.0.oldText`.
fn dotted(pointer: &str) -> String {
    if pointer.is_empty() {
        return "root".to_owned();
    }
    pointer[1..]
        .split('/')
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>()
        .join(".")
}

/// `JSON.stringify(arguments, null, 2)` of the arguments the call carried.
fn pretty(value: &Value, raw: &str) -> String {
    serde_json::to_string_pretty(&js_numbers(value.clone())).unwrap_or_else(|_| raw.to_owned())
}

/// Writes a whole float as JavaScript does, without a fraction.
fn js_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(float)
                if !number.is_i64()
                    && !number.is_u64()
                    && float.fract() == 0.0
                    && float.abs() < 9.0e15 =>
            {
                Value::Number(Number::from(float as i64))
            }
            _ => Value::Number(number),
        },
        Value::Array(items) => Value::Array(items.into_iter().map(js_numbers).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, js_numbers(item)))
                .collect(),
        ),
        other => other,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Coercion
// ---------------------------------------------------------------------------------------------------------------

fn coerce(schema: &Value, value: Value) -> Value {
    let value = drop_nulls(schema, value);
    let value = convert(schema, value);
    coerce_types(schema, value)
}

fn property<'a>(schema: &'a Value, key: &str) -> Option<&'a Value> {
    schema.get("properties")?.get(key)
}

fn required(schema: &Value, key: &str) -> bool {
    schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|name| name == key))
}

fn passes(schema: &Value, value: &Value) -> bool {
    let mut failures = Vec::new();
    walk(schema, value, "", false, &mut failures);
    failures.is_empty()
}

/// Pass 1: a null in an optional property whose schema rejects null is dropped, as if omitted.
fn drop_nulls(schema: &Value, value: Value) -> Value {
    match value {
        Value::Array(items) => match schema.get("items").filter(|items| items.is_object()) {
            Some(items_schema) => Value::Array(
                items
                    .into_iter()
                    .map(|item| drop_nulls(items_schema, item))
                    .collect(),
            ),
            None => Value::Array(items),
        },
        Value::Object(map) => {
            let additional = schema
                .get("additionalProperties")
                .filter(|schema| schema.is_object());
            let mut out = Map::new();
            for (key, item) in map {
                match property(schema, &key) {
                    Some(declared) => {
                        if item.is_null()
                            && !required(schema, &key)
                            && !passes(declared, &Value::Null)
                        {
                            continue;
                        }
                        out.insert(key, drop_nulls(declared, item));
                    }
                    None => {
                        let item = match additional {
                            Some(extra) => drop_nulls(extra, item),
                            None => item,
                        };
                        out.insert(key, item);
                    }
                }
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Pass 2: TypeBox's `Value.Convert`, keyed on the schema's keywords.
fn convert(schema: &Value, value: Value) -> Value {
    let Some(node) = schema.as_object() else {
        return value;
    };
    if let Some(literal) = node.get("const") {
        return convert_literal(literal, value);
    }
    if let Some(members) = node.get("enum").and_then(Value::as_array) {
        if members.contains(&value) {
            return value;
        }
        for member in members {
            let candidate = convert_literal(member, value.clone());
            if candidate != value && passes(schema, &candidate) {
                return candidate;
            }
        }
        return value;
    }
    if ["anyOf", "oneOf", "allOf", "$ref"]
        .iter()
        .any(|keyword| node.contains_key(*keyword))
    {
        return value;
    }
    match node.get("type") {
        None => {
            if node.contains_key("properties") {
                convert_object(schema, value)
            } else if node.contains_key("items") {
                convert_array(schema, value)
            } else {
                value
            }
        }
        Some(Value::String(name)) => match name.as_str() {
            "string" => match value {
                Value::String(_) => value,
                other => try_string(&other).map_or(other, Value::String),
            },
            "number" => match &value {
                Value::Number(_) => value,
                other => try_number(other).map_or(value, number),
            },
            "integer" => match &value {
                Value::Number(found) => match found.as_f64() {
                    Some(float) if float.is_finite() && float.trunc() != float => {
                        number(float.trunc())
                    }
                    _ => value,
                },
                other => try_number(other).map_or(value, |float| number(float.trunc())),
            },
            "boolean" => match &value {
                Value::Bool(_) => value,
                other => try_boolean(other).map_or(value, Value::Bool),
            },
            "null" => {
                if value.is_null() {
                    value
                } else if try_null(&value) {
                    Value::Null
                } else {
                    value
                }
            }
            "array" => convert_array(schema, value),
            "object" => convert_object(schema, value),
            _ => value,
        },
        Some(_) => value,
    }
}

fn convert_array(schema: &Value, value: Value) -> Value {
    let items = schema.get("items").filter(|items| items.is_object());
    match value {
        Value::Array(list) => match items {
            Some(items) => {
                Value::Array(list.into_iter().map(|item| convert(items, item)).collect())
            }
            None => Value::Array(list),
        },
        single => Value::Array(vec![match items {
            Some(items) => convert(items, single),
            None => single,
        }]),
    }
}

fn convert_object(schema: &Value, value: Value) -> Value {
    let Value::Object(map) = value else {
        return value;
    };
    let additional = schema
        .get("additionalProperties")
        .filter(|schema| schema.is_object());
    Value::Object(
        map.into_iter()
            .map(|(key, item)| {
                let next = match (property(schema, &key), additional) {
                    (Some(declared), _) => convert(declared, item),
                    (None, Some(extra)) => convert(extra, item),
                    (None, None) => item,
                };
                (key, next)
            })
            .collect(),
    )
}

/// A literal (`const`, an enum value) taken from a value of another type that converts to exactly it.
fn convert_literal(literal: &Value, value: Value) -> Value {
    if *literal == value {
        return value;
    }
    match literal {
        Value::String(want) => {
            if let Some(text) = try_string(&value).filter(|text| text == want) {
                return Value::String(text);
            }
        }
        Value::Bool(want) => {
            if let Some(found) = try_boolean(&value).filter(|found| found == want) {
                return Value::Bool(found);
            }
        }
        Value::Number(want) => {
            if let (Some(want), Some(found)) = (want.as_f64(), try_number(&value)) {
                if found == want {
                    return number(found);
                }
            }
        }
        _ => {}
    }
    value
}

fn number(float: f64) -> Value {
    if float.fract() == 0.0 && float.abs() < 9.0e15 {
        return Value::Number(Number::from(float as i64));
    }
    Number::from_f64(float).map_or(Value::Null, Value::Number)
}

fn try_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".to_owned()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::String(text) => Some(text.clone()),
        Value::Number(found) => found
            .as_f64()
            .filter(|float| float.is_finite())
            .map(js_string),
        _ => None,
    }
}

fn try_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::String(text) => try_number_of_string(text),
        Value::Number(found) => found.as_f64().filter(|float| float.is_finite()),
        _ => None,
    }
}

fn try_number_of_string(text: &str) -> Option<f64> {
    let parsed = js_number(text);
    if parsed.is_finite() {
        return Some(parsed);
    }
    match text.to_lowercase().as_str() {
        "false" => return Some(0.0),
        "true" => return Some(1.0),
        _ => {}
    }
    safe_big_int(text)
}

/// TypeBox's `TryBigInt` of a string, as a number when it is a safe integer: `12n`, `12.5` (truncated) or `12`.
fn safe_big_int(text: &str) -> Option<f64> {
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let digits = if let Some(rest) = body.strip_suffix('n') {
        rest
    } else if let Some((whole, fraction)) = body.split_once('.') {
        if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        whole
    } else {
        body
    };
    let canonical = digits == "0"
        || (!digits.is_empty()
            && !digits.starts_with('0')
            && digits.bytes().all(|byte| byte.is_ascii_digit()));
    if !canonical || digits.len() > 16 || (digits.len() == 16 && digits > "9007199254740991") {
        return None;
    }
    let magnitude = digits.parse::<u64>().ok()? as f64;
    Some(if negative && magnitude != 0.0 {
        -magnitude
    } else {
        magnitude
    })
}

fn try_boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Null => Some(false),
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.as_str() {
            "0" => Some(false),
            "1" => Some(true),
            other => match other.to_lowercase().as_str() {
                "false" => Some(false),
                "true" => Some(true),
                _ => None,
            },
        },
        Value::Number(found) => match found.as_f64() {
            Some(float) if float == 0.0 => Some(false),
            Some(float) if float == 1.0 => Some(true),
            _ => None,
        },
        _ => None,
    }
}

fn try_null(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::String(text) => {
            text.is_empty()
                || text == "0"
                || matches!(text.to_lowercase().as_str(), "undefined" | "null")
        }
        Value::Number(found) => found.as_f64() == Some(0.0),
        _ => false,
    }
}

/// Pass 3: Ajv's primitive coercion by `type`, for what pass 2 left (a type list such as `["string", "null"]`).
fn coerce_types(schema: &Value, value: Value) -> Value {
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(name)) => vec![name.as_str()],
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let mut next = value;
    if !types.is_empty() && (types.len() == 1 || !types.iter().any(|name| has_type(&next, name))) {
        for name in &types {
            let candidate = coerce_primitive(&next, name);
            if candidate != next {
                next = candidate;
                break;
            }
        }
    }
    match next {
        Value::Object(map) if types.contains(&"object") => {
            let additional = schema
                .get("additionalProperties")
                .filter(|schema| schema.is_object());
            Value::Object(
                map.into_iter()
                    .map(|(key, item)| {
                        let item = match (property(schema, &key), additional) {
                            (Some(declared), _) => coerce_types(declared, item),
                            (None, Some(extra)) => coerce_types(extra, item),
                            (None, None) => item,
                        };
                        (key, item)
                    })
                    .collect(),
            )
        }
        Value::Array(list) if types.contains(&"array") => {
            match schema.get("items").filter(|items| items.is_object()) {
                Some(items) => Value::Array(
                    list.into_iter()
                        .map(|item| coerce_types(items, item))
                        .collect(),
                ),
                None => Value::Array(list),
            }
        }
        other => other,
    }
}

fn has_type(value: &Value, name: &str) -> bool {
    match name {
        "number" => value.is_number(),
        "integer" => value
            .as_f64()
            .is_some_and(|float| float.is_finite() && float.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn coerce_primitive(value: &Value, name: &str) -> Value {
    match name {
        "number" | "integer" => {
            if value.is_null() {
                return number(0.0);
            }
            if let Value::String(text) = value {
                if !text.trim_matches(js_space).is_empty() {
                    let parsed = js_number(text);
                    if (name == "number" && parsed.is_finite())
                        || (name == "integer" && parsed.is_finite() && parsed.fract() == 0.0)
                    {
                        return number(parsed);
                    }
                }
            }
            if let Value::Bool(flag) = value {
                return number(f64::from(u8::from(*flag)));
            }
        }
        "boolean" => {
            if value.is_null() {
                return Value::Bool(false);
            }
            match value {
                Value::String(text) if text == "true" => return Value::Bool(true),
                Value::String(text) if text == "false" => return Value::Bool(false),
                Value::Number(found) if found.as_f64() == Some(1.0) => return Value::Bool(true),
                Value::Number(found) if found.as_f64() == Some(0.0) => return Value::Bool(false),
                _ => {}
            }
        }
        "string" => {
            if value.is_null() {
                return Value::String(String::new());
            }
            match value {
                Value::Number(found) => {
                    if let Some(float) = found.as_f64() {
                        return Value::String(js_string(float));
                    }
                }
                Value::Bool(flag) => return Value::String(flag.to_string()),
                _ => {}
            }
        }
        "null" => match value {
            Value::String(text) if text.is_empty() => return Value::Null,
            Value::Bool(false) => return Value::Null,
            Value::Number(found) if found.as_f64() == Some(0.0) => return Value::Null,
            _ => {}
        },
        _ => {}
    }
    value.clone()
}

// ---------------------------------------------------------------------------------------------------------------
// JavaScript's number and string conversions
// ---------------------------------------------------------------------------------------------------------------

/// JavaScript's WhiteSpace and LineTerminator.
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\u{b}'
            | '\u{c}'
            | ' '
            | '\u{a0}'
            | '\u{feff}'
            | '\n'
            | '\r'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// `+text` in JavaScript: NaN when the text is no number.
fn js_number(text: &str) -> f64 {
    let text = text.trim_matches(js_space);
    if text.is_empty() {
        return 0.0;
    }
    let radix = |prefix: &str, base: u32| -> Option<f64> {
        let digits = text
            .strip_prefix(prefix)
            .or_else(|| text.strip_prefix(&prefix.to_uppercase()))?;
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(base)) {
            return Some(f64::NAN);
        }
        Some(digits.chars().fold(0.0, |total, c| {
            total * f64::from(base) + f64::from(c.to_digit(base).unwrap_or(0))
        }))
    };
    for (prefix, base) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(found) = radix(prefix, base) {
            return found;
        }
    }
    let (sign, body) = match text.as_bytes().first() {
        Some(b'+') => (1.0, &text[1..]),
        Some(b'-') => (-1.0, &text[1..]),
        _ => (1.0, text),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    let bytes = body.as_bytes();
    let mut index = 0;
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let whole = digits(index);
    index += whole;
    let mut fraction = 0;
    if bytes.get(index) == Some(&b'.') {
        fraction = digits(index + 1);
        index += 1 + fraction;
    }
    if whole + fraction == 0 {
        return f64::NAN;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut at = index + 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent = digits(at);
        if exponent == 0 {
            return f64::NAN;
        }
        index = at + exponent;
    }
    if index != bytes.len() {
        return f64::NAN;
    }
    body.parse::<f64>().map_or(f64::NAN, |parsed| sign * parsed)
}

/// `String(n)` in JavaScript.
fn js_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_owned();
    }
    if n == 0.0 {
        return "0".to_owned();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    let shortest = format!("{:e}", n.abs());
    let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n10 = exponent.parse::<i32>().unwrap_or(0) + 1;
    let body = if k <= n10 && n10 <= 21 {
        format!("{digits}{}", "0".repeat((n10 - k) as usize))
    } else if 0 < n10 && n10 <= 21 {
        format!("{}.{}", &digits[..n10 as usize], &digits[n10 as usize..])
    } else if -6 < n10 && n10 <= 0 {
        format!("0.{}{digits}", "0".repeat((-n10) as usize))
    } else {
        let e = n10 - 1;
        let sign_e = if e < 0 { "-" } else { "+" };
        if k == 1 {
            format!("{digits}e{sign_e}{}", e.abs())
        } else {
            format!("{}.{}e{sign_e}{}", &digits[..1], &digits[1..], e.abs())
        }
    };
    format!("{sign}{body}")
}

// ---------------------------------------------------------------------------------------------------------------
// What still fails
// ---------------------------------------------------------------------------------------------------------------

fn pointer(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(found) => match found.as_f64() {
            Some(float) if float.fract() == 0.0 => "integer",
            _ => "number",
        },
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn limit(node: &Value, keyword: &str) -> Option<f64> {
    node.get(keyword).and_then(Value::as_f64)
}

fn add(out: &mut Vec<Failure>, at: &str, message: String) {
    out.push(Failure {
        path: at.to_owned(),
        message,
    });
}

fn walk(schema: &Value, value: &Value, path: &str, sorted: bool, out: &mut Vec<Failure>) {
    if let Some(allowed) = schema.as_bool() {
        if !allowed {
            out.push(Failure {
                path: path.to_owned(),
                message: "no value is allowed here".to_owned(),
            });
        }
        return;
    }
    let Some(node) = schema.as_object() else {
        return;
    };
    if let Some(declared) = node.get("type") {
        let names: Vec<&Value> = match declared {
            Value::Array(list) => list.iter().collect(),
            single => vec![single],
        };
        if !names
            .iter()
            .any(|name| name.as_str().is_some_and(|name| has_type(value, name)))
        {
            let joined: Vec<String> = names
                .iter()
                .map(|name| {
                    name.as_str()
                        .map_or_else(|| name.to_string(), str::to_owned)
                })
                .collect();
            add(
                out,
                path,
                format!("expected {}, got {}", joined.join(" or "), type_name(value)),
            );
            return;
        }
    }
    if let Some(members) = node.get("enum").and_then(Value::as_array) {
        if !members.contains(value) {
            add(
                out,
                path,
                format!("expected one of {}", list_values(members)),
            );
        }
    }
    if let Some(literal) = node.get("const") {
        if literal != value {
            add(out, path, format!("expected {}", stringify(literal)));
        }
    }
    if let Value::String(text) = value {
        let length = text.chars().count() as f64;
        if let Some(min) = limit(schema, "minLength").filter(|min| length < *min) {
            add(
                out,
                path,
                format!("expected at least {} characters", js_string(min)),
            );
        }
        if let Some(max) = limit(schema, "maxLength").filter(|max| length > *max) {
            add(
                out,
                path,
                format!("expected at most {} characters", js_string(max)),
            );
        }
        if let Some(pattern) = node.get("pattern").and_then(Value::as_str) {
            if regex::Regex::new(pattern).is_ok_and(|re| !re.is_match(text)) {
                add(out, path, format!("expected to match {pattern}"));
            }
        }
    }
    if let Some(float) = value.as_f64().filter(|_| value.is_number()) {
        if let Some(min) = limit(schema, "minimum").filter(|min| float < *min) {
            add(out, path, format!("expected >= {}", js_string(min)));
        }
        if let Some(max) = limit(schema, "maximum").filter(|max| float > *max) {
            add(out, path, format!("expected <= {}", js_string(max)));
        }
    }
    if let Value::Object(map) = value {
        if let Some(names) = node.get("required").and_then(Value::as_array) {
            for name in names.iter().filter_map(Value::as_str) {
                if !map.contains_key(name) {
                    add(out, &pointer(path, name), "missing".to_owned());
                }
            }
        }
        let properties = node.get("properties").and_then(Value::as_object);
        if let Some(properties) = properties {
            let mut nested = Vec::new();
            let mut keys: Vec<&String> = properties.keys().collect();
            if sorted {
                keys.sort();
            }
            for key in keys {
                if let Some(item) = map.get(key) {
                    walk(
                        &properties[key],
                        item,
                        &pointer(path, key),
                        sorted,
                        &mut nested,
                    );
                }
            }
            out.extend(nested);
        }
        let additional = node.get("additionalProperties");
        for (key, item) in map {
            if properties.is_some_and(|properties| properties.contains_key(key)) {
                continue;
            }
            match additional {
                Some(Value::Bool(false)) => out.push(Failure {
                    path: pointer(path, key),
                    message: "unknown field".to_owned(),
                }),
                Some(extra) if !extra.is_boolean() => {
                    walk(extra, item, &pointer(path, key), sorted, out)
                }
                _ => {}
            }
        }
        let count = map.len() as f64;
        if let Some(min) = limit(schema, "minProperties").filter(|min| count < *min) {
            out.push(Failure {
                path: path.to_owned(),
                message: format!("expected at least {} properties", js_string(min)),
            });
        }
        if let Some(max) = limit(schema, "maxProperties").filter(|max| count > *max) {
            out.push(Failure {
                path: path.to_owned(),
                message: format!("expected at most {} properties", js_string(max)),
            });
        }
    }
    if let Value::Array(items) = value {
        if let Some(declared) = node
            .get("items")
            .filter(|items| items.is_object() || items.is_boolean())
        {
            for (index, item) in items.iter().enumerate() {
                walk(declared, item, &format!("{path}/{index}"), sorted, out);
            }
        }
        let count = items.len() as f64;
        if let Some(min) = limit(schema, "minItems").filter(|min| count < *min) {
            out.push(Failure {
                path: path.to_owned(),
                message: format!("expected at least {} items", js_string(min)),
            });
        }
        if let Some(max) = limit(schema, "maxItems").filter(|max| count > *max) {
            out.push(Failure {
                path: path.to_owned(),
                message: format!("expected at most {} items", js_string(max)),
            });
        }
    }
}

/// `JSON.stringify(value)`.
fn stringify(value: &Value) -> String {
    serde_json::to_string(&js_numbers(value.clone())).unwrap_or_default()
}

/// At most twenty values as JSON, then how many more there are.
fn list_values(values: &[Value]) -> String {
    if values.len() <= 20 {
        return stringify(&Value::Array(values.to_vec()));
    }
    let listed = stringify(&Value::Array(values[..20].to_vec()));
    format!(
        "{}, ... and {} more]",
        &listed[..listed.len() - 1],
        values.len() - 20
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "maxLength": 4},
                "count": {"type": "integer", "minimum": 1},
                "flag": {"type": "boolean"},
                "tags": {"type": "array", "items": {"type": "string"}, "maxItems": 2},
                "mode": {"type": "string", "enum": ["a", "b"]},
                "note": {"type": ["string", "null"]},
            },
            "required": ["name"],
            "additionalProperties": false,
        })
    }

    fn run(args: Value) -> Result<Option<Value>, String> {
        parse("probe", &schema(), &args.to_string())
            .map(|coerced| coerced.map(|text| serde_json::from_str(&text).unwrap()))
    }

    #[test]
    fn coerces_loosely_typed_values() {
        let coerced = run(json!({"name": 7, "count": "3", "flag": "TRUE", "tags": "x", "note": 5}))
            .unwrap()
            .unwrap();
        assert_eq!(
            coerced,
            json!({"name": "7", "count": 3, "flag": true, "tags": ["x"], "note": "5"})
        );
        assert_eq!(run(json!({"name": "ok", "note": null})).unwrap(), None);
    }

    #[test]
    fn drops_a_null_for_an_optional_property() {
        let coerced = run(json!({"name": "ok", "count": null, "mode": null}))
            .unwrap()
            .unwrap();
        assert_eq!(coerced, json!({"name": "ok"}));
    }

    #[test]
    fn explains_each_failure_as_go_does() {
        let refused = run(
            json!({"count": 0, "mode": "c", "tags": ["a", "b", "c"], "zz": 1, "name": "toolong"}),
        )
        .unwrap_err();
        assert_eq!(
            refused,
            "Validation failed for tool \"probe\":\n  - count: expected >= 1\n  - mode: expected one of [\"a\",\"b\"]\n  - name: expected at most 4 characters\n  - tags: expected at most 2 items\n  - zz: unknown field\n\nReceived arguments:\n{\n  \"count\": 0,\n  \"mode\": \"c\",\n  \"tags\": [\n    \"a\",\n    \"b\",\n    \"c\"\n  ],\n  \"zz\": 1,\n  \"name\": \"toolong\"\n}"
        );
        assert!(run(json!({})).unwrap_err().contains("  - name: missing"));
        assert!(
            run(json!([1]))
                .unwrap_err()
                .contains("  - root: expected object, got array")
        );
        assert!(
            run(json!({"name": {"k": 1}}))
                .unwrap_err()
                .contains("  - name: expected string, got object")
        );
    }

    #[test]
    fn writes_numbers_as_javascript_does() {
        assert_eq!(js_string(3.0), "3");
        assert_eq!(js_string(0.1), "0.1");
        assert_eq!(js_string(1e21), "1e+21");
        assert_eq!(js_string(1.5e-7), "1.5e-7");
        assert_eq!(js_string(-12.25), "-12.25");
        assert_eq!(js_number(" 0x1F "), 31.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert!(js_number("1_000").is_nan());
        assert!(js_number("-0x1").is_nan());
        assert_eq!(js_number(""), 0.0);
    }
}
