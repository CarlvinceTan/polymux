//! Coercion of a nested tool call's arguments before they are checked: pi-schema's three passes (coerce.go), in its
//! order. Optional nulls are dropped, then TypeBox's conversion rules run, then Ajv's primitive coercion by type. A
//! value that cannot be coerced stays as it is, and the check reports it.

use super::formats;
use super::js::{self, J, Obj};
use super::validate::{
    accepts_as_is, matches_type_strict, resolve, try_boolean, try_null, try_number, try_string,
};

struct Run<'a> {
    root: &'a J,
    /// The (schema node, value) pairs pass 2 is converting through a re-entry point: a $ref or a wrapped single value.
    entered: Vec<(usize, J)>,
}

pub(super) fn all(root: &J, value: &J) -> J {
    let mut run = Run {
        root,
        entered: Vec::new(),
    };
    let without = run.drop_optional_nulls(value, root);
    let converted = run.convert(root, &without);
    run.coerce_types(&converted, root)
}

fn node_id(node: &J) -> usize {
    node as *const J as usize
}

fn declared(node: &Obj, key: &str) -> bool {
    node.get(key).is_some()
}

fn items_at<'a>(node: &'a Obj, index: usize) -> Option<&'a J> {
    match node.get("items") {
        Some(J::Arr(list)) => list.get(index),
        items => {
            if let Some(J::Arr(prefix)) = node.get("prefixItems")
                && index < prefix.len()
            {
                return prefix.get(index);
            }
            items
        }
    }
}

fn patterns(node: &Obj) -> Vec<(&str, &J)> {
    match node.get("patternProperties") {
        Some(J::Obj(patterns)) => patterns
            .order()
            .into_iter()
            .map(|key| (key, &patterns.vals[key]))
            .collect(),
        _ => Vec::new(),
    }
}

fn properties(node: &Obj) -> Option<&Obj> {
    match node.get("properties") {
        Some(J::Obj(properties)) => Some(properties),
        _ => None,
    }
}

fn additional(node: &Obj) -> Option<&J> {
    node.get("additionalProperties")
}

fn remove(object: &mut Obj, key: &str) {
    object.vals.remove(key);
    object.keys.retain(|name| name != key);
}

