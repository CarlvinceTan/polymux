//! ECMAScript regular expressions as pi-schema reads them (\`new RegExp(source, "u")\`): a checker for the strict
//! grammar V8 uses, which the "regex" format asks, and a translation of the pattern into the regex syntax the
//! engine here reads, with ECMAScript's meaning of \`\d\`, \`\w\`, \`\s\`, \`\b\` and \`.\`.

use regex::Regex;
use std::collections::BTreeSet;

/// Whether the source is a valid pattern under the "u" flag: Go's \`ecmaregex.Valid\`.
pub(super) fn valid(source: &str) -> bool {
    Parser::new(source).run().is_some()
}

struct Parser {
    chars: Vec<char>,
    at: usize,
    groups: usize,
    names: BTreeSet<String>,
    references: Vec<String>,
    backreferences: Vec<usize>,
}

fn is_syntax(c: char) -> bool {
    matches!(
        c,
        '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
    )
}

impl Parser {
    fn new(source: &str) -> Self {
        let chars: Vec<char> = source.chars().collect();
        let (groups, names) = prescan(&chars);
        Self {
            chars,
            at: 0,
            groups,
            names,
            references: Vec::new(),
            backreferences: Vec::new(),
        }
    }

    fn run(mut self) -> Option<()> {
        self.disjunction()?;
        if self.at != self.chars.len() {
            return None;
        }
        if self.backreferences.iter().any(|n| *n > self.groups) {
            return None;
        }
        if self
            .references
            .iter()
            .any(|name| !self.names.contains(name))
        {
            return None;
        }
        Some(())
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn starts(&self, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(i, c)| self.chars.get(self.at + i) == Some(&c))
    }

    /// Returns the group names the alternatives declare, which may repeat across alternatives but not within one.
    fn disjunction(&mut self) -> Option<BTreeSet<String>> {
        let mut all = BTreeSet::new();
        loop {
            let names = self.alternative()?;
            all.extend(names);
            if !self.eat('|') {
                return Some(all);
            }
        }
    }

