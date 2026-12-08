//! The model-facing description of the codemode tool and the TypeScript declarations in it, ported from
//! PiG's codemode/declarations.go and coding/extension/builtin/codemode/description.go.

use super::js::{self, J, Obj};

const INDENT: &str = "  ";
const MAX_REF_EXPANSIONS: usize = 32;
const MAX_TAG_CHARS: usize = 80;
pub(crate) const INPUT_SCHEMA_MAX_CHARS: usize = 16_000;
/// The default token budget for tool declarations in the description.
pub(crate) const INLINE_BUDGET: usize = 3000;
const CHARS_PER_TOKEN: usize = 4;

const TAG_KEYWORDS: [&str; 11] = [
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minItems",
    "maxItems",
];

const INTRO: &str = "Run JavaScript that calls other tools. The input is raw JavaScript (not JSON, no code fence), run as an async function body in a QuickJS sandbox: top-level `await` and `return` work. No Node, file system, network, or timers.\n- `await tools.<name>({ ...args })` resolves to a string, or an object if the tool's declaration says so, and rejects with an Error on failure. A tool whose declaration returns an object resolves on failure too when it returned that object; check its fields. Calls still running when the script ends are cancelled.\n- Optional first line: `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`";

const GLOBALS: &str = "Globals:\n- `text(value)`, `image(dataUrlOrImageBlock)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script. With several text items, each starts with a `==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` block. `image()` also saves the image to a temp file and the result names its path.\n- `store(key, value)` and `load(key)` keep JSON values across codemode calls.\n- `ALL_TOOLS`, `await searchTools(query, { limit?, namespace? })`, `await describeTool(name)`, `await describeNamespace(name)`: find unlisted tools, such as MCP tools.";

/// The line PiG's wrapper puts before the description.
pub(crate) const BATCH_ADVICE: &str = "Batch independent tool calls with Promise.allSettled so they run at once, rather than awaiting each in turn or across separate codemode calls; also chain calls or filter large output.\n\n";

/// The result every nested tool gets, as the wrapper declares it.
pub(crate) const OUTPUT_SCHEMA: &str = r#"{"type":"object","properties":{"content":{},"structuredContent":{},"isError":{"type":"boolean"}}}"#;

/// What a script sees of one tool.
#[derive(Clone, Debug)]
pub(crate) struct Decl {
    pub(crate) name: String,
    pub(crate) description: String,
    /// The input schema as JSON text, with its members in the order Go's map marshalling gives them.
    pub(crate) input: Option<String>,
    pub(crate) output: Option<String>,
}

fn schema_of(raw: &Option<String>) -> Option<J> {
    js::parse(raw.as_deref()?)
}

pub(crate) fn signature(tool: &Decl) -> Result<String, String> {
    let mut input = "unknown".to_owned();
    if let Some(schema) = schema_of(&tool.input) {
        input = schema_to_type(&schema, Some(INPUT_SCHEMA_MAX_CHARS))?;
    }
    let output = output_type(&tool.output)?;
    Ok(format!(
        "{}(args: {input}): Promise<{output}>;",
        js::identifier(&tool.name)
    ))
}

pub(crate) fn sample(tool: &Decl) -> Result<String, String> {
    let signature = signature(tool)?;
    Ok(format!(
        "{}\n\ncodemode tool declaration:\n```ts\ndeclare const tools: {{ {signature} }};\n```",
        js::trim(&tool.description)
    ))
}

fn output_type(raw: &Option<String>) -> Result<String, String> {
    match schema_of(raw) {
        None => Ok("unknown".into()),
        Some(schema) => schema_to_type(&schema, None),
    }
}

fn union(types: Vec<String>) -> String {
    let mut unique: Vec<String> = Vec::new();
    for t in types {
        if !unique.contains(&t) {
            unique.push(t);
        }
    }
    if unique.iter().any(|t| t == "unknown") {
        return "unknown".into();
    }
    if unique.is_empty() {
        return "never".into();
    }
    unique.join(" | ")
}

fn property_key(name: &str) -> String {
    if js::is_identifier(name) {
        name.to_owned()
    } else {
        js::quote(name)
    }
}

struct Ctx<'a> {
    root: &'a J,
    resolving: Vec<String>,
    expansions: usize,
    tags: bool,
    err: Option<String>,
}