impl Run<'_> {
    fn passes(&self, node: &J, value: &J) -> Option<bool> {
        match node {
            J::Bool(b) => Some(*b),
            J::Obj(_) => Some(accepts_as_is(self.root, node, value)),
            _ => None,
        }
    }

    // Pass 1: optional nulls.

    fn drop_optional_nulls(&self, value: &J, schema: &J) -> J {
        let J::Obj(node) = schema else {
            return value.clone();
        };
        match value {
            J::Arr(list) => J::Arr(
                list.iter()
                    .enumerate()
                    .map(|(i, item)| match items_at(node, i) {
                        Some(item_schema) => self.drop_optional_nulls(item, item_schema),
                        None => item.clone(),
                    })
                    .collect(),
            ),
            J::Obj(object) => {
                let members = properties(node);
                let extra = patterns(node);
                let extra_schema = additional(node);
                if members.is_none() && extra.is_empty() && extra_schema.is_none() {
                    return value.clone();
                }
                let required: Vec<&str> = match node.get("required") {
                    Some(J::Arr(names)) => names
                        .iter()
                        .filter_map(|name| match name {
                            J::Str(name) => Some(name.as_str()),
                            _ => None,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                let mut next = object.clone();
                if let Some(members) = members {
                    for key in members.order() {
                        let Some(current) = object.get(key) else {
                            continue;
                        };
                        let property = &members.vals[key];
                        let is_ref = matches!(property, J::Obj(own) if own.get("$ref").is_some_and(|r| matches!(r, J::Str(_))));
                        if matches!(current, J::Null)
                            && !required.contains(&key)
                            && !is_ref
                            && self.passes(property, &J::Null) == Some(false)
                        {
                            remove(&mut next, key);
                            continue;
                        }
                        next.insert(key.to_owned(), self.drop_optional_nulls(current, property));
                    }
                }
                if !extra.is_empty() || extra_schema.is_some() {
                    for key in object.order() {
                        let original = &object.vals[key];
                        let mut matched = members.is_some_and(|m| m.get(key).is_some());
                        for (pattern, pattern_schema) in &extra {
                            if !formats::matches(pattern, key) {
                                continue;
                            }
                            matched = true;
                            if let Some(current) = next.get(key).cloned() {
                                next.insert(
                                    key.to_owned(),
                                    self.drop_optional_nulls(&current, pattern_schema),
                                );
                            }
                        }
                        if !matched && let Some(extra_schema) = extra_schema {
                            next.insert(
                                key.to_owned(),
                                self.drop_optional_nulls(original, extra_schema),
                            );
                        }
                    }
                }
                J::Obj(next)
            }
            _ => value.clone(),
        }
    }

    // Pass 2: TypeBox's conversion rules.

    fn convert(&mut self, node: &J, value: &J) -> J {
        let J::Obj(object) = node else {
            return value.clone();
        };
        if let Some(J::Str(reference)) = object.get("$ref") {
            let Some(target) = resolve(self.root, reference) else {
                return value.clone();
            };
            if !matches!(target, J::Obj(_)) {
                return value.clone();
            }
            return self.reenter(target, value);
        }
        self.convert_node(node, object, value)
    }

    fn reenter(&mut self, node: &J, value: &J) -> J {
        let id = node_id(node);
        if self.entered.iter().any(|(n, v)| *n == id && v == value) {
            return value.clone();
        }
        self.entered.push((id, value.clone()));
        let result = self.convert(node, value);
        self.entered.pop();
        result
    }

    fn convert_node(&mut self, node: &J, object: &Obj, value: &J) -> J {
        if let Some(constant) = object.get("const") {
            return convert_literal(constant, value);
        }
        if let Some(J::Arr(options)) = object.get("enum") {
            return self.convert_enum(node, options, value);
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(J::Arr(branches)) = object.get(key) {
                return self.convert_union(node, object, branches, value);
            }
        }
        if let Some(J::Arr(members)) = object.get("allOf") {
            let mut next = value.clone();
            for member in members {
                next = self.convert(member, &next);
            }
            return self.convert_members(object, &next);
        }
        let kind = match object.get("type") {
            None => {
                if declared(object, "properties") || declared(object, "patternProperties") {
                    return self.convert_object(object, value);
                }
                if declared(object, "items") || declared(object, "prefixItems") {
                    return self.convert_array(object, value);
                }
                return value.clone();
            }
            Some(J::Str(kind)) => kind.as_str(),
            Some(_) => return value.clone(),
        };
        match kind {
            "string" => {
                if matches!(value, J::Str(_)) {
                    return value.clone();
                }
                if let Some(text) = try_string(value) {
                    return J::Str(text);
                }
            }
            "number" => {
                if matches!(value, J::Num(_)) {
                    return value.clone();
                }
                if let Some(n) = try_number(value) {
                    return J::Num(n);
                }
            }
            "integer" => {
                if let J::Num(n) = value {
                    if n.is_finite() && n.trunc() != *n {
                        return J::Num(n.trunc());
                    }
                    return value.clone();
                }
                if let Some(n) = try_number(value) {
                    return J::Num(n.trunc());
                }
            }
            "boolean" => {
                if matches!(value, J::Bool(_)) {
                    return value.clone();
                }
                if let Some(b) = try_boolean(value) {
                    return J::Bool(b);
                }
            }
            "null" => {
                if matches!(value, J::Null) {
                    return value.clone();
                }
                if try_null(value) {
                    return J::Null;
                }
            }
            "array" => return self.convert_array(object, value),
            "object" => return self.convert_object(object, value),
            _ => {}
        }
        value.clone()
    }

    fn convert_enum(&mut self, node: &J, options: &[J], value: &J) -> J {
        if options.contains(value) {
            return value.clone();
        }
        for member in options {
            let candidate = convert_literal(member, value);
            if candidate != *value && self.passes(node, &candidate) == Some(true) {
                return candidate;
            }
        }
        value.clone()
    }

    fn convert_union(&mut self, node: &J, object: &Obj, branches: &[J], value: &J) -> J {
        for branch in branches {
            if self.passes(branch, value) == Some(true) {
                return self.convert_members(object, value);
            }
        }
        for branch in branches {
            let converted = self.convert(branch, value);
            let candidate = self.convert_members(object, &converted);
            if self.passes(node, &candidate) == Some(true) {
                return candidate;
            }
        }
        self.convert_members(object, value)
    }

    fn convert_members(&mut self, object: &Obj, value: &J) -> J {
        if declared(object, "properties")
            || declared(object, "patternProperties")
            || declared(object, "additionalProperties")
        {
            return self.convert_object(object, value);
        }
        value.clone()
    }

    fn convert_array(&mut self, object: &Obj, value: &J) -> J {
        let list = match value {
            J::Arr(list) => Some(list),
            _ => None,
        };
        let items = object.get("items");
        let prefix: Option<(&Vec<J>, Option<&J>)> = match (items, object.get("prefixItems")) {
            (Some(J::Arr(prefix)), _) => Some((prefix, None)),
            (_, Some(J::Arr(prefix))) => Some((prefix, items)),
            _ => None,
        };
        if let Some((prefix, rest)) = prefix {
            // A tuple converts its items and never wraps a single value.
            let Some(list) = list else {
                return value.clone();
            };
            return J::Arr(
                list.iter()
                    .enumerate()
                    .map(|(i, item)| match prefix.get(i).or(rest) {
                        Some(schema) => self.convert(schema, item),
                        None => item.clone(),
                    })
                    .collect(),
            );
        }
        if let Some(list) = list {
            let Some(items) = items else {
                return value.clone();
            };
            return J::Arr(list.iter().map(|item| self.convert(items, item)).collect());
        }
        // The wrapped single value is converted by the item schema with the same value: a re-entry point.
        match items {
            Some(item @ J::Obj(_)) => J::Arr(vec![self.reenter(item, value)]),
            _ => J::Arr(vec![value.clone()]),
        }
    }

    fn convert_object(&mut self, object: &Obj, value: &J) -> J {
        let J::Obj(source) = value else {
            return value.clone();
        };
        let members = properties(object);
        let extra = patterns(object);
        let extra_schema = additional(object);
        let mut next = source.clone();
        for key in source.order() {
            let original = &source.vals[key];
            let mut current = original.clone();
            let mut matched = false;
            if let Some(property) = members.and_then(|m| m.get(key)) {
                matched = true;
                current = self.convert(property, &current);
            }
            for (pattern, pattern_schema) in &extra {
                if !formats::matches(pattern, key) {
                    continue;
                }
                matched = true;
                current = self.convert(pattern_schema, &current);
            }
            if !matched && let Some(extra_schema) = extra_schema {
                current = self.convert(extra_schema, &current);
            }
            if current != *original {
                next.insert(key.to_owned(), current);
            }
        }
        J::Obj(next)
    }

    // Pass 3: primitive coercion by type.

    fn coerce_types(&self, value: &J, schema: &J) -> J {
        let J::Obj(node) = schema else {
            return value.clone();
        };
        let mut next = value.clone();
        if let Some(J::Arr(members)) = node.get("allOf") {
            for member in members {
                next = self.coerce_types(&next, member);
            }
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(J::Arr(branches)) = node.get(key) {
                next = self.coerce_union(&next, branches);
            }
        }
        let kinds: Vec<&str> = match node.get("type") {
            Some(J::Str(kind)) => vec![kind.as_str()],
            Some(J::Arr(kinds)) => kinds
                .iter()
                .filter_map(|kind| match kind {
                    J::Str(kind) => Some(kind.as_str()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        if !kinds.is_empty()
            && (kinds.len() == 1 || !kinds.iter().any(|kind| matches_type_strict(kind, &next)))
        {
            for kind in &kinds {
                let candidate = coerce_primitive(&next, kind);
                if candidate != next {
                    next = candidate;
                    break;
                }
            }
        }
        if kinds.contains(&"object")
            && let J::Obj(object) = &next
        {
            next = self.coerce_properties(object, node);
        }
        if kinds.contains(&"array")
            && let J::Arr(list) = &next
        {
            next = J::Arr(
                list.iter()
                    .enumerate()
                    .map(|(i, item)| match items_at(node, i) {
                        Some(item_schema) => self.coerce_types(item, item_schema),
                        None => item.clone(),
                    })
                    .collect(),
            );
        }
        next
    }

    fn coerce_union(&self, value: &J, branches: &[J]) -> J {
        for branch in branches {
            if self.passes(branch, value) == Some(true) {
                return value.clone();
            }
        }
        for branch in branches {
            let coerced = self.coerce_types(value, branch);
            if self.passes(branch, &coerced) == Some(true) {
                return coerced;
            }
        }
        value.clone()
    }

    fn coerce_properties(&self, object: &Obj, node: &Obj) -> J {
        let members = properties(node);
        let extra = patterns(node);
        let extra_schema = additional(node);
        let mut next = object.clone();
        if let Some(members) = members {
            for key in members.order() {
                if let Some(current) = object.get(key) {
                    next.insert(
                        key.to_owned(),
                        self.coerce_types(current, &members.vals[key]),
                    );
                }
            }
        }
        if !extra.is_empty() || extra_schema.is_some() {
            for key in object.order() {
                let original = &object.vals[key];
                let mut matched = members.is_some_and(|m| m.get(key).is_some());
                for (pattern, pattern_schema) in &extra {
                    if !formats::matches(pattern, key) {
                        continue;
                    }
                    matched = true;
                    if let Some(current) = next.get(key).cloned() {
                        next.insert(key.to_owned(), self.coerce_types(&current, pattern_schema));
                    }
                }
                if !matched && let Some(extra_schema) = extra_schema {
                    next.insert(key.to_owned(), self.coerce_types(original, extra_schema));
                }
            }
        }
        J::Obj(next)
    }
}

/// A literal (a const, an enum value) taken from a value of another type that converts to exactly it.
fn convert_literal(literal: &J, value: &J) -> J {
    if literal == value {
        return value.clone();
    }
    match literal {
        J::Str(want) => {
            if let Some(text) = try_string(value)
                && text == *want
            {
                return J::Str(text);
            }
        }
        J::Bool(want) => {
            if let Some(b) = try_boolean(value)
                && b == *want
            {
                return J::Bool(b);
            }
        }
        J::Num(want) => {
            if let Some(n) = try_number(value)
                && n == *want
            {
                return J::Num(n);
            }
        }
        _ => {}
    }
    value.clone()
}

/// Ajv's coerceTypes of one value to one type: the value itself when the type does not apply.
fn coerce_primitive(value: &J, kind: &str) -> J {
    match kind {
        "number" | "integer" => match value {
            J::Null => return J::Num(0.0),
            J::Str(text) if !js::trim(text).is_empty() => {
                if let Some(n) = super::validate::js_number(text)
                    && ((kind == "number" && n.is_finite())
                        || (kind == "integer" && n.is_finite() && n.fract() == 0.0))
                {
                    return J::Num(n);
                }
            }
            J::Bool(b) => return J::Num(if *b { 1.0 } else { 0.0 }),
            _ => {}
        },
        "boolean" => match value {
            J::Null => return J::Bool(false),
            J::Str(text) => match text.as_str() {
                "true" => return J::Bool(true),
                "false" => return J::Bool(false),
                _ => {}
            },
            J::Num(n) if *n == 1.0 => return J::Bool(true),
            J::Num(n) if *n == 0.0 => return J::Bool(false),
            _ => {}
        },
        "string" => match value {
            J::Null => return J::Str(String::new()),
            J::Num(n) => return J::Str(js::number(*n)),
            J::Bool(b) => return J::Str(b.to_string()),
            _ => {}
        },
        "null" => match value {
            J::Str(text) if text.is_empty() => return J::Null,
            J::Bool(false) => return J::Null,
            J::Num(n) if *n == 0.0 => return J::Null,
            _ => {}
        },
        _ => {}
    }
    value.clone()
}