    fn alternative(&mut self) -> Option<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let declared = self.term()?;
            for name in declared {
                if !names.insert(name) {
                    return None;
                }
            }
        }
        Some(names)
    }

    fn term(&mut self) -> Option<BTreeSet<String>> {
        let c = self.peek()?;
        let mut names = BTreeSet::new();
        let quantifiable = match c {
            '^' | '$' => {
                self.at += 1;
                false
            }
            '(' => {
                self.at += 1;
                if self.eat('?') {
                    if self.starts("=") || self.starts("!") {
                        self.at += 1;
                        names = self.disjunction()?;
                        if !self.eat(')') {
                            return None;
                        }
                        false
                    } else if self.starts("<=") || self.starts("<!") {
                        self.at += 2;
                        names = self.disjunction()?;
                        if !self.eat(')') {
                            return None;
                        }
                        false
                    } else if self.eat('<') {
                        let name = self.group_name()?;
                        names = self.disjunction()?;
                        if !self.eat(')') || !names.insert(name) {
                            return None;
                        }
                        true
                    } else {
                        self.modifiers()?;
                        names = self.disjunction()?;
                        if !self.eat(')') {
                            return None;
                        }
                        true
                    }
                } else {
                    names = self.disjunction()?;
                    if !self.eat(')') {
                        return None;
                    }
                    true
                }
            }
            ')' => return None,
            '.' => {
                self.at += 1;
                true
            }
            '[' => {
                self.at += 1;
                self.class()?;
                true
            }
            '\\' => {
                self.at += 1;
                self.atom_escape()?
            }
            '*' | '+' | '?' | '{' | '}' | ']' => return None,
            _ => {
                self.at += 1;
                true
            }
        };
        if let Some(q) = self.peek() {
            let is_quantifier = match q {
                '*' | '+' | '?' => {
                    self.at += 1;
                    true
                }
                '{' => {
                    if !self.braces()? {
                        return None;
                    }
                    true
                }
                _ => false,
            };
            if is_quantifier {
                if !quantifiable {
                    return None;
                }
                self.eat('?');
            }
        }
        Some(names)
    }

    /// {n}, {n,} or {n,m} after an atom; None for a brace that is no quantifier or has m below n.
    fn braces(&mut self) -> Option<bool> {
        self.at += 1;
        let low = self.number()?;
        let mut high = Some(low);
        if self.eat(',') {
            high = if self.peek() == Some('}') {
                None
            } else {
                Some(self.number()?)
            };
        }
        if !self.eat('}') {
            return None;
        }
        if high.is_some_and(|high| high < low) {
            return None;
        }
        Some(true)
    }

    fn number(&mut self) -> Option<f64> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        if start == self.at {
            return None;
        }
        self.chars[start..self.at]
            .iter()
            .collect::<String>()
            .parse::<f64>()
            .ok()
    }

    fn group_name(&mut self) -> Option<String> {
        let mut name = String::new();
        loop {
            let c = self.peek()?;
            self.at += 1;
            let c = match c {
                '>' => break,
                '\\' => {
                    if !self.eat('u') {
                        return None;
                    }
                    self.unicode_escape()?
                }
                c => c,
            };
            let ok = if name.is_empty() {
                c == '$' || c == '_' || id_start(c)
            } else {
                c == '$' || c == '_' || c == '\u{200c}' || c == '\u{200d}' || id_continue(c)
            };
            if !ok {
                return None;
            }
            name.push(c);
        }
        if name.is_empty() { None } else { Some(name) }
    }

    fn modifiers(&mut self) -> Option<()> {
        // "(?" has been read; what follows is ":" or flags.
        let mut add = String::new();
        let mut remove = String::new();
        let mut removing = false;
        loop {
            match self.peek()? {
                ':' => {
                    self.at += 1;
                    break;
                }
                '-' if !removing => {
                    removing = true;
                    self.at += 1;
                }
                c @ ('i' | 'm' | 's') => {
                    self.at += 1;
                    let list = if removing { &mut remove } else { &mut add };
                    if list.contains(c) {
                        return None;
                    }
                    list.push(c);
                }
                _ => return None,
            }
        }
        if add.chars().any(|c| remove.contains(c)) {
            return None;
        }
        if removing && add.is_empty() && remove.is_empty() {
            return None;
        }
        Some(())
    }

    fn hex(&mut self, count: usize) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let digit = self.peek()?.to_digit(16)?;
            self.at += 1;
            value = value * 16 + digit;
        }
        Some(value)
    }

    /// After "\u": four hex digits (joined with a following low surrogate escape) or {code point}.
    fn unicode_escape(&mut self) -> Option<char> {
        if self.eat('{') {
            let mut value = 0u32;
            let mut digits = 0;
            while let Some(digit) = self.peek().and_then(|c| c.to_digit(16)) {
                value = value.checked_mul(16)?.checked_add(digit)?;
                if value > 0x10ffff {
                    return None;
                }
                digits += 1;
                self.at += 1;
            }
            if digits == 0 || !self.eat('}') {
                return None;
            }
            return Some(char::from_u32(value).unwrap_or('\u{fffd}'));
        }
        let first = self.hex(4)?;
        if (0xd800..=0xdbff).contains(&first) && self.starts("\\u") {
            let saved = self.at;
            self.at += 2;
            if let Some(second) = self.hex(4)
                && (0xdc00..=0xdfff).contains(&second)
            {
                let cp = 0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00);
                return Some(char::from_u32(cp).unwrap_or('\u{fffd}'));
            }
            self.at = saved;
        }
        Some(char::from_u32(first).unwrap_or('\u{fffd}'))
    }

    fn property(&mut self) -> Option<()> {
        if !self.eat('{') {
            return None;
        }
        let start = self.at;
        while self.peek().is_some_and(|c| c != '}') {
            self.at += 1;
        }
        let body: String = self.chars[start..self.at].iter().collect();
        if !self.eat('}') {
            return None;
        }
        property_valid(&body).then_some(())
    }

    /// After a backslash outside a class; reports whether the atom may take a quantifier.
    fn atom_escape(&mut self) -> Option<bool> {
        let c = self.peek()?;
        self.at += 1;
        match c {
            'b' | 'B' => Some(false),
            '1'..='9' => {
                let start = self.at - 1;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.at += 1;
                }
                let number: usize = self.chars[start..self.at]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .unwrap_or(usize::MAX);
                self.backreferences.push(number);
                Some(true)
            }
            'k' => {
                if !self.eat('<') {
                    return None;
                }
                let name = self.group_name()?;
                self.references.push(name);
                Some(true)
            }
            'p' | 'P' => {
                self.property()?;
                Some(true)
            }
            _ => {
                self.character_escape(c)?;
                Some(true)
            }
        }
    }

    /// The escapes that stand for one character or class, with the first character already read.
    fn character_escape(&mut self, c: char) -> Option<()> {
        match c {
            'd' | 'D' | 's' | 'S' | 'w' | 'W' | 'f' | 'n' | 'r' | 't' | 'v' => Some(()),
            '0' => {
                if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    None
                } else {
                    Some(())
                }
            }
            'c' => {
                if self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                    self.at += 1;
                    Some(())
                } else {
                    None
                }
            }
            'x' => self.hex(2).map(|_| ()),
            'u' => self.unicode_escape().map(|_| ()),
            c if is_syntax(c) || c == '/' => Some(()),
            _ => None,
        }
    }

    fn class(&mut self) -> Option<()> {
        self.eat('^');
        loop {
            if self.eat(']') {
                return Some(());
            }
            let low = self.class_atom()?;
            if self.peek() == Some('-') && self.chars.get(self.at + 1) != Some(&']') {
                self.at += 1;
                let high = self.class_atom()?;
                match (low, high) {
                    (Some(low), Some(high)) => {
                        if low > high {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
        }
    }

    /// One class member: Some(code point) for a single character, None for a class escape.
    fn class_atom(&mut self) -> Option<Option<u32>> {
        let c = self.peek()?;
        self.at += 1;
        if c != '\\' {
            return Some(Some(c as u32));
        }
        let e = self.peek()?;
        self.at += 1;
        match e {
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => Some(None),
            'p' | 'P' => {
                self.property()?;
                Some(None)
            }
            'b' => Some(Some(8)),
            '-' => Some(Some('-' as u32)),
            'f' => Some(Some(12)),
            'n' => Some(Some(10)),
            'r' => Some(Some(13)),
            't' => Some(Some(9)),
            'v' => Some(Some(11)),
            '0' => {
                if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    None
                } else {
                    Some(Some(0))
                }
            }
            'c' => {
                let letter = self.peek().filter(char::is_ascii_alphabetic)?;
                self.at += 1;
                Some(Some(letter as u32 % 32))
            }
            'x' => self.hex(2).map(Some),
            'u' => self.unicode_escape().map(|c| Some(c as u32)),
            c if is_syntax(c) || c == '/' => Some(Some(c as u32)),
            _ => None,
        }
    }
}

fn id_start(c: char) -> bool {
    static CELL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"^\p{ID_Start}$").unwrap())
        .is_match(c.encode_utf8(&mut [0; 4]))
}

