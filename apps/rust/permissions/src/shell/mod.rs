//! Splits a shell line into the simple commands it would run, the way the Go plugin did with
//! mvdan.cc/sh/v3. The parser in `lex.rs`, `parse.rs` and `arith.rs` is a port of mvdan's
//! bash variant (v3.14.1, BSD-3-Clause), reduced to what the plugin reads: it keeps no positions
//! or comments and records only the effects the classification needs.

mod arith;
mod lex;
mod parse;

use crate::gopath;

pub(crate) const NO_STATE: u32 = 1 << 0;
pub(crate) const RUNE_BY_RUNE: u32 = 1 << 1;
pub(crate) const UNQUOTED_WORD_CONT: u32 = 1 << 2;
pub(crate) const SUB_CMD: u32 = 1 << 3;
pub(crate) const SUB_CMD_BCKQUO: u32 = 1 << 4;
pub(crate) const SUB_CMD_BRACES: u32 = 1 << 5;
pub(crate) const DBL_QUOTES: u32 = 1 << 6;
pub(crate) const HDOC_WORD: u32 = 1 << 7;
pub(crate) const HDOC_BODY: u32 = 1 << 8;
pub(crate) const HDOC_BODY_TABS: u32 = 1 << 9;
pub(crate) const ARITHM_EXPR: u32 = 1 << 10;
pub(crate) const ARITHM_EXPR_LET: u32 = 1 << 11;
pub(crate) const ARITHM_EXPR_CMD: u32 = 1 << 12;
pub(crate) const TEST_EXPR: u32 = 1 << 13;
pub(crate) const TEST_EXPR_REGEXP: u32 = 1 << 14;
pub(crate) const SWITCH_CASE: u32 = 1 << 15;
pub(crate) const PARAM_EXP_ARITHM: u32 = 1 << 16;
pub(crate) const PARAM_EXP_SLICE: u32 = 1 << 17;
pub(crate) const PARAM_EXP_REPL: u32 = 1 << 18;
pub(crate) const PARAM_EXP_EXP: u32 = 1 << 19;
pub(crate) const ARRAY_ELEMS: u32 = 1 << 20;

pub(crate) const ALL_KEEP_SPACES: u32 =
    RUNE_BY_RUNE | PARAM_EXP_REPL | DBL_QUOTES | HDOC_BODY | HDOC_BODY_TABS | PARAM_EXP_EXP;
pub(crate) const ALL_REG_TOKENS: u32 = NO_STATE
    | UNQUOTED_WORD_CONT
    | SUB_CMD
    | SUB_CMD_BCKQUO
    | SUB_CMD_BRACES
    | HDOC_WORD
    | SWITCH_CASE
    | ARRAY_ELEMS
    | TEST_EXPR;
pub(crate) const ALL_ARITHM_EXPR: u32 =
    ARITHM_EXPR | ARITHM_EXPR_LET | ARITHM_EXPR_CMD | PARAM_EXP_ARITHM | PARAM_EXP_SLICE;
