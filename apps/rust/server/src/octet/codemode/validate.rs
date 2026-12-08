//! Validation of a nested tool call's arguments against the tool's schema, with the message layout of PiG's
//! validateToolArguments. It coerces what pi-schema coerces for scalars (a numeric string for a number, a scalar for a
//! one-item array) and checks type, required, enum, bounds, uniqueness, additional properties and local references.
//! Formats, patterns and other combinators are accepted without a check.

use super::js::{self, J, Obj};

struct Failure {
    path: String,
    message: String,
}

fn kind_of(value: &J) -> &'static str {
    match value {
        J::Null => "null",
        J::Bool(_) => "boolean",
        J::Num(n) if n.fract() == 0.0 => "integer",
        J::Num(_) => "number",
        J::Str(_) => "string",
        J::Arr(_) => "array",
        J::Obj(_) => "object",
    }
}

fn pointer(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn resolve<'a>(root: &'a J, reference: &str) -> Option<&'a J> {
    let rest = reference.strip_prefix('#')?;
    let mut node = root;
    for part in rest.split('/').filter(|part| !part.is_empty()) {
        let key = part.replace("~1", "/").replace("~0", "~");
        node = match node {
            J::Obj(object) => object.get(&key)?,
            J::Arr(items) => items.get(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(node)
}

fn types_of(schema: &Obj) -> Vec<String> {
    match schema.get("type") {
        Some(J::Str(kind)) => vec![kind.clone()],
        Some(J::Arr(kinds)) => kinds
            .iter()
            .filter_map(|kind| match kind {
                J::Str(kind) => Some(kind.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn matches_type(kind: &str, value: &J) -> bool {
    match kind {
        "string" => matches!(value, J::Str(_)),
        "number" => matches!(value, J::Num(_)),
        "integer" => matches!(value, J::Num(n) if n.fract() == 0.0),
        "boolean" => matches!(value, J::Bool(_)),
        "null" => matches!(value, J::Null),
        "array" => matches!(value, J::Arr(_)),
        "object" => matches!(value, J::Obj(_)),
        _ => true,
    }
}

fn coerce(kind: &str, value: &J) -> Option<J> {
    match (kind, value) {
        ("number" | "integer", J::Str(text)) => {
            let trimmed = js::trim(text);
            if trimmed.is_empty() {
                return None;
            }
            let n: f64 = trimmed.parse().ok()?;
            (n.is_finite() && (kind == "number" || n.fract() == 0.0)).then_some(J::Num(n))
        }
        ("number" | "integer", J::Bool(b)) => Some(J::Num(if *b { 1.0 } else { 0.0 })),
        ("boolean", J::Str(text)) => match text.as_str() {
            "true" => Some(J::Bool(true)),
            "false" => Some(J::Bool(false)),
            _ => None,
        },
        ("boolean", J::Num(n)) if *n == 1.0 || *n == 0.0 => Some(J::Bool(*n == 1.0)),
        ("string", J::Num(n)) => Some(J::Str(js::number(*n))),
        ("string", J::Bool(b)) => Some(J::Str(b.to_string())),
        ("null", J::Str(text)) if text.is_empty() => Some(J::Null),
        _ => None,
    }
}

fn list_values(values: &[J]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(js::stringify)
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn visit(root: &J, schema: &J, value: &J, path: &str, out: &mut Vec<Failure>, depth: usize) -> J {
    let J::Obj(node) = schema else {
        if matches!(schema, J::Bool(false)) {
            out.push(Failure {
                path: path.to_owned(),
                message: "no value is allowed here".into(),
            });
        }
        return value.clone();
    };
    if depth > 64 {
        return value.clone();
    }
    if let Some(J::Str(reference)) = node.get("$ref") {
        return match resolve(root, reference) {
            Some(target) => visit(root, target, value, path, out, depth + 1),
            None => {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("unresolved reference {reference}"),
                });
                value.clone()
            }
        };
    }
    let mut value = value.clone();
    for key in ["anyOf", "oneOf"] {
        if let Some(J::Arr(variants)) = node.get(key) {
            let mut first_ok: Option<J> = None;
            for variant in variants {
                let mut trial = Vec::new();
                let coerced = visit(root, variant, &value, path, &mut trial, depth + 1);
                if trial.is_empty() {
                    first_ok = Some(coerced);
                    break;
                }
            }
            match first_ok {
                Some(coerced) => value = coerced,
                None if !variants.is_empty() => out.push(Failure {
                    path: path.to_owned(),
                    message: "matches no alternative".into(),
                }),
                None => {}
            }
        }
    }
    let kinds = types_of(node);
    if !kinds.is_empty() && !kinds.iter().any(|kind| matches_type(kind, &value)) {
        let coerced = kinds
            .iter()
            .find_map(|kind| coerce(kind, &value))
            .or_else(|| {
                // One value for an array is the array of it.
                (kinds.iter().any(|kind| kind == "array") && !matches!(value, J::Arr(_)))
                    .then(|| J::Arr(vec![value.clone()]))
            });
        match coerced {
            Some(coerced) => value = coerced,
            None => {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected {}, got {}", kinds.join(" | "), kind_of(&value)),
                });
                return value;
            }
        }
    }
    if let Some(J::Arr(options)) = node.get("enum")
        && !options.contains(&value)
    {
        out.push(Failure {
            path: path.to_owned(),
            message: format!("expected one of {}", list_values(options)),
        });
    }
    if let Some(constant) = node.get("const")
        && *constant != value
    {
        out.push(Failure {
            path: path.to_owned(),
            message: format!("expected {}", js::stringify(constant)),
        });
    }
    match &mut value {
        J::Num(n) => {
            let bound = |key: &str| match node.get(key) {
                Some(J::Num(limit)) => Some(*limit),
                _ => None,
            };
            if let Some(limit) = bound("minimum")
                && *n < limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected >= {}", js::number(limit)),
                });
            }
            if let Some(limit) = bound("maximum")
                && *n > limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected <= {}", js::number(limit)),
                });
            }
            if let Some(limit) = bound("exclusiveMinimum")
                && *n <= limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected > {}", js::number(limit)),
                });
            }
            if let Some(limit) = bound("exclusiveMaximum")
                && *n >= limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected < {}", js::number(limit)),
                });
            }
        }
        J::Str(text) => {
            let units = js::length(text);
            if let Some(J::Num(limit)) = node.get("minLength")
                && (units as f64) < *limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected at least {} characters", js::number(*limit)),
                });
            }
            if let Some(J::Num(limit)) = node.get("maxLength")
                && (units as f64) > *limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected at most {} characters", js::number(*limit)),
                });
            }
        }
        J::Arr(items) => {
            if let Some(J::Num(limit)) = node.get("minItems")
                && (items.len() as f64) < *limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected at least {} items", js::number(*limit)),
                });
            }
            if let Some(J::Num(limit)) = node.get("maxItems")
                && (items.len() as f64) > *limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected at most {} items", js::number(*limit)),
                });
            }
            if let Some(item_schema) = node.get("items") {
                for (index, item) in items.iter_mut().enumerate() {
                    *item = visit(
                        root,
                        item_schema,
                        item,
                        &pointer(path, &index.to_string()),
                        out,
                        depth + 1,
                    );
                }
            }
            if matches!(node.get("uniqueItems"), Some(J::Bool(true))) {
                let mut seen: Vec<&J> = Vec::new();
                let mut repeated = false;
                for item in items.iter() {
                    if seen.contains(&item) {
                        repeated = true;
                    }
                    seen.push(item);
                }
                if repeated {
                    out.push(Failure {
                        path: path.to_owned(),
                        message: "expected unique items".into(),
                    });
                }
            }
        }
        J::Obj(object) => {
            if let Some(J::Arr(required)) = node.get("required") {
                for name in required {
                    if let J::Str(name) = name
                        && object.get(name).is_none()
                    {
                        out.push(Failure {
                            path: pointer(path, name),
                            message: "missing".into(),
                        });
                    }
                }
            }
            let properties = match node.get("properties") {
                Some(J::Obj(properties)) => Some(properties),
                _ => None,
            };
            if let Some(properties) = properties {
                for name in properties.order() {
                    if let Some(member) = object.get(name) {
                        let coerced = visit(
                            root,
                            &properties.vals[name],
                            member,
                            &pointer(path, name),
                            out,
                            depth + 1,
                        );
                        object.vals.insert(name.to_owned(), coerced);
                    }
                }
            }
            if matches!(node.get("additionalProperties"), Some(J::Bool(false))) {
                for key in object.order() {
                    if properties.is_none_or(|properties| properties.get(key).is_none()) {
                        out.push(Failure {
                            path: pointer(path, key),
                            message: "unknown field".into(),
                        });
                    }
                }
            } else if let Some(extra @ J::Obj(_)) = node.get("additionalProperties") {
                let keys: Vec<String> = object.order().into_iter().map(str::to_owned).collect();
                for key in keys {
                    if properties.is_none_or(|properties| properties.get(&key).is_none()) {
                        let member = object.vals[&key].clone();
                        let coerced =
                            visit(root, extra, &member, &pointer(path, &key), out, depth + 1);
                        object.vals.insert(key, coerced);
                    }
                }
            }
        }
        _ => {}
    }
    value
}

