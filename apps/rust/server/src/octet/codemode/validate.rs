//! Validation of a nested tool call's arguments against the tool's schema, with the message layout of PiG's
//! validateToolArguments. It coerces what pi-schema coerces for scalars (a numeric string for a number, a scalar for a
//! one-item array) and checks what pi-schema's explain walk reports: type, enum, const, string, number, object and
//! array keywords, the combinators and local references, and the formats of formats.rs.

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

pub(super) fn resolve<'a>(root: &'a J, reference: &str) -> Option<&'a J> {
    let rest = reference.strip_prefix('#')?;
    if !rest.is_empty() && !rest.starts_with('/') {
        // A plain name: the schema that declares it as its $anchor or $dynamicAnchor (the last, as pi-schema indexes).
        let mut found = None;
        anchored(root, rest, &mut found);
        return found;
    }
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

/// Every subschema in pi-schema's indexing order that names itself with the anchor.
fn anchored<'a>(node: &'a J, name: &str, found: &mut Option<&'a J>) {
    let J::Obj(object) = node else {
        return;
    };
    for key in ["$anchor", "$dynamicAnchor"] {
        if matches!(object.get(key), Some(J::Str(anchor)) if anchor == name) {
            *found = Some(node);
        }
    }
    for key in [
        "not",
        "if",
        "then",
        "else",
        "contains",
        "additionalProperties",
        "additionalItems",
        "propertyNames",
        "unevaluatedProperties",
        "unevaluatedItems",
        "contentSchema",
    ] {
        if let Some(child) = object.get(key) {
            anchored(child, name, found);
        }
    }
    for key in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
        "dependencies",
    ] {
        if let Some(J::Obj(map)) = object.get(key) {
            for name_key in map.order() {
                anchored(&map.vals[name_key], name, found);
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf", "prefixItems", "items"] {
        if let Some(J::Arr(list)) = object.get(key) {
            for child in list {
                anchored(child, name, found);
            }
        }
    }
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

/// JavaScript's Number(text): surrounding whitespace is ignored, an empty string is 0, and 0x, 0o and 0b are literals.
pub(super) fn js_number(text: &str) -> Option<f64> {
    let trimmed = js::trim(text);
    if trimmed.is_empty() {
        return Some(0.0);
    }
    let radix = |prefix: &str, base: u32| {
        trimmed
            .strip_prefix(prefix)
            .or_else(|| trimmed.strip_prefix(&prefix.to_uppercase()))
            .map(|digits| u64::from_str_radix(digits, base).ok().map(|n| n as f64))
    };
    if let Some(parsed) = radix("0x", 16)
        .or_else(|| radix("0o", 8))
        .or_else(|| radix("0b", 2))
    {
        return parsed;
    }
    if trimmed
        .chars()
        .any(|c| c.is_alphabetic() && !matches!(c, 'e' | 'E'))
    {
        return None;
    }
    trimmed.parse().ok()
}

/// TypeBox's tryNumber for a value that is not a number already.
pub(super) fn try_number(value: &J) -> Option<f64> {
    match value {
        J::Null => Some(0.0),
        J::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        J::Num(n) => n.is_finite().then_some(*n),
        J::Str(text) => {
            if let Some(n) = js_number(text).filter(|n| n.is_finite()) {
                return Some(n);
            }
            match text.to_lowercase().as_str() {
                "false" => return Some(0.0),
                "true" => return Some(1.0),
                _ => {}
            }
            // 12n, or 12.5 truncated: a safe integer's digits.
            let (negative, rest) = match text.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, text.as_str()),
            };
            let digits = if let Some(digits) = rest.strip_suffix('n') {
                digits
            } else if let Some((whole, fraction)) = rest.split_once('.') {
                if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                whole
            } else {
                rest
            };
            let canonical = digits == "0"
                || (!digits.is_empty()
                    && !digits.starts_with('0')
                    && digits.bytes().all(|b| b.is_ascii_digit()));
            if !canonical
                || digits.len() > 16
                || (digits.len() == 16 && digits > "9007199254740991")
            {
                return None;
            }
            let magnitude: f64 = digits.parse().ok()?;
            Some(if negative && magnitude != 0.0 {
                -magnitude
            } else {
                magnitude
            })
        }
        _ => None,
    }
}

