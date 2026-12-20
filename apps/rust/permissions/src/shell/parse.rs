//! The statement and word parser of the mvdan port (parser.go). Errors only set a flag, as in
//! mvdan, so the control flow around them stays identical; the first one decides the result.

use super::arith::Arith;
use super::lex::{
    EOF, ESC_NEWL, ch, number_literal, param_name_rune, single_rune_param, valid_name,
};
use super::{
    ARITHM_EXPR, ARITHM_EXPR_CMD, ARITHM_EXPR_LET, ARRAY_ELEMS, DBL_QUOTES, Effect, HDOC_BODY,
    HDOC_BODY_TABS, HDOC_WORD, Heredoc, NO_STATE, PARAM_EXP_ARITHM, PARAM_EXP_EXP, PARAM_EXP_REPL,
    PARAM_EXP_SLICE, Parser, Part, RUNE_BY_RUNE, SUB_CMD, SUB_CMD_BCKQUO, SUB_CMD_BRACES,
    SWITCH_CASE, SaveState, TEST_EXPR, TEST_EXPR_REGEXP, Tok, UNQUOTED_WORD_CONT, Word, harmless,
    render,
};

/// How a statement's command was made, so a coproc can still rewrite a call's words.
pub(crate) enum CmdKind {
    None,
    Call(Call),
    Other(Vec<Effect>),
}

pub(crate) struct Call {
    assigns: bool,
    assign_fx: Vec<Effect>,
    args: Vec<Word>,
}

impl Call {
    fn effects(self) -> Vec<Effect> {
        let cmd = if self.args.is_empty() {
            None
        } else {
            Some(render(&self.args))
        };
        let mut out = vec![Effect::Call {
            assigns: self.assigns,
            cmd,
        }];
        out.extend(self.assign_fx);
        for arg in self.args {
            out.extend(arg.fx);
        }
        out
    }
}

pub(crate) struct Stmt {
    kind: CmdKind,
    redirs: Vec<Effect>,
    negated: bool,
    semicolon: bool,
}

impl Stmt {
    fn new() -> Self {
        Stmt {
            kind: CmdKind::None,
            redirs: Vec::new(),
            negated: false,
            semicolon: false,
        }
    }

    fn has_cmd(&self) -> bool {
        !matches!(self.kind, CmdKind::None)
    }

    fn effects(self) -> Vec<Effect> {
        let mut out = match self.kind {
            CmdKind::None => Vec::new(),
            CmdKind::Call(call) => call.effects(),
            CmdKind::Other(fx) => fx,
        };
        out.extend(self.redirs);
        out
    }
}

struct Assign {
    fx: Vec<Effect>,
    has_index: bool,
    has_array: bool,
}

fn unquoted_word_part(buf: &mut Vec<u8>, part: &Part, quotes: bool) -> bool {
    match part {
        Part::Lit(value) => {
            let bytes = value.as_bytes();
            let mut quoted = false;
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\\' && !quotes {
                    i += 1;
                    if i < bytes.len() {
                        buf.push(bytes[i]);
                    }
                    quoted = true;
                } else {
                    buf.push(bytes[i]);
                }
                i += 1;
            }
            quoted
        }
        Part::Sgl { value, .. } => {
            buf.extend_from_slice(value.as_bytes());
            true
        }
        Part::Dbl(parts) => {
            for part in parts {
                unquoted_word_part(buf, part, true);
            }
            true
        }
        Part::Other => false,
    }
}

// Like mvdan, only the last part decides whether the word counts as quoted.
fn unquoted_word_bytes(parts: &[Part]) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut did = false;
    for part in parts {
        did = unquoted_word_part(&mut buf, part, false);
    }
    (buf, did)
}

fn test_unary_op(val: &str) -> Option<bool> {
    // Some(true) means the operator exists in bash; the bool is whether it is `!`.
    match val {
        "!" => Some(true),
        "-e" | "-a" | "-f" | "-d" | "-c" | "-b" | "-p" | "-S" | "-L" | "-h" | "-k" | "-g"
        | "-u" | "-G" | "-O" | "-N" | "-r" | "-w" | "-x" | "-s" | "-t" | "-z" | "-n" | "-o"
        | "-v" | "-R" => Some(false),
        _ => None,
    }
}

fn test_binary_op(val: &str) -> bool {
    matches!(
        val,
        "=" | "=="
            | "!="
            | "=~"
            | "-nt"
            | "-ot"
            | "-ef"
            | "-eq"
            | "-ne"
            | "-le"
            | "-ge"
            | "-lt"
            | "-gt"
    )
}

impl Parser {
    pub(super) fn pre_nested(&mut self, quote: u32) -> SaveState {
        let s = SaveState {
            quote: self.quote,
            buried_hdocs: self.buried_hdocs,
        };
        self.buried_hdocs = self.heredocs.len();
        self.quote = quote;
        s
    }

    pub(super) fn post_nested(&mut self, s: SaveState) {
        self.quote = s.quote;
        self.buried_hdocs = s.buried_hdocs;
    }

    pub(super) fn do_heredocs(&mut self) {
        if self.buried_hdocs > self.heredocs.len() {
            return;
        }
        let hdocs = self.heredocs.split_off(self.buried_hdocs);
        if hdocs.is_empty() {
            return;
        }
        self.rune();
        let old = self.quote;
        for (i, r) in hdocs.iter().enumerate() {
            if self.err {
                break;
            }
            self.quote = if r.dash { HDOC_BODY_TABS } else { HDOC_BODY };
            let (stop, quoted) = unquoted_word_bytes(&r.delim);
            self.hdoc_stops.push(Some(stop));
            if i > 0 && self.r == b'\n' as u32 {
                self.rune();
            }
            if quoted {
                self.quoted_hdoc_word();
            } else {
                self.next();
                if let Some(word) = self.get_word() {
                    self.hdoc_fx[r.slot] = word.fx;
                }
            }
            if self.hdoc_stops.last().is_some_and(Option::is_some) {
                self.pos_err();
            }
            self.hdoc_stops.pop();
        }
        self.quote = old;
    }

    pub(super) fn got(&mut self, tok: Tok) -> bool {
        if self.tok == tok {
            self.next();
            return true;
        }
        false
    }