fn id_continue(c: char) -> bool {
    static CELL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"^\p{ID_Continue}$").unwrap())
        .is_match(c.encode_utf8(&mut [0; 4]))
}

/// How many capture groups the pattern has and which names they carry, before it is parsed.
fn prescan(chars: &[char]) -> (usize, BTreeSet<String>) {
    let (mut count, mut names) = (0, BTreeSet::new());
    let mut at = 0;
    let mut in_class = false;
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 1,
            '[' => in_class = true,
            ']' => in_class = false,
            '(' if !in_class => {
                if chars.get(at + 1) != Some(&'?') {
                    count += 1;
                } else if chars.get(at + 2) == Some(&'<')
                    && !matches!(chars.get(at + 3), Some('=') | Some('!'))
                {
                    count += 1;
                    let mut end = at + 3;
                    let mut name = String::new();
                    while end < chars.len() && chars[end] != '>' {
                        name.push(chars[end]);
                        end += 1;
                    }
                    names.insert(name);
                }
            }
            _ => {}
        }
        at += 1;
    }
    (count, names)
}

/// Whether a property escape body, the text inside \p{...}, names a property ECMAScript knows.
fn property_valid(body: &str) -> bool {
    let canonical = |text: &str| {
        text.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let (name, value) = match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    };
    match value {
        Some(value) => {
            let key = match name {
                "General_Category" | "gc" => "General_Category",
                "Script" | "sc" => "Script",
                "Script_Extensions" | "scx" => "Script_Extensions",
                _ => return false,
            };
            canonical(value)
                && !value.contains(['-', ' '])
                && Regex::new(&format!(r"^\p{{{key}={value}}}$")).is_ok()
        }
        None => {
            canonical(name)
                && !name.contains(['-', ' '])
                && Regex::new(&format!(r"^\p{{{name}}}$")).is_ok()
        }
    }
}