/// TypeBox's tryString.
pub(super) fn try_string(value: &J) -> Option<String> {
    match value {
        J::Null => Some("null".to_owned()),
        J::Bool(b) => Some(b.to_string()),
        J::Str(text) => Some(text.clone()),
        J::Num(n) if n.is_finite() => Some(js::number(*n)),
        _ => None,
    }
}

/// Whether the value has the JSON Schema type; a name that is none of them matches nothing.
pub(super) fn matches_type_strict(kind: &str, value: &J) -> bool {
    matches!(
        kind,
        "string" | "number" | "integer" | "boolean" | "null" | "array" | "object"
    ) && matches_type(kind, value)
}

/// Whether the value passes the schema node as it is.
pub(super) fn accepts_as_is(root: &J, schema: &J, value: &J) -> bool {
    accepts(root, schema, value, 0)
}

pub(super) fn try_boolean(value: &J) -> Option<bool> {
    match value {
        J::Null => Some(false),
        J::Bool(b) => Some(*b),
        J::Str(text) => match text.to_lowercase().as_str() {
            "0" | "false" => Some(false),
            "1" | "true" => Some(true),
            _ => None,
        },
        J::Num(n) if *n == 0.0 => Some(false),
        J::Num(n) if *n == 1.0 => Some(true),
        _ => None,
    }
}

pub(super) fn try_null(value: &J) -> bool {
    match value {
        J::Null => true,
        J::Bool(b) => !b,
        J::Str(text) => matches!(
            text.to_lowercase().as_str(),
            "" | "0" | "undefined" | "null"
        ),
        J::Num(n) => *n == 0.0,
        _ => false,
    }
}