pub(crate) fn schema_to_type(schema: &J, max_chars: Option<usize>) -> Result<String, String> {
    let render = |tags: bool| {
        let mut ctx = Ctx {
            root: schema,
            resolving: Vec::new(),
            expansions: 0,
            tags,
            err: None,
        };
        let typ = to_type(schema, &mut ctx);
        match ctx.err {
            Some(err) => Err(err),
            None => Ok(typ),
        }
    };
    let typ = render(true)?;
    let Some(max) = max_chars else {
        return Ok(typ);
    };
    if js::length(&typ) <= max {
        return Ok(typ);
    }
    let untagged = render(false)?;
    if js::length(&untagged) <= max {
        return Ok(untagged);
    }
    Ok("unknown".into())
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn resolve_ref<'a>(reference: &str, root: &'a J) -> Result<Option<&'a J>, String> {
    if reference != "#" && !reference.starts_with("#/") {
        return Ok(None);
    }
    let mut current = root;
    if reference != "#" {
        for segment in reference[2..].split('/') {
            if segment.is_empty() {
                continue;
            }
            let decoded = percent_decode(segment).ok_or("URI malformed")?;
            let key = decoded.replace("~1", "/").replace("~0", "~");
            let J::Obj(object) = current else {
                return Ok(None);
            };
            match object.get(&key) {
                Some(next) => current = next,
                None => return Ok(None),
            }
        }
    }
    Ok(match current {
        J::Bool(_) | J::Obj(_) => Some(current),
        _ => None,
    })
}

fn to_type(schema: &J, ctx: &mut Ctx) -> String {
    match schema {
        J::Bool(true) => "unknown".into(),
        J::Bool(false) => "never".into(),
        J::Obj(object) => object_schema_type(object, ctx),
        _ => "unknown".into(),
    }
}

fn object_schema_type(schema: &Obj, ctx: &mut Ctx) -> String {
    if let Some(J::Str(reference)) = schema.get("$ref") {
        if ctx.resolving.contains(reference) || ctx.expansions >= MAX_REF_EXPANSIONS {
            return "unknown".into();
        }
        let target = match resolve_ref(reference, ctx.root) {
            Err(err) => {
                ctx.err.get_or_insert(err);
                return "unknown".into();
            }
            Ok(None) => return "unknown".into(),
            Ok(Some(target)) => target,
        };
        ctx.expansions += 1;
        ctx.resolving.push(reference.clone());
        let typ = to_type(target, ctx);
        ctx.resolving.pop();
        return typ;
    }
    if let Some(value) = schema.get("const") {
        return js::stringify(value);
    }
    if let Some(J::Arr(values)) = schema.get("enum") {
        return union(values.iter().map(js::stringify).collect());
    }
    let variants = match schema.get("anyOf") {
        Some(J::Arr(v)) => Some(v),
        _ => match schema.get("oneOf") {
            Some(J::Arr(v)) => Some(v),
            _ => None,
        },
    };
    if let Some(variants) = variants {
        return union(variants.iter().map(|v| to_type(v, ctx)).collect());
    }
    if let Some(J::Arr(parts)) = schema.get("allOf") {
        let mut rendered = Vec::new();
        for part in parts {
            let mut typ = to_type(part, ctx);
            if typ != "unknown" {
                if typ.contains(" | ") {
                    typ = format!("({typ})");
                }
                rendered.push(typ);
            }
        }
        if rendered.is_empty() {
            return "unknown".into();
        }
        return rendered.join(" & ");
    }
    let typ = schema.get("type");
    if let Some(J::Arr(entries)) = typ {
        let types = entries
            .iter()
            .map(|entry| {
                let mut clone = schema.clone();
                clone.vals.insert("type".into(), entry.clone());
                to_type(&J::Obj(clone), ctx)
            })
            .collect();
        return union(types);
    }
    let Some(typ) = typ else {
        if schema.get("properties").is_some()
            || schema.get("additionalProperties").is_some()
            || schema.get("required").is_some()
        {
            return object_type(schema, ctx);
        }
        if schema.get("items").is_some() || schema.get("prefixItems").is_some() {
            return array_type(schema, ctx);
        }
        return "unknown".into();
    };
    match typ {
        J::Str(t) => match t.as_str() {
            "string" => "string".into(),
            "number" | "integer" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => array_type(schema, ctx),
            "object" => object_type(schema, ctx),
            _ => "unknown".into(),
        },
        _ => "unknown".into(),
    }
}

fn array_type(schema: &Obj, ctx: &mut Ctx) -> String {
    let items = schema.get("items");
    let items_is_array = matches!(items, Some(J::Arr(_)));
    if let Some(items) = items
        && !items_is_array
    {
        return format!("Array<{}>", to_type(items, ctx));
    }
    let tuple: Vec<&J> = match (schema.get("prefixItems"), items) {
        (Some(J::Arr(prefix)), _) => prefix.iter().collect(),
        (_, Some(J::Arr(items))) => items.iter().collect(),
        _ => Vec::new(),
    };
    if !tuple.is_empty() {
        let types: Vec<String> = tuple.into_iter().map(|item| to_type(item, ctx)).collect();
        return format!("[{}]", types.join(", "));
    }
    "unknown[]".into()
}