pub(crate) const ALL_PARAM_EXP: u32 =
    PARAM_EXP_ARITHM | PARAM_EXP_SLICE | PARAM_EXP_REPL | PARAM_EXP_EXP;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tok {
    Illegal,
    Eof,
    Newl,
    Lit,
    LitWord,
    LitRedir,
    SglQuote,
    DblQuote,
    BckQuote,
    And,
    AndAnd,
    OrOr,
    Or,
    OrAnd,
    Dollar,
    DollSglQuote,
    DollDblQuote,
    DollBrace,
    DollBrack,
    DollParen,
    DollDblParen,
    LeftBrack,
    LeftParen,
    DblLeftParen,
    RightBrace,
    RightBrack,
    RightParen,
    Semicolon,
    DblSemicolon,
    SemiAnd,
    DblSemiAnd,
    ExclMark,
    Tilde,
    AddAdd,
    SubSub,
    Star,
    Power,
    Equal,
    Nequal,
    Lequal,
    Gequal,
    AddAssgn,
    SubAssgn,
    MulAssgn,
    QuoAssgn,
    RemAssgn,
    AndAssgn,
    OrAssgn,
    XorAssgn,
    ShlAssgn,
    ShrAssgn,
    RdrOut,
    AppOut,
    RdrIn,
    RdrInOut,
    DplIn,
    DplOut,
    RdrClob,
    AppClob,
    Hdoc,
    DashHdoc,
    WordHdoc,
    RdrAll,
    RdrAllClob,
    AppAll,
    AppAllClob,
    CmdIn,
    AssgnParen,
    CmdOut,
    Plus,
    ColPlus,
    Minus,
    ColMinus,
    Quest,
    ColQuest,
    Assgn,
    ColAssgn,
    Perc,
    DblPerc,
    Hash,
    DblHash,
    ColHash,
    ColPipe,
    ColStar,
    Caret,
    DblCaret,
    Comma,
    DblComma,
    At,
    Slash,
    DblSlash,
    Period,
    Colon,
    GlobQuest,
    GlobStar,
    GlobPlus,
    GlobAt,
    GlobExcl,
}

impl Tok {
    fn is_lit(self) -> bool {
        matches!(self, Tok::Lit | Tok::LitWord | Tok::LitRedir)
    }
}

/// A word part, reduced to what `literal` needs.
#[derive(Clone, Debug)]
pub(crate) enum Part {
    Lit(String),
    Sgl { dollar: bool, value: String },
    Dbl(Vec<Part>),
    Other,
}

/// A word, with the effects of whatever is nested inside it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Word {
    pub parts: Vec<Part>,
    pub fx: Vec<Effect>,
}

#[derive(Clone, Debug)]
pub(crate) struct Cmd {
    text: String,
    name: String,
    known: bool,
}

/// What the plugin looks at, kept in the order mvdan's `Walk` visits nodes.
#[derive(Clone, Debug)]
pub(crate) enum Effect {
    Call { assigns: bool, cmd: Option<Cmd> },
    Redir { harmless: bool },
    Opaque,
    Hdoc(usize),
}

pub(crate) struct Heredoc {
    slot: usize,
    dash: bool,
    delim: Vec<Part>,
}

pub(crate) struct SaveState {
    quote: u32,
    buried_hdocs: usize,
}

pub(crate) struct Parser {
    bs: Vec<u8>,
    bsp: usize,
    r: u32,
    w: usize,
    spaced: bool,
    err: bool,
    tok: Tok,
    val: String,
    quote: u32,
    eql_offs: isize,
    forbid_nested: bool,
    buried_hdocs: usize,
    heredocs: Vec<Heredoc>,
    hdoc_fx: Vec<Vec<Effect>>,
    hdoc_stops: Vec<Option<Vec<u8>>>,
    open_bquotes: i32,
    open_bquote_dbls: i32,
    last_bquote_esc: i32,
    rx_open_parens: i32,
    rx_first_part: bool,
    lit_bs: Option<Vec<u8>>,
}

impl Parser {
    fn new(line: &str) -> Self {
        Parser {
            bs: line.as_bytes().to_vec(),
            bsp: 0,
            r: 0,
            w: 0,
            spaced: false,
            err: false,
            tok: Tok::Illegal,
            val: String::new(),
            quote: NO_STATE,
            eql_offs: 0,
            forbid_nested: false,
            buried_hdocs: 0,
            heredocs: Vec::new(),
            hdoc_fx: Vec::new(),
            hdoc_stops: Vec::new(),
            open_bquotes: 0,
            open_bquote_dbls: 0,
            last_bquote_esc: 0,
            rx_open_parens: 0,
            rx_first_part: false,
            lit_bs: None,
        }
    }