fn list_values(values: &[J]) -> String {
    const LISTED: usize = 20;
    let join = |values: &[J]| {
        format!(
            "[{}]",
            values
                .iter()
                .map(js::stringify)
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    if values.len() <= LISTED {
        return join(values);
    }
    let listed = join(&values[..LISTED]);
    format!(
        "{}, ... and {} more]",
        &listed[..listed.len() - 1],
        values.len() - LISTED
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
    let start = out.len();
    if let Some(J::Str(reference)) = node.get("$ref") {
        return visit_reference(root, node, reference, value, path, out, depth, start);
    }
    let mut value = value.clone();
    let mut later: Vec<Failure> = Vec::new();
    for key in ["anyOf", "oneOf"] {
        if let Some(J::Arr(variants)) = node.get(key) {
            // A value one alternative accepts as it is stays; otherwise the alternatives that accept its conversion count.
            let mut matched: Vec<J> = Vec::new();
            let mut converted: Vec<J> = Vec::new();
            for variant in variants {
                let mut trial = Vec::new();
                let coerced = visit(root, variant, &value, path, &mut trial, depth + 1);
                if trial.is_empty() {
                    if coerced == value {
                        matched.push(coerced);
                    } else {
                        converted.push(coerced);
                    }
                }
            }
            if matched.is_empty() {
                matched = converted;
            }
            let exactly_one = key == "oneOf";
            if matched.len() == 1 || (!exactly_one && !matched.is_empty()) {
                value = matched.swap_remove(0);
            } else if matched.len() > 1 {
                later.push(Failure {
                    path: path.to_owned(),
                    message: "matches more than one alternative".into(),
                });
            } else if !variants.is_empty() {
                later.extend(blame(root, variants, &value, path, depth));
            }
        }
    }
    let kinds = types_of(node);
    if !kinds.is_empty() && !kinds.iter().any(|kind| matches_type(kind, &value)) {
        out.push(Failure {
            path: path.to_owned(),
            message: format!("expected {}, got {}", kinds.join(" or "), kind_of(&value)),
        });
        return value;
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
            if let Some(step) = bound("multipleOf")
                && !is_multiple(*n, step)
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected a multiple of {}", js::number(step)),
                });
            }
        }
        J::Str(text) => {
            let units = text.chars().count();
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
            if let Some(J::Str(pattern)) = node.get("pattern")
                && !super::formats::matches(pattern, text)
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected to match {pattern}"),
                });
            }
            if let Some(J::Str(name)) = node.get("format")
                && super::formats::valid(name, text) == Some(false)
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected format {name}"),
                });
            }
        }
        J::Arr(items) => {
            let (prefix, rest): (&[J], Option<&J>) = match node.get("items") {
                Some(J::Arr(prefix)) => (prefix, node.get("additionalItems")),
                other => match node.get("prefixItems") {
                    Some(J::Arr(prefix)) => (prefix, other),
                    _ => (&[], other),
                },
            };
            for (index, item) in items.iter_mut().enumerate() {
                if let Some(item_schema) = prefix.get(index).or(rest) {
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
            if let Some(contains) = node.get("contains") {
                let low = match node.get("minContains") {
                    Some(J::Num(n)) => *n,
                    _ => 1.0,
                };
                let high = match node.get("maxContains") {
                    Some(J::Num(n)) => *n,
                    _ => f64::INFINITY,
                };
                let count = items
                    .iter()
                    .filter(|item| accepts(root, contains, item, depth))
                    .count() as f64;
                if count < low || count > high {
                    let plural = |n: f64| if n == 1.0 { "item" } else { "items" };
                    out.push(Failure {
                        path: path.to_owned(),
                        message: if high.is_infinite() {
                            format!(
                                "expected at least {} matching {}",
                                js::number(low),
                                plural(low)
                            )
                        } else if low == 0.0 {
                            format!(
                                "expected at most {} matching {}",
                                js::number(high),
                                plural(high)
                            )
                        } else {
                            format!(
                                "expected between {} and {} matching items",
                                js::number(low),
                                js::number(high)
                            )
                        },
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
            let patterns = match node.get("patternProperties") {
                Some(J::Obj(patterns)) => Some(patterns),
                _ => None,
            };
            let keys: Vec<String> = object.order().into_iter().map(str::to_owned).collect();
            for key in &keys {
                let mut declared =
                    properties.is_some_and(|properties| properties.get(key).is_some());
                if let Some(patterns) = patterns {
                    for pattern in patterns.order() {
                        if super::formats::matches(pattern, key) {
                            declared = true;
                            let member = object.vals[key].clone();
                            let coerced = visit(
                                root,
                                &patterns.vals[pattern],
                                &member,
                                &pointer(path, key),
                                out,
                                depth + 1,
                            );
                            object.vals.insert(key.clone(), coerced);
                        }
                    }
                }
                match node.get("additionalProperties") {
                    Some(J::Bool(false)) if !declared => out.push(Failure {
                        path: pointer(path, key),
                        message: "unknown field".into(),
                    }),
                    Some(extra @ J::Obj(_)) if !declared => {
                        let member = object.vals[key].clone();
                        let coerced =
                            visit(root, extra, &member, &pointer(path, key), out, depth + 1);
                        object.vals.insert(key.clone(), coerced);
                    }
                    _ => {}
                }
                if let Some(names) = node.get("propertyNames") {
                    if !accepts(root, names, &J::Str(key.clone()), depth) {
                        out.push(Failure {
                            path: pointer(path, key),
                            message: "invalid property name".into(),
                        });
                    }
                }
            }
            let count = keys.len() as f64;
            if let Some(J::Num(limit)) = node.get("minProperties")
                && count < *limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected at least {} properties", js::number(*limit)),
                });
            }
            if let Some(J::Num(limit)) = node.get("maxProperties")
                && count > *limit
            {
                out.push(Failure {
                    path: path.to_owned(),
                    message: format!("expected at most {} properties", js::number(*limit)),
                });
            }
            let mut dependencies: Vec<(String, &J)> = Vec::new();
            for key in ["dependentRequired", "dependencies"] {
                if let Some(J::Obj(map)) = node.get(key) {
                    for name in map.order() {
                        match dependencies.iter_mut().find(|(known, _)| known == name) {
                            Some(slot) => slot.1 = &map.vals[name],
                            None => dependencies.push((name.to_owned(), &map.vals[name])),
                        }
                    }
                }
            }
            let whole = J::Obj(object.clone());
            for (name, dependency) in dependencies {
                if object.get(&name).is_none() {
                    continue;
                }
                match dependency {
                    J::Arr(required) => {
                        for need in required {
                            if let J::Str(need) = need
                                && object.get(need).is_none()
                            {
                                out.push(Failure {
                                    path: pointer(path, need),
                                    message: format!("required when {name} is present"),
                                });
                            }
                        }
                    }
                    schema => {
                        visit(root, schema, &whole, path, out, depth + 1);
                    }
                }
            }
            if let Some(J::Obj(schemas)) = node.get("dependentSchemas") {
                for name in schemas.order() {
                    if object.get(name).is_some() {
                        visit(root, &schemas.vals[name], &whole, path, out, depth + 1);
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(J::Arr(all)) = node.get("allOf") {
        for branch in all {
            visit(root, branch, &value, path, out, depth + 1);
        }
    }
    out.extend(later);
    if let Some(not) = node.get("not") {
        if accepts(root, not, &value, depth) {
            out.push(Failure {
                path: path.to_owned(),
                message: "must not match the schema in not".into(),
            });
        }
    }
    if let Some(condition) = node.get("if") {
        let branch = if accepts(root, condition, &value, depth) {
            "then"
        } else {
            "else"
        };
        if let Some(branch) = node.get(branch) {
            visit(root, branch, &value, path, out, depth + 1);
        }
    }
    if out.len() == start {
        unevaluated(root, node, &value, path, out, depth);
    }
    if out.len() == start
        && let Some(J::Str(reference)) = node.get("$dynamicRef")
    {
        let refused = resolve(root, reference).is_none_or(|target| {
            let mut trial = Vec::new();
            visit(root, target, &value, path, &mut trial, depth + 1);
            !trial.is_empty()
        });
        if refused {
            out.push(Failure {
                path: path.to_owned(),
                message: "does not match the dynamically referenced schema".into(),
            });
        }
    }
    value
}

/// A schema with a `$ref` and other keywords. pi-schema converts through the reference, then by the type beside it,
/// and explains the converted value: the keywords beside the reference first, the reference's own errors after them.
#[allow(clippy::too_many_arguments)]
fn visit_reference(
    root: &J,
    node: &Obj,
    reference: &str,
    value: &J,
    path: &str,
    out: &mut Vec<Failure>,
    depth: usize,
    start: usize,
) -> J {
    let target = resolve(root, reference);
    let siblings = without(node, &["$ref", "unevaluatedProperties", "unevaluatedItems"]);
    let value = value.clone();
    let mut beside = Vec::new();
    if !siblings.keys.is_empty() {
        visit(
            root,
            &J::Obj(siblings),
            &value,
            path,
            &mut beside,
            depth + 1,
        );
    }
    let typed = types_of(node).len() > 0
        && beside.first().is_some_and(|failure| {
            failure.path == path
                && failure.message.starts_with("expected ")
                && failure.message.contains(", got ")
        });
    out.extend(beside);
    if !typed {
        match target {
            Some(target) => {
                visit(root, target, &value, path, out, depth + 1);
            }
            None => out.push(Failure {
                path: path.to_owned(),
                message: format!("unresolved reference {reference}"),
            }),
        }
        if out.len() == start {
            unevaluated(root, node, &value, path, out, depth);
        }
    }
    value
}

/// A copy of the schema without some keywords.
fn without(node: &Obj, drop: &[&str]) -> Obj {
    let mut copy = node.clone();
    for key in drop {
        copy.vals.remove(*key);
        copy.keys.retain(|name| name != key);
    }
    copy
}

/// What a schema evaluated of a value, as pi-schema's annotations record it for unevaluatedProperties and
/// unevaluatedItems: property names (or all of them), the evaluated item prefix and the items `contains` matched.
#[derive(Default, Clone)]
struct Evaluated {
    props: std::collections::BTreeSet<String>,
    all_props: bool,
    items: usize,
    all_items: bool,
    indexes: std::collections::BTreeSet<usize>,
}

impl Evaluated {
    fn merge(&mut self, other: &Evaluated) {
        self.props.extend(other.props.iter().cloned());
        self.all_props |= other.all_props;
        self.items = self.items.max(other.items);
        self.all_items |= other.all_items;
        self.indexes.extend(other.indexes.iter().copied());
    }
}

const ANNOTATING: [&str; 19] = [
    "properties",
    "patternProperties",
    "additionalProperties",
    "prefixItems",
    "items",
    "additionalItems",
    "contains",
    "minContains",
    "maxContains",
    "allOf",
    "anyOf",
    "oneOf",
    "if",
    "then",
    "else",
    "$ref",
    "$dynamicRef",
    "dependentSchemas",
    "unevaluatedProperties",
];

/// Go's walkUnevaluated: the properties and items nothing else in the schema evaluated.
fn unevaluated(root: &J, node: &Obj, value: &J, path: &str, out: &mut Vec<Failure>, depth: usize) {
    if node.get("unevaluatedProperties").is_none() && node.get("unevaluatedItems").is_none() {
        return;
    }
    let rest = without(node, &["unevaluatedProperties", "unevaluatedItems"]);
    let mut seen = Evaluated::default();
    annotate(root, &J::Obj(rest), value, &mut seen, depth + 1);
    if let J::Obj(object) = value
        && let Some(schema) = node.get("unevaluatedProperties")
        && !seen.all_props
    {
        for key in object.order() {
            if seen.props.contains(key) {
                continue;
            }
            if matches!(schema, J::Bool(false)) {
                out.push(Failure {
                    path: pointer(path, key),
                    message: "unknown field".into(),
                });
            } else {
                visit(
                    root,
                    schema,
                    &object.vals[key],
                    &pointer(path, key),
                    out,
                    depth + 1,
                );
            }
        }
    }
    if let J::Arr(items) = value
        && let Some(schema) = node.get("unevaluatedItems")
        && !seen.all_items
    {
        for (index, item) in items.iter().enumerate().skip(seen.items) {
            if seen.indexes.contains(&index) {
                continue;
            }
            let at = format!("{path}/{index}");
            if matches!(schema, J::Bool(false)) {
                out.push(Failure {
                    path: at,
                    message: "unexpected item".into(),
                });
            } else {
                visit(root, schema, item, &at, out, depth + 1);
            }
        }
    }
}

/// pi-schema's annotating check: whether the schema accepts the value, adding what it evaluated.
fn annotate(root: &J, schema: &J, value: &J, a: &mut Evaluated, depth: usize) -> bool {
    let J::Obj(node) = schema else {
        return !matches!(schema, J::Bool(false));
    };
    if depth > 64 {
        return true;
    }
    let rest = ANNOTATING
        .iter()
        .fold(node.clone(), |copy, key| without(&copy, &[key]));
    let rest = without(&rest, &["unevaluatedItems"]);
    let annotates = rest.keys.len() < node.keys.len();
    let own = node.get("unevaluatedProperties").is_some() || node.get("unevaluatedItems").is_some();
    let mut fresh = Evaluated::default();
    let target: &mut Evaluated = if own { &mut fresh } else { a };
    let passed = annotate_all(root, node, &rest, annotates, value, target, depth);
    if own {
        if !passed {
            return false;
        }
        a.merge(&fresh);
    }
    passed
}

fn annotate_all(
    root: &J,
    node: &Obj,
    rest: &Obj,
    annotates: bool,
    value: &J,
    a: &mut Evaluated,
    depth: usize,
) -> bool {
    if !rest.keys.is_empty() && !accepts(root, &J::Obj(rest.clone()), value, depth) {
        return false;
    }
    if !annotates {
        return true;
    }
    if (node.get("properties").is_some()
        || node.get("patternProperties").is_some()
        || node.get("additionalProperties").is_some())
        && let J::Obj(object) = value
    {
        let properties = match node.get("properties") {
            Some(J::Obj(properties)) => Some(properties),
            _ => None,
        };
        let patterns = match node.get("patternProperties") {
            Some(J::Obj(patterns)) => Some(patterns),
            _ => None,
        };
        let mut seen: Vec<String> = Vec::new();
        if let Some(properties) = properties {
            for name in properties.order() {
                if let Some(member) = object.get(name) {
                    if !accepts(root, &properties.vals[name], member, depth) {
                        return false;
                    }
                    seen.push(name.to_owned());
                }
            }
        }
        for key in object.order() {
            let mut matched = properties.is_some_and(|properties| properties.get(key).is_some());
            if let Some(patterns) = patterns {
                for pattern in patterns.order() {
                    if super::formats::matches(pattern, key) {
                        if !accepts(root, &patterns.vals[pattern], &object.vals[key], depth) {
                            return false;
                        }
                        matched = true;
                        seen.push(key.to_owned());
                    }
                }
            }
            if !matched && let Some(extra) = node.get("additionalProperties") {
                if !accepts(root, extra, &object.vals[key], depth) {
                    return false;
                }
                seen.push(key.to_owned());
            }
        }
        a.props.extend(seen);
    }
    if (node.get("prefixItems").is_some()
        || node.get("items").is_some()
        || node.get("contains").is_some())
        && let J::Arr(list) = value
    {
        let (prefix, rest_schema): (&[J], Option<&J>) =
            match (node.get("prefixItems"), node.get("items")) {
                (Some(J::Arr(prefix)), items) => (prefix, items),
                (_, Some(J::Arr(prefix))) => (prefix, node.get("additionalItems")),
                (_, items) => (&[], items),
            };
        let kept = list.len().min(prefix.len());
        for index in 0..kept {
            if !accepts(root, &prefix[index], &list[index], depth) {
                return false;
            }
        }
        if let Some(rest_schema) = rest_schema {
            for item in list.iter().skip(prefix.len()) {
                if !accepts(root, rest_schema, item, depth) {
                    return false;
                }
            }
            a.all_items = true;
        }
        a.items = a.items.max(kept);
        if let Some(contains) = node.get("contains") {
            let low = match node.get("minContains") {
                Some(J::Num(n)) => *n,
                _ => 1.0,
            };
            let high = match node.get("maxContains") {
                Some(J::Num(n)) => *n,
                _ => f64::INFINITY,
            };
            let mut count = 0.0;
            for (index, item) in list.iter().enumerate() {
                if accepts(root, contains, item, depth) {
                    count += 1.0;
                    a.indexes.insert(index);
                }
            }
            if count < low || count > high {
                return false;
            }
        }
    }
    if let Some(J::Arr(all)) = node.get("allOf") {
        for branch in all {
            if !annotate(root, branch, value, a, depth + 1) {
                return false;
            }
        }
    }
    for (key, exactly_one) in [("anyOf", false), ("oneOf", true)] {
        if let Some(J::Arr(branches)) = node.get(key) {
            let mut matched = 0;
            for branch in branches {
                let mut fresh = Evaluated::default();
                if annotate(root, branch, value, &mut fresh, depth + 1) {
                    matched += 1;
                    a.merge(&fresh);
                }
            }
            if if exactly_one {
                matched != 1
            } else {
                matched == 0
            } {
                return false;
            }
        }
    }
    if let Some(condition) = node.get("if") {
        let mut fresh = Evaluated::default();
        if annotate(root, condition, value, &mut fresh, depth + 1) {
            a.merge(&fresh);
            if let Some(then) = node.get("then")
                && !annotate(root, then, value, a, depth + 1)
            {
                return false;
            }
        } else if let Some(otherwise) = node.get("else")
            && !annotate(root, otherwise, value, a, depth + 1)
        {
            return false;
        }
    }
    if let Some(J::Str(reference)) = node.get("$ref") {
        match resolve(root, reference) {
            Some(target) => {
                if !annotate(root, target, value, a, depth + 1) {
                    return false;
                }
            }
            None => return false,
        }
    }
    if let Some(J::Obj(schemas)) = node.get("dependentSchemas")
        && let J::Obj(object) = value
    {
        for name in schemas.order() {
            if object.get(name).is_some()
                && !annotate(root, &schemas.vals[name], value, a, depth + 1)
            {
                return false;
            }
        }
    }
    if let (Some(schema), J::Obj(object)) = (node.get("unevaluatedProperties"), value)
        && !a.all_props
    {
        for key in object.order() {
            if !a.props.contains(key) && !accepts(root, schema, &object.vals[key], depth) {
                return false;
            }
        }
        a.all_props = true;
    }
    if let (Some(schema), J::Arr(list)) = (node.get("unevaluatedItems"), value)
        && !a.all_items
    {
        for (index, item) in list.iter().enumerate().skip(a.items) {
            if !a.indexes.contains(&index) && !accepts(root, schema, item, depth) {
                return false;
            }
        }
        a.all_items = true;
    }
    true
}

/// Whether the value passes the schema as it is, without any conversion.
fn accepts(root: &J, schema: &J, value: &J, depth: usize) -> bool {
    let mut trial = Vec::new();
    let coerced = visit(root, schema, value, "", &mut trial, depth + 1);
    trial.is_empty() && coerced == *value
}

/// Whether the value is a multiple of the step, exactly for decimals: 0.0075 / 0.0001 is 74.99999999999999 in floating
/// point.
fn is_multiple(value: f64, step: f64) -> bool {
    if step == 0.0 {
        return false;
    }
    let quotient = value / step;
    if quotient.is_finite() && quotient.trunc() == quotient {
        return true;
    }
    if !quotient.is_finite() {
        return value % step == 0.0;
    }
    let (value_coefficient, value_power) = decimal(value);
    let (step_coefficient, step_power) = decimal(step);
    if value_power >= step_power {
        let mut rest = value_coefficient % step_coefficient;
        for _ in 0..(value_power - step_power) {
            rest = rest * 10 % step_coefficient;
        }
        return rest == 0;
    }
    let shift = (step_power - value_power) as u32;
    // The coefficients have at most 17 digits, so a divisor of 20 or more digits exceeds the dividend.
    if shift >= 20 {
        return value_coefficient == 0;
    }
    value_coefficient % (step_coefficient * 10u128.pow(shift)) == 0
}

/// |x| as an integer coefficient and a power of ten, from its JavaScript string.
fn decimal(x: f64) -> (u128, i32) {
    let text = js::number(x.abs());
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let fraction = mantissa
        .split_once('.')
        .map_or(0, |(_, tail)| tail.len() as i32);
    let coefficient = mantissa.replace('.', "").parse::<u128>().unwrap_or(0);
    (coefficient, exponent.parse::<i32>().unwrap_or(0) - fraction)
}

/// Why a union with no matching alternative failed: the branch its tag selects, else the one that declares most of the
/// value's properties, else the one whose first error is deepest.
fn blame(root: &J, variants: &[J], value: &J, path: &str, depth: usize) -> Vec<Failure> {
    let resolved: Vec<&J> = variants
        .iter()
        .map(|variant| match variant {
            J::Obj(node) => match node.get("$ref") {
                Some(J::Str(reference)) => resolve(root, reference).unwrap_or(variant),
                _ => variant,
            },
            other => other,
        })
        .collect();
    if let (Some(J::Obj(first)), J::Obj(object)) = (resolved.first(), value)
        && let Some(J::Obj(properties)) = first.get("properties")
    {
        for key in properties.order() {
            let tags: Vec<Option<&J>> = resolved
                .iter()
                .map(|branch| match branch {
                    J::Obj(node) => match node.get("properties") {
                        Some(J::Obj(properties)) => match properties.get(key) {
                            Some(J::Obj(tag)) => tag.get("const"),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            let scalar = |tag: &Option<&J>| matches!(tag, Some(tag) if !matches!(tag, J::Arr(_) | J::Obj(_)));
            let distinct = tags
                .iter()
                .enumerate()
                .all(|(index, tag)| tags[..index].iter().all(|other| other != tag));
            if tags.iter().all(scalar) && distinct {
                let values: Vec<J> = tags.iter().flatten().map(|tag| (*tag).clone()).collect();
                let picked = tags
                    .iter()
                    .position(|tag| object.get(key).is_some() && object.get(key) == *tag);
                return match picked {
                    Some(index) => {
                        let mut out = Vec::new();
                        visit(root, &variants[index], value, path, &mut out, depth + 1);
                        out
                    }
                    None => vec![Failure {
                        path: pointer(path, key),
                        message: format!("expected one of {}", list_values(&values)),
                    }],
                };
            }
        }
    }
    let mut best: Option<(usize, Vec<Failure>)> = None;
    for (index, variant) in variants.iter().enumerate() {
        let mut errors = Vec::new();
        visit(root, variant, value, path, &mut errors, depth + 1);
        if errors.is_empty() {
            continue;
        }
        let declared = match (resolved[index], value) {
            (J::Obj(node), J::Obj(object)) => match node.get("properties") {
                Some(J::Obj(properties)) => object
                    .order()
                    .into_iter()
                    .filter(|key| properties.get(key).is_some())
                    .count(),
                _ => 0,
            },
            _ => 0,
        };
        let better = match &best {
            None => true,
            Some((known, kept)) => {
                declared > *known
                    || (declared == *known
                        && errors[0].path.encode_utf16().count()
                            > kept[0].path.encode_utf16().count())
            }
        };
        if better {
            best = Some((declared, errors));
        }
    }
    match best {
        Some((_, errors)) => errors,
        None => vec![Failure {
            path: path.to_owned(),
            message: "matches no alternative".into(),
        }],
    }
}

/// The value with every object's keys in byte order, which is how Go marshals the arguments it hands on.
fn canon(value: &J) -> J {
    match value {
        J::Arr(items) => J::Arr(items.iter().map(canon).collect()),
        J::Obj(object) => {
            let mut keys = object.keys.clone();
            keys.sort();
            let mut sorted = Obj::default();
            for key in keys {
                sorted.insert(key.clone(), canon(&object.vals[&key]));
            }
            J::Obj(sorted)
        }
        other => other.clone(),
    }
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
    let coerced = super::coerce::all(&root, &value);
    visit(&root, &root, &coerced, "", &mut failures, 0);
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
        pretty_at(&canon(&value), 0, &mut message);
        return Err(message);
    }
    Ok(js::stringify(&canon(&coerced)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What pi-schema answers to random schemas and arguments, through PiG's coerce, check and explain
    /// (TestRustValidatorGolden writes the file). A rejection is its failure lines and a digest of the arguments it
    /// repeats.
    #[test]
    fn answers_match_pi_schema() {
        let golden: Vec<(String, String, u8, String)> =
            serde_json::from_str(include_str!("validate_golden.json")).unwrap();
        let mut wrong = Vec::new();
        for (schema, args, ok, want) in &golden {
            let got = match arguments("tool", schema, args) {
                Ok(text) => (1, text),
                Err(message) => {
                    let (failures, received) = message
                        .split_once("\n\nReceived arguments:\n")
                        .expect("a rejection repeats the arguments");
                    let digest = super::super::super::core::sha256_hex(received);
                    (0, format!("{failures}\n#{}", &digest[..16]))
                }
            };
            if got != (*ok, want.clone()) {
                wrong.push(format!(
                    "schema {schema}\nargs   {args}\nGo   {want}\nRust {}",
                    got.1
                ));
                if let Ok(path) = std::env::var("POLYMUX_VALIDATOR_DUMP") {
                    use std::io::Write;
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .unwrap();
                    let line = serde_json::json!([schema, args, want, got.1]);
                    writeln!(file, "{line}").unwrap();
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} of {} differ\n{}",
            wrong.len(),
            golden.len(),
            wrong
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n")
        );
    }

    const SUM: &str = r#"{"type":"object","properties":{"a":{"type":"number"},"b":{"type":"integer"}},"required":["a"]}"#;

    #[test]
    fn multiples_are_exact_for_decimals() {
        assert!(is_multiple(0.0075, 0.0001));
        assert!(is_multiple(4294967296.0, 2.0));
        assert!(!is_multiple(4294967296.0, 3.0));
        assert!(is_multiple(0.0, 0.1));
        assert!(!is_multiple(1e-7, 3.0));
        assert!(is_multiple(1e21, 0.5));
    }

    #[test]
    fn reports_go_s_layout() {
        let message = arguments("docs__sum", SUM, r#"{"b":"x"}"#).unwrap_err();
        assert_eq!(
            message,
            "Validation failed for tool \"docs__sum\":\n  - a: missing\n  - b: expected integer, got string\n\nReceived arguments:\n{\n  \"b\": \"x\"\n}"
        );
    }

    #[test]
    fn checks_patterns_formats_and_combinators() {
        let schema = r#"{"type":"object","properties":{"a":{"type":"string","pattern":"^a"},"d":{"type":"string","format":"date"},"n":{"type":"number","multipleOf":0.5},"u":{"oneOf":[{"type":"integer","minimum":10},{"type":"string"}]}}}"#;
        let message =
            arguments("t", schema, r#"{"a":"b","d":"2020-02-30","n":0.25,"u":{}}"#).unwrap_err();
        assert!(message.contains("  - a: expected to match ^a\n"));
        assert!(message.contains("  - d: expected format date\n"));
        assert!(message.contains("  - n: expected a multiple of 0.5\n"));
        assert!(
            message.contains("  - u: expected integer, got object\n"),
            "{message}"
        );
        assert_eq!(
            arguments(
                "t",
                schema,
                r#"{"a":"ab","d":"2020-02-29","n":1.5,"u":"x"}"#
            )
            .unwrap(),
            r#"{"a":"ab","d":"2020-02-29","n":1.5,"u":"x"}"#
        );
    }

    #[test]
    fn drops_an_optional_null_and_sorts_the_keys_it_hands_on() {
        assert_eq!(
            arguments("t", SUM, r#"{"b":null,"a":1}"#).unwrap(),
            r#"{"a":1}"#
        );
        assert_eq!(arguments("t", SUM, r#"{"a":null}"#).unwrap(), r#"{"a":0}"#);
        assert_eq!(
            arguments("t", SUM, r#"{"b":2.7,"a":"0x10"}"#).unwrap(),
            r#"{"a":16,"b":2}"#
        );
    }

    #[test]
    fn coerces_a_numeric_string() {
        assert_eq!(arguments("t", SUM, r#"{"a":"2"}"#).unwrap(), r#"{"a":2}"#);
        assert_eq!(arguments("t", SUM, r#"{"a":2}"#).unwrap(), r#"{"a":2}"#);
    }
}