fn description_of(property: Option<&J>) -> String {
    if let Some(J::Obj(object)) = property
        && let Some(J::Str(description)) = object.get("description")
    {
        return js::trim(description).to_owned();
    }
    String::new()
}

fn number_of(value: Option<&J>) -> Option<f64> {
    match value {
        Some(J::Num(n)) => Some(*n),
        _ => None,
    }
}

fn is_lower(keyword: &str) -> bool {
    matches!(
        keyword,
        "minimum" | "exclusiveMinimum" | "minLength" | "minItems"
    )
}

fn is_upper(keyword: &str) -> bool {
    matches!(
        keyword,
        "maximum" | "exclusiveMaximum" | "maxLength" | "maxItems"
    )
}

fn is_integer_type(typ: Option<&J>) -> bool {
    match typ {
        Some(J::Str(t)) => t == "integer",
        Some(J::Arr(list)) => list
            .iter()
            .any(|t| matches!(t, J::Str(s) if s == "integer")),
        _ => false,
    }
}

fn constraint_tags(property: Option<&J>) -> String {
    let Some(J::Obj(prop)) = property else {
        return String::new();
    };
    let variants = match prop.get("anyOf") {
        Some(J::Arr(v)) => v.as_slice(),
        _ => match prop.get("oneOf") {
            Some(J::Arr(v)) => v.as_slice(),
            _ => &[],
        },
    };
    let non_null: Vec<&J> = variants
        .iter()
        .filter(|variant| match variant {
            J::Obj(object) => !matches!(object.get("type"), Some(J::Str(t)) if t == "null"),
            _ => true,
        })
        .collect();
    let mut sources: Vec<&Obj> = vec![prop];
    if non_null.len() == 1
        && let J::Obj(branch) = non_null[0]
    {
        sources.push(branch);
    }
    let schemas: Vec<Obj> = sources
        .iter()
        .map(|source| {
            let mut schema = (*source).clone();
            for (flag, bound) in [
                ("exclusiveMinimum", "minimum"),
                ("exclusiveMaximum", "maximum"),
            ] {
                if source.get(flag) == Some(&J::Bool(true)) {
                    schema.vals.remove(bound);
                    match source.get(bound) {
                        Some(value) => schema.insert(flag.into(), value.clone()),
                        None => {
                            schema.vals.remove(flag);
                        }
                    }
                }
            }
            schema
        })
        .collect();
    let mut tags: Vec<String> = Vec::new();
    if schemas
        .iter()
        .any(|schema| is_integer_type(schema.get("type")))
    {
        tags.push("@integer".into());
    }
    for keyword in TAG_KEYWORDS {
        if is_lower(keyword) || is_upper(keyword) {
            let mut best: Option<f64> = None;
            for schema in &schemas {
                if let Some(n) = number_of(schema.get(keyword)) {
                    best = Some(match best {
                        None => n,
                        Some(b) if is_lower(keyword) => b.max(n),
                        Some(b) => b.min(n),
                    });
                }
            }
            if let Some(best) = best {
                tags.push(format!("@{keyword} {}", js::number(best)));
            }
            continue;
        }
        let mut seen_numbers: Vec<f64> = Vec::new();
        let mut seen_strings: Vec<String> = Vec::new();
        for schema in &schemas {
            match schema.get(keyword) {
                Some(J::Num(n)) => {
                    if seen_numbers.contains(n) {
                        continue;
                    }
                    seen_numbers.push(*n);
                    tags.push(format!("@{keyword} {}", js::number(*n)));
                }
                Some(J::Str(s)) => {
                    if seen_strings.contains(s) {
                        continue;
                    }
                    seen_strings.push(s.clone());
                    tags.push(format!("@{keyword} {s}"));
                }
                _ => {}
            }
        }
    }
    if schemas
        .iter()
        .any(|schema| schema.get("uniqueItems") == Some(&J::Bool(true)))
    {
        tags.push("@uniqueItems".into());
    }
    if let Some(value) = prop.get("default")
        && *value != J::Null
    {
        tags.push(format!("@default {}", js::stringify(value)));
    }
    if prop.get("deprecated") == Some(&J::Bool(true)) {
        tags.push("@deprecated".into());
    }
    tags.into_iter()
        .filter(|tag| js::length(tag) <= MAX_TAG_CHARS)
        .map(|tag| {
            tag.replace('\r', "\x5cu000d")
                .replace('\n', "\x5cu000a")
                .replace('\u{2028}', "\x5cu2028")
                .replace('\u{2029}', "\x5cu2029")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn object_type(schema: &Obj, ctx: &mut Ctx) -> String {
    let empty = Obj::default();
    let properties = match schema.get("properties") {
        Some(J::Obj(object)) => object,
        _ => &empty,
    };
    let mut required: Vec<&str> = Vec::new();
    if let Some(J::Arr(list)) = schema.get("required") {
        for item in list {
            if let J::Str(name) = item {
                required.push(name);
            }
        }
    }
    let mut names: Vec<String> = properties.keys.clone();
    names.sort_by(|a, b| js::compare_utf16(a, b));
    let mut members: Vec<String> = Vec::new();
    for name in &names {
        let optional = if required.contains(&name.as_str()) {
            ""
        } else {
            "?"
        };
        let typ = match properties.get(name) {
            Some(value) => to_type(value, ctx),
            None => "unknown".into(),
        };
        members.push(format!("{}{optional}: {typ};", property_key(name)));
    }
    match schema.get("additionalProperties") {
        Some(value) if *value != J::Bool(false) => {
            let typ = if *value == J::Bool(true) {
                "unknown".to_owned()
            } else {
                to_type(value, ctx)
            };
            members.push(format!("[key: string]: {typ};"));
        }
        None if names.is_empty() => members.push("[key: string]: unknown;".into()),
        _ => {}
    }
    if members.is_empty() {
        return "{}".into();
    }
    let mut comments: Vec<Vec<String>> = Vec::new();
    let mut commented = false;
    for name in &names {
        let mut lines = Vec::new();
        let description = description_of(properties.get(name));
        for line in description.split(['\r', '\n', '\u{2028}', '\u{2029}']) {
            let line = js::trim(line);
            if !line.is_empty() {
                lines.push(line.to_owned());
            }
        }
        if ctx.tags {
            let tags = constraint_tags(properties.get(name));
            if !tags.is_empty() {
                lines.push(tags);
            }
        }
        commented |= !lines.is_empty();
        comments.push(lines);
    }
    if !commented {
        return format!("{{ {} }}", members.join(" "));
    }
    let mut lines = vec!["{".to_owned()];
    for (i, _) in names.iter().enumerate() {
        for line in &comments[i] {
            lines.push(format!("{INDENT}// {line}"));
        }
        lines.push(format!(
            "{INDENT}{}",
            members[i].replace('\n', &format!("\n{INDENT}"))
        ));
    }
    for member in &members[names.len()..] {
        lines.push(format!("{INDENT}{member}"));
    }
    lines.push("}".into());
    lines.join("\n")
}

fn section(tool: &Decl) -> Result<String, String> {
    let id = js::identifier(&tool.name);
    let heading = if id == tool.name {
        format!("### `{id}`")
    } else {
        format!("### `{id}` (`{}`)", tool.name)
    };
    Ok(format!("{heading}\n{}", js::trim(&sample(tool)?)))
}

/// The tool's description, as the wrapper builds it: the batching advice, the intro, the globals and one section
/// per nested tool that fits the inline budget.
pub(crate) fn description(tools: &[Decl]) -> Result<String, String> {
    let mut entries: Vec<(String, String, usize)> = Vec::new();
    for tool in tools {
        let section = section(tool)?;
        let cost = js::length(&section).div_ceil(CHARS_PER_TOKEN);
        entries.push((tool.name.clone(), section, cost));
    }
    // One group: its cheapest remaining tool is placed while it fits.
    let mut queue: Vec<&(String, String, usize)> = entries.iter().collect();
    queue.sort_by_key(|entry| entry.2);
    let mut remaining = INLINE_BUDGET;
    let mut shown: Vec<&str> = Vec::new();
    for entry in queue {
        if entry.2 > remaining {
            break;
        }
        remaining -= entry.2;
        shown.push(&entry.0);
    }
    let mut sections = vec![INTRO.to_owned(), GLOBALS.to_owned()];
    if !entries.is_empty() {
        let mut listed = vec!["Nested tools:".to_owned()];
        for (name, section, _) in &entries {
            if shown.contains(&name.as_str()) {
                listed.push(section.clone());
            }
        }
        sections.push(listed.join("\n\n"));
    }
    Ok(format!("{BATCH_ADVICE}{}", sections.join("\n\n")))
}
