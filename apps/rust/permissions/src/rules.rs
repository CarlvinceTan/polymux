//! Rules, calls and the decision a gate gives. This is a straight port of the Go plugin's rules.go.

use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Serialize;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use crate::json::{J, is_key, set_string};
use crate::shell::{self, Commands};
use crate::{fileurl, gopath};

pub const EFFECT_ALLOW: &str = "allow";
pub const EFFECT_ASK: &str = "ask";
pub const EFFECT_DENY: &str = "deny";

pub const KIND_READ: &str = "read";
pub const KIND_WRITE: &str = "write";
pub const KIND_COMMAND: &str = "command";
pub const KIND_TOOL: &str = "tool";

/// Rule allows or denies one kind of action. Pattern is a path, a command or a tool name, and
/// * and ** match within it. An empty pattern covers everything of that kind.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Rule {
    pub id: String,
    pub effect: String,
    pub kind: String,
    pub pattern: String,
}

impl Rule {
    pub fn new(effect: &str, kind: &str, pattern: &str) -> Rule {
        Rule {
            id: format!("{effect}{kind}{pattern}"),
            effect: effect.to_string(),
            kind: kind.to_string(),
            pattern: pattern.to_string(),
        }
    }

    /// Reads a rule the way Go's decoder fills a struct: unknown keys are ignored and a wrong type fails.
    pub fn from_json(value: &J) -> Result<Rule, ()> {
        let mut rule = Rule::default();
        match value {
            J::Null => {}
            J::Obj(entries) => {
                for (key, value) in entries {
                    if is_key(key, "id") {
                        set_string(&mut rule.id, value)?;
                    } else if is_key(key, "effect") {
                        set_string(&mut rule.effect, value)?;
                    } else if is_key(key, "kind") {
                        set_string(&mut rule.kind, value)?;
                    } else if is_key(key, "pattern") {
                        set_string(&mut rule.pattern, value)?;
                    }
                }
            }
            _ => return Err(()),
        }
        Ok(rule)
    }

    /// Reads a JSON array of rules, where null is no rules.
    pub fn list_from_json(value: &J) -> Result<Vec<Rule>, ()> {
        match value {
            J::Null => Ok(Vec::new()),
            J::Arr(items) => items.iter().map(Rule::from_json).collect(),
            _ => Err(()),
        }
    }

    fn describe(&self) -> String {
        format!("{} {} {}", self.effect, self.kind, self.pattern)
            .trim()
            .to_string()
    }
}

/// Call is a tool call Polymux asks about.
#[derive(Clone, Debug, Default)]
pub struct Call {
    pub chat: String,
    pub dir: String,
    pub tool: String,
    pub args: Option<J>,
    /// What the person picked for this call's Ask, when Polymux asks again.
    pub answer: String,
}

impl Call {
    pub fn from_json(value: &J) -> Result<Call, ()> {
        let mut call = Call::default();
        match value {
            J::Null => {}
            J::Obj(entries) => {
                for (key, value) in entries {
                    if is_key(key, "chat") {
                        set_string(&mut call.chat, value)?;
                    } else if is_key(key, "dir") {
                        set_string(&mut call.dir, value)?;
                    } else if is_key(key, "tool") {
                        set_string(&mut call.tool, value)?;
                    } else if is_key(key, "args") {
                        call.args = Some(value.clone());
                    } else if is_key(key, "answer") {
                        set_string(&mut call.answer, value)?;
                    }
                }
            }
            _ => return Err(()),
        }
        Ok(call)
    }
}

/// Decision answers Polymux's gate.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Decision {
    pub allow: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
}

/// Ask is the question a rule with the ask effect puts in the chat.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Ask {
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub options: Vec<AskOption>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AskOption {
    pub id: String,
    pub label: String,
    pub outcome: String,
}