/// JSON.stringify(value, null, 2).
pub(crate) fn pretty(value: &J) -> String {
    let mut out = String::new();
    pretty_at(value, 0, &mut out);
    out
}

fn dotted(pointer: &str) -> String {
    if pointer.is_empty() {
        return "root".into();
    }
    pointer[1..]
        .split('/')
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>()
        .join(".")
}

fn pretty_at(value: &J, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth + 1);
    let end = "  ".repeat(depth);
    match value {
        J::Arr(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                out.push_str(&pad);
                pretty_at(item, depth + 1, out);
                out.push_str(if index + 1 < items.len() { ",\n" } else { "\n" });
            }
            out.push_str(&end);
            out.push(']');
        }
        J::Obj(object) if !object.keys.is_empty() => {
            out.push_str("{\n");
            let keys = object.order();
            for (index, key) in keys.iter().enumerate() {
                out.push_str(&format!("{pad}{}: ", js::quote(key)));
                pretty_at(&object.vals[*key], depth + 1, out);
                out.push_str(if index + 1 < keys.len() { ",\n" } else { "\n" });
            }
            out.push_str(&end);
            out.push('}');
        }
        other => out.push_str(&js::stringify(other)),
    }
}

/// The arguments the tool runs with, or the message the model sees. The text comes back as it came in when nothing
/// was coerced.
pub(crate) fn arguments(tool: &str, schema: &str, args: &str) -> Result<String, String> {
    let Some(value) = js::parse(args) else {
        return Err(format!(
            "Validation failed for tool \"{tool}\":\n  - invalid JSON\n\nReceived arguments:\n{args}"
        ));
    };
    let root = js::parse(schema).unwrap_or(J::Obj(Obj::default()));
    let mut failures = Vec::new();
    let coerced = visit(&root, &root, &value, "", &mut failures, 0);
    if !failures.is_empty() {
        let mut message = format!("Validation failed for tool \"{tool}\":\n");
        message.push_str(
            &failures
                .iter()
                .map(|failure| format!("  - {}: {}", dotted(&failure.path), failure.message))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        message.push_str("\n\nReceived arguments:\n");
        pretty_at(&value, 0, &mut message);
        return Err(message);
    }
    if coerced == value {
        return Ok(args.to_owned());
    }
    Ok(js::stringify(&coerced))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = r#"{"type":"object","properties":{"a":{"type":"number"},"b":{"type":"integer"}},"required":["a"]}"#;

    #[test]
    fn reports_go_s_layout() {
        let message = arguments("docs__sum", SUM, r#"{"b":"x"}"#).unwrap_err();
        assert_eq!(
            message,
            "Validation failed for tool \"docs__sum\":\n  - a: missing\n  - b: expected integer, got string\n\nReceived arguments:\n{\n  \"b\": \"x\"\n}"
        );
    }

    #[test]
    fn coerces_a_numeric_string() {
        assert_eq!(arguments("t", SUM, r#"{"a":"2"}"#).unwrap(), r#"{"a":2}"#);
        assert_eq!(arguments("t", SUM, r#"{"a":2}"#).unwrap(), r#"{"a":2}"#);
    }
}