    /// Records the error like mvdan's errPass: everything after it reads as the end of input.
    fn pos_err(&mut self) {
        if !self.err {
            self.err = true;
            self.bsp = self.bs.len() + 1;
            self.r = lex::EOF;
            self.w = 1;
            self.tok = Tok::Eof;
        }
    }
}

/// Parses a bash line and gives the effects of its nodes, or None when it doesn't parse.
fn parse(line: &str) -> Option<(Vec<Effect>, Vec<Vec<Effect>>)> {
    let mut p = Parser::new(line);
    p.rune();
    p.next();
    let stmts = p.stmt_list(&[]);
    if !p.err {
        p.do_heredocs();
    }
    if p.err {
        return None;
    }
    Some((stmts, p.hdoc_fx))
}

/// The commands of a shell line, as the permissions rules judge them.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct Commands {
    pub texts: Vec<String>,
    pub aliases: Vec<String>,
    pub opaque: bool,
}

/// Splits a shell line into the simple commands it would run, however they're nested. Anything
/// only running it could settle marks the result opaque: a name that isn't literal, a redirect to
/// a file, or an assignment, which can change what a later command does.
pub fn commands(line: &str) -> Commands {
    let mut out = Commands::default();
    let Some((effects, hdocs)) = parse(line) else {
        out.texts.push(line.to_string());
        out.opaque = true;
        return out;
    };
    walk(&effects, &hdocs, &mut out);
    out
}

fn walk(effects: &[Effect], hdocs: &[Vec<Effect>], out: &mut Commands) {
    for effect in effects {
        match effect {
            Effect::Call { assigns, cmd } => {
                out.opaque |= *assigns;
                if let Some(cmd) = cmd {
                    out.opaque |= !cmd.known;
                    out.texts.push(cmd.text.clone());
                    let base = gopath::base(&cmd.name);
                    if base != cmd.name {
                        out.aliases.push(format!(
                            "{}{}",
                            base,
                            cmd.text.strip_prefix(&cmd.name).unwrap_or(&cmd.text)
                        ));
                    }
                }
            }
            Effect::Redir { harmless } => out.opaque |= !*harmless,
            Effect::Opaque => out.opaque = true,
            Effect::Hdoc(slot) => walk(&hdocs[*slot], hdocs, out),
        }
    }
}

/// Joins a command's words. Known is false when its name has to be worked out by the shell.
fn render(args: &[Word]) -> Cmd {
    let words: Vec<String> = args
        .iter()
        .map(|arg| literal(arg).unwrap_or_else(|| "$?".to_string()))
        .collect();
    let name = words[0].clone();
    let known = literal(&args[0]).is_some() && !name.contains(['*', '?', '[', '{', '~']);
    Cmd {
        text: words.join(" "),
        name,
        known,
    }
}

/// A word's value when nothing in it needs expanding.
pub(crate) fn literal(word: &Word) -> Option<String> {
    let mut out = String::new();
    for part in &word.parts {
        match part {
            Part::Lit(value) => out.push_str(&unescape(value)),
            Part::Sgl { dollar, value } => {
                if *dollar {
                    return None;
                }
                out.push_str(value);
            }
            Part::Dbl(inner) => {
                for part in inner {
                    let Part::Lit(text) = part else {
                        return None;
                    };
                    out.push_str(text);
                }
            }
            Part::Other => return None,
        }
    }
    Some(out)
}

fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\' && at + 1 < bytes.len() {
            at += 1;
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Allows here-documents, joined streams and /dev/null, which reach no file.
fn harmless(op: Tok, word: &Word) -> bool {
    if matches!(op, Tok::Hdoc | Tok::DashHdoc | Tok::WordHdoc) {
        return true;
    }
    let target = literal(word);
    if matches!(op, Tok::DplIn | Tok::DplOut) {
        return target.is_some_and(|t| {
            t.trim_matches(|c: char| c.is_ascii_digit() || c == '-')
                .is_empty()
        });
    }
    target.is_some_and(|t| t == "/dev/null")
}