/// The outcome Polymux reads as an allow that may be answered away from the app, such as by code from the owner's
/// linked messaging handle. A plain allow stays in the app, and so does anything a server doesn't recognise.
pub const OUTCOME_ALLOW_ONCE: &str = "allow_once";

fn ask_options() -> Vec<AskOption> {
    [
        ("allow_once", "Allow once", "allow"),
        ("allow_always", "Always allow", "allow"),
        ("deny", "Deny", "deny"),
    ]
    .into_iter()
    .map(|(id, label, outcome)| AskOption {
        id: id.to_string(),
        label: label.to_string(),
        outcome: outcome.to_string(),
    })
    .collect()
}

fn ask_title(kind: &str) -> &'static str {
    match kind {
        KIND_COMMAND => "Run this command?",
        KIND_READ => "Read this file?",
        KIND_WRITE => "Change this file?",
        KIND_TOOL => "Use this tool?",
        _ => "Allow this call?",
    }
}

/// What the rules of one kind judge about a call.
pub struct Subject {
    pub kind: &'static str,
    /// Each has to pass.
    pub texts: Vec<String>,
    /// Other names for a text, which only deny rules look at.
    pub aliases: Vec<String>,
    /// Part of the call can't be known, so an allow list can't vouch for it.
    pub opaque: bool,
}

/// Lets a call through unless a deny rule covers it, an ask rule wants a person, or its kind has
/// allow rules and none cover it. Deny beats ask beats allow.
pub fn evaluate(rules: &[Rule], call: &Call) -> Decision {
    let mut ask = None;
    for item in subjects(call) {
        let (reason, question) = item.judge(rules, &call.dir);
        if !reason.is_empty() {
            return Decision {
                reason: format!(
                    "This chat's permission rules blocked the call: {reason} Don't try another way. Tell the user what was blocked."
                ),
                ..Decision::default()
            };
        }
        if question.is_some() && ask.is_none() {
            ask = question;
        }
    }
    match ask {
        Some(mut ask) => {
            // Only "Allow once" on a low-risk call; "Always" never.
            if low_risk(call)
                && let Some(once) = ask.options.iter_mut().find(|option| option.id == "allow_once")
            {
                once.outcome = OUTCOME_ALLOW_ONCE.to_string();
            }
            Decision {
                ask: Some(ask),
                ..Decision::default()
            }
        }
        None => Decision {
            allow: true,
            ..Decision::default()
        },
    }
}

/// Words in a path that suggest secrets, keys or vaults. Any match keeps an ask in the app.
const SECRET_WORDS: &[&str] = &[
    ".env", ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker", ".netrc", ".npmrc", ".pypirc", ".git-credentials",
    "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", ".pem", ".key", ".p12", ".pfx", ".kdbx", ".keychain", "keychain",
    "credential", "secret", "token", "password", "passwd", "vault", "private",
];

/// Whether a call is low-risk enough for "Allow once" to be answered away from the app: reading inside the workspace
/// (`read`, `find`, `ls`, `grep`) with no secret-looking path, or a plain `http_request` GET or HEAD that carries no
/// body, credential or secret reference. Writes, deletes, commands, secrets, the vault, anything outside the
/// workspace and anything unclear are not.
pub fn low_risk(call: &Call) -> bool {
    match call.tool.as_str() {
        "read" | "find" | "ls" | "grep" => {
            let (path, _, _) = lenient_args(call);
            let dir = call.dir.trim_end_matches('/');
            if !dir.starts_with('/') || dir.len() < 2 {
                return false;
            }
            let texts = paths(&path, &call.dir);
            !texts.is_empty()
                && texts.iter().all(|text| {
                    // Only the part inside the workspace is judged for secret words.
                    let Some(rest) = text.strip_prefix(dir).filter(|rest| rest.is_empty() || rest.starts_with('/')) else {
                        return false;
                    };
                    let lower = rest.to_lowercase();
                    !rest.split('/').any(|part| part == "..") && !SECRET_WORDS.iter().any(|word| lower.contains(word))
                })
        }
        "http_request" => plain_fetch(call),
        _ => false,
    }
}