    fn got_rsrv(&mut self, val: &str) -> bool {
        if self.tok == Tok::LitWord && self.val == val {
            self.next();
            return true;
        }
        false
    }

    pub(super) fn matched(&mut self, right: Tok) {
        if !self.got(right) {
            self.pos_err();
        }
    }

    fn follow(&mut self, tok: Tok) {
        if !self.got(tok) {
            self.pos_err();
        }
    }

    fn follow_rsrv(&mut self, val: &str) {
        if !self.got_rsrv(val) {
            self.pos_err();
        }
    }

    fn follow_stmts(&mut self, stops: &[&str]) -> Vec<Effect> {
        if self.got(Tok::Semicolon) {
            self.pos_err();
            return Vec::new();
        }
        let (fx, count) = self.stmt_list_count(stops);
        if count < 1 {
            self.pos_err();
        }
        fx
    }

    fn follow_word_tok(&mut self) -> Option<Word> {
        let w = self.get_word();
        if w.is_none() {
            self.pos_err();
        }
        w
    }

    fn stmt_end(&mut self, end: &str) {
        if !self.got_rsrv(end) {
            self.pos_err();
        }
    }

    fn cur_err(&mut self) {
        self.pos_err();
    }

    pub(super) fn stmt_list(&mut self, stops: &[&str]) -> Vec<Effect> {
        self.stmt_list_count(stops).0
    }