fn plain_fetch(call: &Call) -> bool {
    let Some(J::Obj(entries)) = &call.args else {
        return false;
    };
    let mut url = None;
    for (key, value) in entries {
        let text = match value {
            J::Str(text) => text.as_str(),
            J::Null => "",
            J::Obj(headers) if is_key(key, "headers") => {
                if !headers.is_empty() {
                    return false;
                }
                continue;
            }
            _ => return false,
        };
        if text.contains("{{") {
            return false;
        }
        if is_key(key, "url") {
            url = Some(text);
        } else if is_key(key, "method") {
            if !matches!(text, "" | "GET" | "HEAD") {
                return false;
            }
        } else if !text.is_empty() {
            // A body, basic auth, a credential or anything this check doesn't know.
            return false;
        }
    }
    url.is_some_and(|url| url.starts_with("https://") || url.starts_with("http://"))
}

/// Turns the ask rules that matched a call into allow rules when the person says "always".
pub fn remember(rules: &[Rule], call: &Call) -> Vec<Rule> {
    let mut out: Vec<Rule> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in subjects(call) {
        for rule in rules {
            if rule.kind != item.kind || rule.effect != EFFECT_ASK {
                continue;
            }
            let matches = rule.matcher(&call.dir);
            // A path can be written plainly and through a link, so allow every form that passed.
            if !item.texts.iter().any(|t| matches.matches(t)) {
                continue;
            }
            for text in &item.texts {
                let key = format!("{}\0{}", item.kind, text);
                if !seen.insert(key) {
                    continue;
                }
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as i64);
                out.push(Rule {
                    id: format!("always-{}-{}", base36(nanos), out.len()),
                    effect: EFFECT_ALLOW.to_string(),
                    kind: item.kind.to_string(),
                    pattern: text.clone(),
                });
            }
            break;
        }
    }
    out
}

fn base36(mut n: i64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    let mut digits = Vec::new();
    while n > 0 {
        digits.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
    }
    digits.reverse();
    String::from_utf8_lossy(&digits).into_owned()
}

/// The args a tool call carries, read as leniently as Go's json.Unmarshal into a struct would:
/// fields of the wrong type are skipped and the rest are kept.
fn lenient_args(call: &Call) -> (String, String, Vec<String>) {
    let (mut path, mut command, mut args) = (String::new(), String::new(), Vec::new());
    if let Some(J::Obj(entries)) = &call.args {
        for (key, value) in entries {
            if is_key(key, "path") {
                let _ = set_string(&mut path, value);
            } else if is_key(key, "command") {
                let _ = set_string(&mut command, value);
            } else if is_key(key, "args") {
                match value {
                    J::Arr(items) => {
                        args = items
                            .iter()
                            .map(|item| match item {
                                J::Str(s) => s.clone(),
                                _ => String::new(),
                            })
                            .collect();
                    }
                    J::Null => args = Vec::new(),
                    _ => {}
                }
            }
        }
    }
    (path, command, args)
}

pub fn subjects(call: &Call) -> Vec<Subject> {
    let (path, command, args) = lenient_args(call);
    let mut out = vec![Subject {
        kind: KIND_TOOL,
        texts: vec![call.tool.clone()],
        aliases: Vec::new(),
        opaque: false,
    }];
    match call.tool.as_str() {
        "read" | "find" | "ls" | "grep" | "attach_file" => out.push(Subject {
            kind: KIND_READ,
            texts: paths(&path, &call.dir),
            aliases: Vec::new(),
            opaque: false,
        }),
        "write" | "edit" => out.push(Subject {
            kind: KIND_WRITE,
            texts: paths(&path, &call.dir),
            aliases: Vec::new(),
            opaque: false,
        }),
        "bash" | "shell" => {
            let Commands {
                texts,
                aliases,
                opaque,
            } = shell::commands(&command);
            out.push(Subject {
                kind: KIND_COMMAND,
                texts,
                aliases,
                opaque,
            });
        }
        "run_device" => {
            let mut words = vec![command];
            words.extend(args);
            out.push(Subject {
                kind: KIND_COMMAND,
                texts: vec![words.join(" ")],
                aliases: Vec::new(),
                opaque: false,
            });
        }
        _ => {}
    }
    out
}

impl Subject {
    fn judge(&self, rules: &[Rule], dir: &str) -> (String, Option<Ask>) {
        let mut exact: Vec<Matcher> = Vec::new();
        let mut allowed: Vec<Matcher> = Vec::new();
        let mut asked: Vec<Matcher> = Vec::new();
        for rule in rules {
            if rule.kind != self.kind {
                continue;
            }
            let matches = rule.matcher(dir);
            match rule.effect.as_str() {
                EFFECT_ALLOW => {
                    if rule.pattern.contains(['*', '?']) {
                        allowed.push(matches);
                    } else {
                        exact.push(matches.clone());
                        allowed.push(matches);
                    }
                }
                EFFECT_ASK => asked.push(matches),
                _ => {
                    if self
                        .texts
                        .iter()
                        .chain(&self.aliases)
                        .any(|t| matches.matches(t))
                    {
                        let shown = first(&self.texts, &matches);
                        return (
                            format!(
                                "{} is denied by the rule {}.",
                                go_quote(&shown),
                                rule.describe()
                            ),
                            None,
                        );
                    }
                }
            }
        }
        // An exact allow is the answer to "always allow", so it settles the call without asking again.
        if !exact.is_empty()
            && !self.texts.is_empty()
            && self
                .texts
                .iter()
                .all(|t| exact.iter().any(|m| m.matches(t)))
        {
            return (String::new(), None);
        }
        if let Some(at) = self
            .texts
            .iter()
            .position(|t| asked.iter().any(|m| m.matches(t)))
        {
            return (
                String::new(),
                Some(Ask {
                    title: ask_title(self.kind).to_string(),
                    detail: self.texts[at].clone(),
                    options: ask_options(),
                }),
            );
        }
        if allowed.is_empty() {
            return (String::new(), None);
        }
        if self.opaque {
            return (
                "this command can't be checked against the allow list. Run plain commands, without variables, redirects or assignments.".to_string(),
                None,
            );
        }
        for text in &self.texts {
            if !allowed.iter().any(|m| m.matches(text)) {
                return (
                    format!("{} isn't on the {} allow list.", go_quote(text), self.kind),
                    None,
                );
            }
        }
        (String::new(), None)
    }
}

fn first(texts: &[String], matches: &Matcher) -> String {
    match texts.iter().position(|t| matches.matches(t)) {
        Some(at) => texts[at].clone(),
        None => texts.join(" "),
    }
}

/// Go's %q.
pub fn go_quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if go_printable(c) => out.push(c),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

fn go_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    matches!(
        c.general_category_group(),
        GeneralCategoryGroup::Letter
            | GeneralCategoryGroup::Mark
            | GeneralCategoryGroup::Number
            | GeneralCategoryGroup::Punctuation
            | GeneralCategoryGroup::Symbol
    )
}

/// What a rule's pattern matches against.
#[derive(Clone)]
pub enum Matcher {
    All,
    Text(Regex),
    Path { plain: Regex, real: Regex },
}

impl Matcher {
    pub fn matches(&self, text: &str) -> bool {
        match self {
            Matcher::All => true,
            Matcher::Text(re) => re.is_match(text),
            Matcher::Path { plain, real } => plain.is_match(text) || real.is_match(text),
        }
    }
}