    fn stmt_list_count(&mut self, stops: &[&str]) -> (Vec<Effect>, usize) {
        let mut out = Vec::new();
        let mut count = 0;
        let mut got_end = true;
        'stmts: while self.tok != Tok::Eof {
            let new_line = self.got(Tok::Newl);
            match self.tok {
                Tok::LitWord => {
                    for stop in stops {
                        if self.val == *stop {
                            break 'stmts;
                        }
                    }
                    if self.val == "}" {
                        self.cur_err();
                    }
                }
                Tok::RightParen => {
                    if self.quote == SUB_CMD {
                        break 'stmts;
                    }
                }
                Tok::BckQuote => {
                    if self.backquote_end() {
                        break 'stmts;
                    }
                }
                Tok::DblSemicolon | Tok::SemiAnd | Tok::DblSemiAnd => {
                    if self.quote == SWITCH_CASE {
                        break 'stmts;
                    }
                    self.cur_err();
                }
                _ => {}
            }
            if !new_line && !got_end {
                self.cur_err();
            }
            if self.tok == Tok::Eof {
                break;
            }
            match self.get_stmt(true, false, false) {
                None => {
                    self.pos_err();
                    break;
                }
                Some(s) => {
                    got_end = s.semicolon;
                    count += 1;
                    out.extend(s.effects());
                }
            }
        }
        (out, count)
    }

    pub(super) fn get_word(&mut self) -> Option<Word> {
        let w = self.word_any_number();
        if !w.parts.is_empty() && !self.err {
            return Some(w);
        }
        None
    }

    pub(super) fn get_lit(&mut self) -> String {
        if self.tok.is_lit() {
            let l = self.val.clone();
            self.next();
            return l;
        }
        String::new()
    }

    fn got_lit(&mut self) -> Option<String> {
        if self.tok.is_lit() {
            let l = self.val.clone();
            self.next();
            return Some(l);
        }
        None
    }

    fn word_any_number(&mut self) -> Word {
        let mut word = Word::default();
        self.word_parts(&mut word);
        word
    }

    fn word_parts(&mut self, word: &mut Word) {
        let reset = self.quote == NO_STATE;
        if reset {
            self.quote = UNQUOTED_WORD_CONT;
        }
        loop {
            match self.word_part() {
                None => break,
                Some((part, fx)) => {
                    word.parts.push(part);
                    word.fx.extend(fx);
                    if self.spaced {
                        break;
                    }
                }
            }
        }
        if reset {
            self.quote = NO_STATE;
        }
    }

    fn ensure_no_nested(&mut self) {
        if self.forbid_nested {
            self.pos_err();
        }
    }

    fn word_part(&mut self) -> Option<(Part, Vec<Effect>)> {
        match self.tok {
            Tok::Lit | Tok::LitWord | Tok::LitRedir => {
                let l = self.val.clone();
                self.next();
                Some((Part::Lit(l), Vec::new()))
            }
            Tok::DollBrace => {
                self.ensure_no_nested();
                match ch(self.r) {
                    '|' | ' ' | '\t' | '\n' => {
                        let old = self.pre_nested(SUB_CMD_BRACES);
                        self.rune();
                        self.next();
                        let fx = self.stmt_list(&["}"]);
                        self.post_nested(old);
                        if !self.got_rsrv("}") {
                            self.pos_err();
                        }
                        Some((Part::Other, fx))
                    }
                    _ => self.param_exp().map(|fx| (Part::Other, fx)),
                }
            }
            Tok::DollDblParen | Tok::DollBrack => {
                self.ensure_no_nested();
                let left = self.tok;
                let old = self.pre_nested(ARITHM_EXPR);
                self.next();
                if self.got(Tok::Hash) {
                    self.pos_err();
                }
                let x = self.follow_arithm();
                if left == Tok::DollBrack {
                    if self.tok != Tok::RightBrack {
                        self.pos_err();
                    }
                    self.post_nested(old);
                    self.next();
                } else {
                    self.arithm_end(old);
                }
                Some((Part::Other, x.fx))
            }
            Tok::DollParen => {
                self.ensure_no_nested();
                Some((Part::Other, self.cmd_subst()))
            }
            Tok::Dollar => match self.param_exp() {
                None => {
                    self.next();
                    Some((Part::Lit("$".to_string()), Vec::new()))
                }
                Some(fx) => {
                    self.ensure_no_nested();
                    Some((Part::Other, fx))
                }
            },
            Tok::AssgnParen => {
                // `=(` is a zsh process substitution.
                self.pos_err();
                None
            }
            Tok::CmdIn | Tok::CmdOut => {
                self.ensure_no_nested();
                let old = self.pre_nested(SUB_CMD);
                self.next();
                let fx = self.stmt_list(&[]);
                self.post_nested(old);
                self.matched(Tok::RightParen);
                Some((Part::Other, fx))
            }
            Tok::SglQuote | Tok::DollSglQuote => {
                let dollar = self.tok == Tok::DollSglQuote;
                let mut r = self.r;
                self.new_lit(r);
                loop {
                    match r {
                        0x5c => {
                            if dollar {
                                self.rune();
                            }
                        }
                        0x27 => {
                            let value = self.end_lit();
                            self.rune();
                            self.next();
                            return Some((Part::Sgl { dollar, value }, Vec::new()));
                        }
                        ESC_NEWL => {
                            if let Some(lit) = &mut self.lit_bs {
                                lit.extend_from_slice(b"\\\n");
                            }
                        }
                        EOF => {
                            self.tok = Tok::Eof;
                            self.pos_err();
                            return None;
                        }
                        _ => {}
                    }
                    r = self.rune();
                }
            }
            Tok::DblQuote | Tok::DollDblQuote => {
                if self.quote == DBL_QUOTES {
                    return None;
                }
                Some(self.dbl_quoted())
            }
            Tok::BckQuote => {
                if self.backquote_end() {
                    return None;
                }
                self.ensure_no_nested();
                let old = self.pre_nested(SUB_CMD_BCKQUO);
                self.open_bquotes += 1;
                let in_dbl = old.quote == DBL_QUOTES;
                if in_dbl {
                    self.open_bquote_dbls += 1;
                }
                self.rune();
                self.next();
                let fx = self.stmt_list(&[]);
                if self.tok == Tok::BckQuote && self.last_bquote_esc < self.open_bquotes - 1 {
                    self.tok = Tok::Eof;
                    self.pos_err();
                }
                self.post_nested(old);
                self.open_bquotes -= 1;
                if in_dbl {
                    self.open_bquote_dbls -= 1;
                }
                self.rune();
                if !self.got(Tok::BckQuote) {
                    self.pos_err();
                }
                Some((Part::Other, fx))
            }
            Tok::GlobQuest | Tok::GlobStar | Tok::GlobPlus | Tok::GlobAt | Tok::GlobExcl => {
                let mut lparens = 1;
                let mut r = self.r;
                self.new_lit(r);
                loop {
                    match r {
                        EOF => break,
                        0x28 => lparens += 1,
                        0x29 => {
                            lparens -= 1;
                            if lparens == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    r = self.rune();
                }
                self.end_lit();
                self.rune();
                self.next();
                if lparens != 0 {
                    self.pos_err();
                }
                Some((Part::Other, Vec::new()))
            }
            _ => None,
        }
    }

    fn cmd_subst(&mut self) -> Vec<Effect> {
        let old = self.pre_nested(SUB_CMD);
        self.next();
        let fx = self.stmt_list(&[]);
        self.post_nested(old);
        self.matched(Tok::RightParen);
        fx
    }

    fn dbl_quoted(&mut self) -> (Part, Vec<Effect>) {
        let old = self.quote;
        self.quote = DBL_QUOTES;
        self.next();
        let mut inner = Word::default();
        self.word_parts(&mut inner);
        self.quote = old;
        if !self.got(Tok::DblQuote) {
            self.pos_err();
        }
        (Part::Dbl(inner.parts), inner.fx)
    }

    fn param_name_start(&mut self, short: bool) -> bool {
        let r = self.peek() as u32;
        if single_rune_param(r) || param_name_rune(r) || (!short && (r == b'"' as u32 || r == 0x80))
        {
            self.rune();
            return true;
        }
        false
    }

    /// Parses `$name` or `${...}`; None means it was only a `$`.
    fn param_exp(&mut self) -> Option<Vec<Effect>> {
        let old = self.quote;
        self.quote = RUNE_BY_RUNE;
        let short = self.tok == Tok::Dollar;
        let mut fx = Vec::new();
        if !short && self.r == b'(' as u32 {
            // Parameter expansion flags are a zsh feature.
            self.pos_err();
        }
        let mut length = false;
        let mut excl = false;
        if !short {
            match ch(self.r) {
                '#' => {
                    if self.param_name_start(short) {
                        length = true;
                    }
                }
                '%' => {
                    if self.param_name_start(short) {
                        // `${%foo}` is a mksh feature.
                        self.pos_err();
                    }
                }
                '!' => {
                    if self.param_name_start(short) {
                        excl = true;
                    }
                }
                '+' => {
                    if self.param_name_start(short) {
                        // `${+foo}` is a zsh feature.
                        self.pos_err();
                    }
                }
                _ => {}
            }
        }
        let mut param: Option<String> = None;
        let mut length_flag = length;
        match self.param_exp_parameter(short, &mut length_flag, &mut param) {
            None => {
                self.quote = old;
                return None;
            }
            Some(()) => {}
        }
        let length = length_flag;
        if short {
            self.quote = old;
            self.next();
            return Some(fx);
        }
        if self.r == b'[' as u32 {
            if param.as_ref().is_some_and(|p| !valid_name(p)) {
                self.pos_err();
            }
            self.rune();
            fx.extend(self.either_index().fx);
        }
        let tok_rune = self.r;
        self.tok = self.param_token(self.r);
        if self.tok == Tok::RightBrace {
            self.quote = old;
            self.next();
            return Some(fx);
        }
        if self.tok != Tok::Eof && length {
            self.cur_err();
        }
        match self.tok {
            Tok::Slash | Tok::DblSlash => {
                self.quote = PARAM_EXP_REPL;
                self.next();
                if let Some(w) = self.get_word() {
                    fx.extend(w.fx);
                }
                self.quote = PARAM_EXP_EXP;
                if self.got(Tok::Slash) {
                    if let Some(w) = self.get_word() {
                        fx.extend(w.fx);
                    }
                }
            }
            Tok::Colon => {
                self.quote = PARAM_EXP_SLICE;
                self.next();
                if self.tok != Tok::Colon {
                    fx.extend(self.follow_arithm().fx);
                }
                if self.got(Tok::Colon) {
                    fx.extend(self.follow_arithm().fx);
                }
                self.quote = old;
                self.matched_arithm(Tok::RightBrace);
                return Some(fx);
            }
            Tok::Caret | Tok::DblCaret | Tok::Comma | Tok::DblComma => {
                fx.extend(self.param_exp_exp());
            }
            Tok::At | Tok::Star => {
                if self.tok == Tok::Star && !excl {
                    self.cur_err();
                } else if excl && self.r == b'}' as u32 {
                    self.next();
                } else {
                    fx.extend(self.param_exp_exp());
                }
            }
            Tok::Plus
            | Tok::ColPlus
            | Tok::Minus
            | Tok::ColMinus
            | Tok::Quest
            | Tok::ColQuest
            | Tok::Assgn
            | Tok::ColAssgn
            | Tok::Perc
            | Tok::DblPerc
            | Tok::Hash
            | Tok::DblHash
            | Tok::ColHash
            | Tok::ColPipe
            | Tok::ColStar => {
                fx.extend(self.param_exp_exp());
            }
            Tok::Eof => {}
            _ => {
                let _ = param_name_rune(tok_rune);
                self.cur_err();
            }
        }
        if self.tok != Tok::Eof && self.tok != Tok::RightBrace {
            self.tok = self.param_token(self.r);
        }
        self.quote = old;
        self.matched(Tok::RightBrace);
        Some(fx)
    }

    /// Reads the parameter name. None means a lone `$`.
    fn param_exp_parameter(
        &mut self,
        short: bool,
        length: &mut bool,
        param: &mut Option<String>,
    ) -> Option<()> {
        // Nested parameter expansions are a zsh feature.
        if !short {
            let quoted = self.r == b'"' as u32;
            if quoted {
                self.rune();
            }
            if self.r != b'$' as u32 {
                if quoted {
                    self.pos_err();
                    return Some(());
                }
            } else if matches!(self.peek(), b'{' | b'(') {
                self.pos_err();
                return Some(());
            }
        }
        match ch(self.r) {
            '?' | '-' if *length && self.peek() != b'}' => {
                *length = false;
                *param = Some("#".to_string());
            }
            '?' | '-' | '@' | '*' | '#' | '!' | '$' => {
                let r = ch(self.r);
                self.rune();
                *param = Some(r.to_string());
            }
            _ => {
                if short && single_rune_param(self.r) {
                    self.val = ch(self.r).to_string();
                    self.rune();
                } else {
                    self.new_lit(self.r);
                    while self.r != EOF {
                        if !param_name_rune(self.r) && self.r != ESC_NEWL {
                            break;
                        }
                        self.rune();
                    }
                    self.val = self.end_lit();
                    if !number_literal(self.val.as_bytes()) && !valid_name(&self.val) {
                        if short {
                            return None;
                        }
                        self.pos_err();
                    }
                }
                *param = Some(self.val.clone());
            }
        }
        Some(())
    }

    fn param_exp_exp(&mut self) -> Vec<Effect> {
        let tok = self.tok;
        if matches!(tok, Tok::ColHash | Tok::ColPipe | Tok::ColStar) {
            // `${name:#arg}` and friends are zsh features.
            self.pos_err();
        }
        self.quote = PARAM_EXP_EXP;
        self.next();
        if tok == Tok::At {
            if !self.tok.is_lit() {
                self.cur_err();
            }
            match self.val.as_str() {
                "a" | "k" | "u" | "A" | "E" | "K" | "L" | "P" | "U" | "Q" => {}
                _ => self.cur_err(),
            }
        }
        self.get_word().map(|w| w.fx).unwrap_or_default()
    }

    pub(super) fn either_index(&mut self) -> Arith {
        let old = self.quote;
        self.quote = PARAM_EXP_ARITHM;
        self.next();
        if self.tok == Tok::Star || self.tok == Tok::At {
            self.val = if self.tok == Tok::Star { "*" } else { "@" }.to_string();
            self.tok = Tok::LitWord;
        }
        let expr = self.follow_arithm();
        self.quote = old;
        self.matched_arithm(Tok::RightBrack);
        expr
    }

    fn has_valid_ident(&self) -> bool {
        if !self.tok.is_lit() {
            return false;
        }
        let end = self.eql_offs;
        if end > 0 {
            let mut end = end as usize;
            if self.val.as_bytes()[end - 1] == b'+' {
                end -= 1;
            }
            if valid_name(&self.val[..end]) {
                return true;
            }
        } else if !valid_name(&self.val) {
            return false;
        }
        self.r == b'[' as u32
    }

    fn get_assign(&mut self, need_equal: bool) -> Option<Assign> {
        let mut value_fx = Vec::new();
        let mut index_fx = Vec::new();
        let mut array_fx = Vec::new();
        let mut has_index = false;
        let mut has_array = false;
        let mut value_set = false;
        if self.eql_offs > 0 {
            let eql = self.eql_offs as usize;
            let left = self.val[eql + 1..].to_string();
            if !left.is_empty() {
                value_set = true;
            }
            self.next();
        } else {
            self.rune();
            has_index = true;
            index_fx = self.either_index().fx;
            if self.spaced || self.stop_token() {
                if need_equal {
                    self.pos_err();
                } else {
                    return Some(Assign {
                        fx: index_fx,
                        has_index,
                        has_array,
                    });
                }
            }
            if self.tok == Tok::AssgnParen {
                self.cur_err();
                return None;
            }
            if self.val.as_bytes().first() == Some(&b'+') {
                self.val.remove(0);
            }
            if self.val.as_bytes().first() != Some(&b'=') {
                self.pos_err();
                return None;
            }
            self.val.remove(0);
            if self.val.is_empty() {
                self.next();
            }
        }
        if self.spaced || self.stop_token() {
            return Some(Assign {
                fx: [value_fx, index_fx, array_fx].concat(),
                has_index,
                has_array,
            });
        }
        if !value_set && self.tok == Tok::LeftParen {
            has_array = true;
            let old = self.pre_nested(ARRAY_ELEMS);
            self.next();
            self.got(Tok::Newl);
            while self.tok != Tok::Eof && self.tok != Tok::RightParen {
                if self.tok == Tok::LeftBrack {
                    array_fx.extend(self.either_index().fx);
                    if self.tok == Tok::AssgnParen {
                        self.cur_err();
                        return None;
                    }
                    self.follow(Tok::Assgn);
                }
                match self.get_word() {
                    Some(w) => array_fx.extend(w.fx),
                    None => match self.tok {
                        Tok::Newl | Tok::RightParen | Tok::LeftBrack => {}
                        _ => {
                            self.cur_err();
                            return None;
                        }
                    },
                }
                self.got(Tok::Newl);
            }
            self.post_nested(old);
            self.matched(Tok::RightParen);
        } else if let Some(w) = self.get_word() {
            value_fx.extend(w.fx);
        }
        Some(Assign {
            fx: [value_fx, index_fx, array_fx].concat(),
            has_index,
            has_array,
        })
    }

    fn peek_redir(&self) -> bool {
        matches!(
            self.tok,
            Tok::LitRedir
                | Tok::RdrOut
                | Tok::AppOut
                | Tok::RdrIn
                | Tok::RdrInOut
                | Tok::DplIn
                | Tok::DplOut
                | Tok::RdrClob
                | Tok::AppClob
                | Tok::Hdoc
                | Tok::DashHdoc
                | Tok::WordHdoc
                | Tok::RdrAll
                | Tok::RdrAllClob
                | Tok::AppAll
                | Tok::AppAllClob
        )
    }

    fn do_redirect(&mut self, s: &mut Stmt) {
        self.got_lit();
        let op = self.tok;
        if matches!(op, Tok::AppClob | Tok::RdrAllClob | Tok::AppAllClob) {
            // These redirects are zsh features.
            self.pos_err();
        }
        self.next();
        match op {
            Tok::Hdoc | Tok::DashHdoc => {
                let old = self.quote;
                self.quote = HDOC_WORD;
                self.forbid_nested = true;
                let slot = self.hdoc_fx.len();
                self.hdoc_fx.push(Vec::new());
                self.heredocs.push(Heredoc {
                    slot,
                    dash: op == Tok::DashHdoc,
                    delim: Vec::new(),
                });
                let at = self.heredocs.len() - 1;
                let word = self.follow_word_tok();
                self.quote = old;
                self.forbid_nested = false;
                let mut fx = vec![Effect::Redir { harmless: true }];
                if let Some(word) = word {
                    // A word that closed the buried heredoc list is gone; only a live one needs its delimiter.
                    if let Some(h) = self.heredocs.get_mut(at) {
                        if h.slot == slot {
                            h.delim = word.parts.clone();
                        }
                    }
                    fx.extend(word.fx);
                }
                fx.push(Effect::Hdoc(slot));
                s.redirs.extend(fx);
                if self.tok == Tok::Newl {
                    self.do_heredocs();
                }
            }
            _ => {
                let word = self.follow_word_tok();
                let mut fx = Vec::new();
                if let Some(word) = word {
                    fx.push(Effect::Redir {
                        harmless: harmless(op, &word),
                    });
                    fx.extend(word.fx);
                } else {
                    fx.push(Effect::Redir { harmless: false });
                }
                s.redirs.extend(fx);
            }
        }
    }

    fn get_stmt(&mut self, read_end: bool, bin_cmd: bool, _fn_body: bool) -> Option<Stmt> {
        let ok = self.got_rsrv("!");
        let mut s = Stmt::new();
        if ok {
            s.negated = true;
            if self.stop_token() {
                self.pos_err();
            }
            if self.got_rsrv("!") {
                self.pos_err();
            }
        }
        let mut s = self.got_stmt_pipe(s, false)?;
        if self.err {
            return None;
        }
        while self.tok == Tok::AndAnd || self.tok == Tok::OrOr {
            if bin_cmd {
                return Some(s);
            }
            self.next();
            self.got(Tok::Newl);
            let y = self.get_stmt(false, true, false);
            let y = match y {
                Some(y) if !self.err => y,
                _ => {
                    self.pos_err();
                    return None;
                }
            };
            let mut fx = s.effects();
            fx.extend(y.effects());
            let mut merged = Stmt::new();
            merged.kind = CmdKind::Other(fx);
            s = merged;
        }
        if read_end {
            match self.tok {
                Tok::Semicolon | Tok::And | Tok::OrAnd => {
                    s.semicolon = true;
                    self.next();
                }
                _ => {}
            }
        }
        Some(s)
    }

    fn got_stmt_pipe(&mut self, mut s: Stmt, bin_cmd: bool) -> Option<Stmt> {
        while self.peek_redir() {
            self.do_redirect(&mut s);
        }
        let redirs_start = s.redirs.len();
        match self.tok {
            Tok::LitWord => {
                match self.val.as_str() {
                    "{" => self.block(&mut s),
                    "if" => self.if_clause(&mut s),
                    "while" | "until" => self.while_clause(&mut s),
                    "for" => self.for_clause(&mut s),
                    "case" => self.case_clause(&mut s),
                    "}" | "then" | "elif" | "fi" | "do" | "done" | "esac" => self.cur_err(),
                    "!" => {
                        if !s.negated {
                            self.cur_err();
                        }
                    }
                    "[[" => self.test_clause(&mut s),
                    "]]" => self.cur_err(),
                    "let" => self.let_clause(&mut s),
                    "function" => self.bash_func_decl(&mut s),
                    "declare" | "local" | "export" | "readonly" | "typeset" | "nameref" => {
                        self.decl_clause(&mut s)
                    }
                    "time" => self.time_clause(&mut s),
                    "coproc" => self.coproc_clause(&mut s),
                    "select" => self.select_clause(&mut s),
                    _ => {}
                }
                if s.has_cmd() {
                    // A compound command was parsed above.
                } else if self.has_valid_ident() {
                    self.call_expr(&mut s, None, true);
                } else {
                    let name = self.val.clone();
                    self.next();
                    if self.tok == Tok::LeftParen {
                        self.next();
                        self.follow(Tok::RightParen);
                        self.func_decl(&mut s);
                    } else {
                        let w = Word {
                            parts: vec![Part::Lit(name)],
                            fx: Vec::new(),
                        };
                        self.call_expr(&mut s, Some(w), false);
                    }
                }
            }
            Tok::BckQuote
            | Tok::Lit
            | Tok::DollBrace
            | Tok::DollDblParen
            | Tok::DollParen
            | Tok::Dollar
            | Tok::CmdIn
            | Tok::AssgnParen
            | Tok::CmdOut
            | Tok::SglQuote
            | Tok::DollSglQuote
            | Tok::DblQuote
            | Tok::DollDblQuote
            | Tok::DollBrack
            | Tok::GlobQuest
            | Tok::GlobStar
            | Tok::GlobPlus
            | Tok::GlobAt
            | Tok::GlobExcl => {
                if self.tok == Tok::BckQuote && self.backquote_end() {
                    // The backquote ends the command substitution around this statement.
                } else if self.has_valid_ident() {
                    self.call_expr(&mut s, None, true);
                } else {
                    let w = self.word_any_number();
                    if self.got(Tok::LeftParen) {
                        self.pos_err();
                    }
                    self.call_expr(&mut s, Some(w), false);
                }
            }
            Tok::LeftParen => {
                if self.r == b')' as u32 {
                    self.rune();
                    self.next();
                    self.func_decl(&mut s);
                } else {
                    self.subshell(&mut s);
                }
            }
            Tok::DblLeftParen => self.arithm_exp_cmd(&mut s),
            _ => {}
        }
        if !s.has_cmd() && s.redirs.is_empty() {
            return None;
        }
        if redirs_start > 0 && s.has_cmd() && !matches!(s.kind, CmdKind::Call(_)) {
            // Redirects before compound commands are a zsh feature.
            self.pos_err();
        }
        while self.peek_redir() {
            self.do_redirect(&mut s);
        }
        while self.tok == Tok::Or || self.tok == Tok::OrAnd {
            if bin_cmd {
                return Some(s);
            }
            self.next();
            self.got(Tok::Newl);
            let y = self.got_stmt_pipe(Stmt::new(), true);
            let y = match y {
                Some(y) if !self.err => y,
                _ => {
                    self.pos_err();
                    break;
                }
            };
            let negated = s.negated;
            let mut fx = s.effects();
            fx.extend(y.effects());
            let mut merged = Stmt::new();
            merged.kind = CmdKind::Other(fx);
            merged.negated = negated;
            s = merged;
        }
        Some(s)
    }

    fn subshell(&mut self, s: &mut Stmt) {
        let old = self.pre_nested(SUB_CMD);
        self.next();
        let fx = self.follow_stmts(&[]);
        self.post_nested(old);
        self.matched(Tok::RightParen);
        s.kind = CmdKind::Other(fx);
    }

    fn arithm_exp_cmd(&mut self, s: &mut Stmt) {
        let old = self.pre_nested(ARITHM_EXPR_CMD);
        self.next();
        if self.got(Tok::Hash) {
            self.pos_err();
        }
        let x = self.follow_arithm();
        self.arithm_end(old);
        s.kind = CmdKind::Other(x.fx);
    }

    fn block(&mut self, s: &mut Stmt) {
        self.next();
        let fx = self.follow_stmts(&["}"]);
        if !self.got_rsrv("}") {
            self.pos_err();
        }
        s.kind = CmdKind::Other(fx);
    }

    fn if_clause(&mut self, s: &mut Stmt) {
        let mut fx = Vec::new();
        self.next();
        fx.extend(self.follow_stmts(&["then"]));
        self.follow_rsrv("then");
        fx.extend(self.follow_stmts(&["fi", "elif", "else"]));
        while self.tok == Tok::LitWord && self.val == "elif" {
            self.next();
            fx.extend(self.follow_stmts(&["then"]));
            self.follow_rsrv("then");
            fx.extend(self.follow_stmts(&["fi", "elif", "else"]));
        }
        if self.got_rsrv("else") {
            fx.extend(self.follow_stmts(&["fi"]));
        }
        self.stmt_end("fi");
        s.kind = CmdKind::Other(fx);
    }

    fn while_clause(&mut self, s: &mut Stmt) {
        let mut fx = Vec::new();
        self.next();
        fx.extend(self.follow_stmts(&["do"]));
        self.follow_rsrv("do");
        fx.extend(self.follow_stmts(&["done"]));
        self.stmt_end("done");
        s.kind = CmdKind::Other(fx);
    }

    fn for_clause(&mut self, s: &mut Stmt) {
        let mut fx = Vec::new();
        self.next();
        fx.extend(self.loop_head());
        let end = if self.got_rsrv("{") {
            "}"
        } else {
            self.follow_rsrv("do");
            "done"
        };
        fx.extend(self.follow_stmts(&[end]));
        self.stmt_end(end);
        s.kind = CmdKind::Other(fx);
    }

    fn loop_head(&mut self) -> Vec<Effect> {
        if self.tok == Tok::DblLeftParen {
            let mut fx = Vec::new();
            let old = self.pre_nested(ARITHM_EXPR_CMD);
            self.next();
            if let Some(x) = self.arithm_expr(false) {
                fx.extend(x.fx);
            }
            if !self.got(Tok::DblSemicolon) {
                self.follow(Tok::Semicolon);
                if let Some(x) = self.arithm_expr(false) {
                    fx.extend(x.fx);
                }
                self.follow(Tok::Semicolon);
            }
            if let Some(x) = self.arithm_expr(false) {
                fx.extend(x.fx);
            }
            self.arithm_end(old);
            self.got(Tok::Semicolon);
            self.got(Tok::Newl);
            return fx;
        }
        self.word_iter()
    }

    fn word_iter(&mut self) -> Vec<Effect> {
        let mut fx = Vec::new();
        if self.got_lit().is_none() {
            self.pos_err();
        }
        if self.got(Tok::Semicolon) {
            self.got(Tok::Newl);
            return fx;
        }
        self.got(Tok::Newl);
        if self.got_rsrv("in") {
            while !self.stop_token() {
                match self.get_word() {
                    None => self.cur_err(),
                    Some(w) => fx.extend(w.fx),
                }
                if self.err {
                    break;
                }
            }
            self.got(Tok::Semicolon);
            self.got(Tok::Newl);
        } else if self.tok == Tok::LitWord && self.val == "do" {
        } else {
            self.pos_err();
        }
        fx
    }

    fn select_clause(&mut self, s: &mut Stmt) {
        let mut fx = Vec::new();
        self.next();
        fx.extend(self.word_iter());
        self.follow_rsrv("do");
        fx.extend(self.follow_stmts(&["done"]));
        self.stmt_end("done");
        s.kind = CmdKind::Other(fx);
    }

    fn case_clause(&mut self, s: &mut Stmt) {
        let mut fx = Vec::new();
        self.next();
        match self.get_word() {
            Some(w) => fx.extend(w.fx),
            None => self.pos_err(),
        }
        let mut end = "esac";
        self.got(Tok::Newl);
        if self.got_rsrv("{") {
            // `case i {` is a mksh feature.
            self.pos_err();
            end = "}";
        } else {
            self.follow_rsrv("in");
        }
        fx.extend(self.case_items(end));
        self.stmt_end(end);
        s.kind = CmdKind::Other(fx);
    }

    fn case_items(&mut self, stop: &str) -> Vec<Effect> {
        let mut fx = Vec::new();
        self.got(Tok::Newl);
        while self.tok != Tok::Eof && (self.tok != Tok::LitWord || self.val != stop) {
            self.got(Tok::LeftParen);
            while self.tok != Tok::Eof {
                match self.get_word() {
                    None => self.cur_err(),
                    Some(w) => fx.extend(w.fx),
                }
                if self.tok == Tok::RightParen {
                    break;
                }
                if !self.got(Tok::Or) {
                    self.cur_err();
                }
                if self.err {
                    break;
                }
            }
            let old = self.pre_nested(SWITCH_CASE);
            self.next();
            fx.extend(self.stmt_list(&[stop]));
            self.post_nested(old);
            match self.tok {
                Tok::DblSemicolon | Tok::SemiAnd | Tok::DblSemiAnd => {}
                _ => return fx,
            }
            self.next();
            self.got(Tok::Newl);
        }
        fx
    }

    fn test_clause(&mut self, s: &mut Stmt) {
        let old = self.pre_nested(TEST_EXPR);
        self.next();
        let x = self.test_expr_binary(false);
        if x.is_none() {
            self.pos_err();
        }
        if !self.got_rsrv("]]") {
            self.pos_err();
        }
        self.post_nested(old);
        s.kind = CmdKind::Other(x.map(|t| t.fx).unwrap_or_default());
    }

    fn test_expr_binary(&mut self, past_and_or: bool) -> Option<TestX> {
        self.got(Tok::Newl);
        let left = if past_and_or {
            self.test_expr_unary()
        } else {
            self.test_expr_binary(true)
        };
        let left = left?;
        self.got(Tok::Newl);
        #[derive(PartialEq)]
        enum Op {
            And,
            Or,
            ReMatch,
            Other,
        }
        let op = match self.tok {
            Tok::AndAnd => Op::And,
            Tok::OrOr => Op::Or,
            Tok::LitWord => {
                if self.val == "]]" {
                    return Some(left);
                }
                if !test_binary_op(&self.val) {
                    self.cur_err();
                    return None;
                }
                if self.val == "=~" {
                    Op::ReMatch
                } else {
                    Op::Other
                }
            }
            Tok::RdrIn | Tok::RdrOut => Op::Other,
            Tok::Eof | Tok::RightParen => return Some(left),
            _ => {
                self.cur_err();
                return None;
            }
        };
        match op {
            Op::And | Op::Or => {
                self.next();
                let y = self.test_expr_binary(false);
                if y.is_none() {
                    self.pos_err();
                }
                let mut fx = left.fx;
                fx.extend(y.map(|t| t.fx).unwrap_or_default());
                Some(TestX { fx, is_word: false })
            }
            _ => {
                if op == Op::ReMatch {
                    self.rx_open_parens = 0;
                    self.rx_first_part = true;
                    self.quote = TEST_EXPR_REGEXP;
                }
                if !left.is_word {
                    self.pos_err();
                }
                self.next();
                let y = self.follow_word_tok();
                let mut fx = left.fx;
                fx.extend(y.map(|w| w.fx).unwrap_or_default());
                Some(TestX { fx, is_word: false })
            }
        }
    }

    fn test_expr_unary(&mut self) -> Option<TestX> {
        match self.tok {
            Tok::Eof | Tok::RightParen => return None,
            Tok::LitWord => {
                if let Some(not) = test_unary_op(&self.val) {
                    if not {
                        self.next();
                        let x = self.test_expr_binary(false);
                        if x.is_none() {
                            self.pos_err();
                        }
                        return Some(TestX {
                            fx: x.map(|t| t.fx).unwrap_or_default(),
                            is_word: false,
                        });
                    }
                    self.next();
                    let w = self.follow_word_tok();
                    return Some(TestX {
                        fx: w.map(|w| w.fx).unwrap_or_default(),
                        is_word: false,
                    });
                }
                if self.val == "]]" {
                    return None;
                }
            }
            Tok::LeftParen => {
                self.next();
                let x = self.test_expr_binary(false);
                if x.is_none() {
                    self.pos_err();
                }
                self.matched(Tok::RightParen);
                return Some(TestX {
                    fx: x.map(|t| t.fx).unwrap_or_default(),
                    is_word: false,
                });
            }
            _ => {}
        }
        self.get_word().map(|w| TestX {
            fx: w.fx,
            is_word: true,
        })
    }

    fn decl_clause(&mut self, s: &mut Stmt) {
        let mut fx = vec![Effect::Opaque];
        self.next();
        while !self.stop_token() && !self.peek_redir() {
            if self.has_valid_ident() {
                if let Some(a) = self.get_assign(false) {
                    fx.extend(a.fx);
                }
            } else if self.tok.is_lit()
                && self.eql_offs > 0
                && !self.val[..self.eql_offs as usize].contains('{')
            {
                self.cur_err();
            } else if self.tok == Tok::LitWord && valid_name(&self.val) {
                self.got_lit();
            } else if let Some(w) = self.get_word() {
                fx.extend(w.fx);
            } else {
                self.pos_err();
            }
            if self.err {
                break;
            }
        }
        s.kind = CmdKind::Other(fx);
    }

    fn is_bash_compound_command(&self) -> bool {
        match self.tok {
            Tok::LeftParen | Tok::DblLeftParen => true,
            Tok::LitWord => matches!(
                self.val.as_str(),
                "{" | "if"
                    | "while"
                    | "until"
                    | "for"
                    | "case"
                    | "[["
                    | "coproc"
                    | "let"
                    | "function"
                    | "declare"
                    | "local"
                    | "export"
                    | "readonly"
                    | "typeset"
                    | "nameref"
            ),
            _ => false,
        }
    }

    fn time_clause(&mut self, s: &mut Stmt) {
        self.next();
        self.got_rsrv("-p");
        let inner = self.got_stmt_pipe(Stmt::new(), false);
        s.kind = CmdKind::Other(inner.map(Stmt::effects).unwrap_or_default());
    }

    fn coproc_clause(&mut self, s: &mut Stmt) {
        self.next();
        if self.is_bash_compound_command() {
            let inner = self.got_stmt_pipe(Stmt::new(), false);
            let mut fx = vec![Effect::Opaque];
            fx.extend(inner.map(Stmt::effects).unwrap_or_default());
            s.kind = CmdKind::Other(fx);
            return;
        }
        let name = self.get_word();
        let inner = self.got_stmt_pipe(Stmt::new(), false);
        let mut fx = vec![Effect::Opaque];
        match inner {
            None => {
                let Some(name) = name else {
                    self.pos_err();
                    return;
                };
                let call = Call {
                    assigns: false,
                    assign_fx: Vec::new(),
                    args: vec![name],
                };
                fx.extend(call.effects());
            }
            Some(inner) => match (name, inner.kind) {
                (Some(name), CmdKind::Call(mut call)) => {
                    call.args.insert(0, name);
                    let mut stmt = Stmt::new();
                    stmt.kind = CmdKind::Call(call);
                    stmt.redirs = inner.redirs;
                    fx.extend(stmt.effects());
                }
                (name, kind) => {
                    if let Some(name) = name {
                        fx.extend(name.fx);
                    }
                    let mut stmt = Stmt::new();
                    stmt.kind = kind;
                    stmt.redirs = inner.redirs;
                    fx.extend(stmt.effects());
                }
            },
        }
        s.kind = CmdKind::Other(fx);
    }

    fn let_clause(&mut self, s: &mut Stmt) {
        let old = self.pre_nested(ARITHM_EXPR_LET);
        self.next();
        let mut fx = Vec::new();
        let mut count = 0;
        while !self.stop_token() && !self.peek_redir() {
            match self.arithm_expr(true) {
                None => break,
                Some(x) => {
                    fx.extend(x.fx);
                    count += 1;
                }
            }
            if self.err {
                break;
            }
        }
        if count == 0 {
            self.pos_err();
        }
        self.post_nested(old);
        s.kind = CmdKind::Other(fx);
    }

    fn bash_func_decl(&mut self, s: &mut Stmt) {
        self.next();
        let mut names = 0;
        while self.tok == Tok::LitWord && self.val != "{" {
            names += 1;
            self.next();
        }
        let has_parens = self.got(Tok::LeftParen);
        match names {
            0 => self.pos_err(),
            1 => {}
            _ => self.pos_err(),
        }
        if has_parens {
            self.follow(Tok::RightParen);
        }
        self.func_decl(s);
    }

    fn call_expr(&mut self, s: &mut Stmt, w: Option<Word>, assign: bool) {
        let mut call = Call {
            assigns: false,
            assign_fx: Vec::new(),
            args: Vec::new(),
        };
        let mut array_assign = false;
        if let Some(w) = w {
            call.args.push(w);
        }
        if assign {
            if let Some(a) = self.get_assign(true) {
                call.assigns = true;
                array_assign |= a.has_index || a.has_array;
                call.assign_fx.extend(a.fx);
            } else {
                call.assigns = true;
            }
        }
        'args: loop {
            match self.tok {
                Tok::Eof
                | Tok::Newl
                | Tok::Semicolon
                | Tok::And
                | Tok::Or
                | Tok::AndAnd
                | Tok::OrOr
                | Tok::OrAnd
                | Tok::DblSemicolon
                | Tok::SemiAnd
                | Tok::DblSemiAnd => break 'args,
                Tok::LitWord => {
                    if call.args.is_empty() && self.has_valid_ident() {
                        call.assigns = true;
                        match self.get_assign(true) {
                            Some(a) => {
                                array_assign |= a.has_index || a.has_array;
                                call.assign_fx.extend(a.fx);
                            }
                            None => {}
                        }
                        continue;
                    }
                    let w = Word {
                        parts: vec![Part::Lit(self.val.clone())],
                        fx: Vec::new(),
                    };
                    self.next();
                    call.args.push(w);
                }
                Tok::Lit => {
                    if call.args.is_empty() && self.has_valid_ident() {
                        call.assigns = true;
                        match self.get_assign(true) {
                            Some(a) => {
                                array_assign |= a.has_index || a.has_array;
                                call.assign_fx.extend(a.fx);
                            }
                            None => {}
                        }
                        continue;
                    }
                    let w = self.word_any_number();
                    call.args.push(w);
                }
                Tok::BckQuote
                | Tok::DollBrace
                | Tok::DollDblParen
                | Tok::DollParen
                | Tok::Dollar
                | Tok::CmdIn
                | Tok::AssgnParen
                | Tok::CmdOut
                | Tok::SglQuote
                | Tok::DollSglQuote
                | Tok::DblQuote
                | Tok::DollDblQuote
                | Tok::DollBrack
                | Tok::GlobQuest
                | Tok::GlobStar
                | Tok::GlobPlus
                | Tok::GlobAt
                | Tok::GlobExcl => {
                    if self.tok == Tok::BckQuote && self.backquote_end() {
                        break 'args;
                    }
                    let w = self.word_any_number();
                    call.args.push(w);
                }
                Tok::DblLeftParen | Tok::LeftParen => {
                    self.cur_err();
                }
                Tok::RightParen => {
                    if self.quote == SUB_CMD {
                        break 'args;
                    }
                    self.cur_err();
                }
                _ => {
                    if self.peek_redir() {
                        self.do_redirect(s);
                        continue;
                    }
                    self.cur_err();
                }
            }
            if self.err {
                break;
            }
        }
        if !call.args.is_empty() && array_assign {
            self.pos_err();
        }
        s.kind = CmdKind::Call(call);
    }

    fn func_decl(&mut self, s: &mut Stmt) {
        self.got(Tok::Newl);
        let body = self.get_stmt(false, false, true);
        let mut fx = vec![Effect::Opaque];
        match body {
            Some(body) => fx.extend(body.effects()),
            None => self.pos_err(),
        }
        s.kind = CmdKind::Other(fx);
    }
}

pub(crate) struct TestX {
    fx: Vec<Effect>,
    is_word: bool,
}