fn compile(pattern: &str) -> Regex {
    // The pattern is built from escaped pieces, so a failure here is a bug, as with Go's MustCompile.
    Regex::new(pattern).expect("rule pattern compiles")
}

impl Rule {
    pub fn matcher(&self, dir: &str) -> Matcher {
        if self.pattern.is_empty() {
            return Matcher::All;
        }
        if self.kind == KIND_READ || self.kind == KIND_WRITE {
            return path_matcher(&self.pattern, dir);
        }
        if self.kind == KIND_COMMAND {
            if let Some(prefix) = self.pattern.strip_suffix(" *") {
                // "git *" covers "git" alone as well.
                return Matcher::Text(compile(&format!("(?s)^{}( .*)?$", text_glob(prefix))));
            }
        }
        Matcher::Text(compile(&format!("(?s)^{}$", text_glob(&self.pattern))))
    }
}

/// Lets * match anything, spaces and slashes included.
fn text_glob(pattern: &str) -> String {
    pattern
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*")
}

/// Also tries the pattern's fixed start with links followed, as /tmp is one on a Mac.
fn path_matcher(pattern: &str, dir: &str) -> Matcher {
    let root = expand(pattern, dir);
    let fixed = match root.find(['*', '?']) {
        Some(at) => gopath::dir(&format!("{}x", &root[..at])),
        None => root.clone(),
    };
    let suffix = root.strip_prefix(&fixed).unwrap_or(&root);
    let plain = path_glob(&root);
    let real = path_glob(&format!("{}{}", follow(&fixed), suffix));
    Matcher::Path { plain, real }
}

/// Matches a path or anything inside it. * stays within a folder and ** crosses them.
fn path_glob(pattern: &str) -> Regex {
    let flags = if cfg!(target_os = "macos") {
        "(?si)"
    } else {
        "(?s)"
    };
    let pattern = pattern.strip_suffix("/**").unwrap_or(pattern);
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(first) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("/**/") {
            out.push_str("/(.*/)?");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("**") {
            out.push_str(".*");
            rest = after;
        } else if first == '*' {
            out.push_str("[^/]*");
            rest = &rest[1..];
        } else if first == '?' {
            out.push_str("[^/]");
            rest = &rest[1..];
        } else {
            out.push_str(&regex::escape(&first.to_string()));
            rest = &rest[first.len_utf8()..];
        }
    }
    compile(&format!("{flags}^{out}(/.*)?$"))
}

/// A path as written and with links followed, so neither form slips past a rule.
fn paths(path: &str, dir: &str) -> Vec<String> {
    let plain = expand(path, dir);
    let real = follow(&plain);
    if real != plain {
        vec![plain, real]
    } else {
        vec![plain]
    }
}

fn is_unicode_space(c: char) -> bool {
    matches!(
        c,
        '\u{a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// Resolves a path the way the file tools do.
pub fn expand(path: &str, dir: &str) -> String {
    let spaced: String = path
        .chars()
        .map(|c| if is_unicode_space(c) { ' ' } else { c })
        .collect();
    let mut path = spaced.strip_prefix('@').unwrap_or(&spaced).to_string();
    // find and ls decode these, so %2Essh has to count as .ssh.
    if let Some(parsed) = fileurl::file_path(&path) {
        path = parsed;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        path = gopath::join(&[&home, rest]);
    }
    if !gopath::is_abs(&path) {
        path = gopath::join(&[dir, &path]);
    }
    gopath::clean(&path)
}

/// Resolves links in the part of a path that exists, as a new file's folder may be one.
pub fn follow(path: &str) -> String {
    let mut rest = String::new();
    let mut current = path.to_string();
    loop {
        if let Ok(real) = gopath::eval_symlinks(&current) {
            return gopath::join(&[&real, &rest]);
        }
        let parent = gopath::dir(&current);
        if current == parent {
            return path.to_string();
        }
        rest = gopath::join(&[&gopath::base(&current), &rest]);
        current = parent;
    }
}
