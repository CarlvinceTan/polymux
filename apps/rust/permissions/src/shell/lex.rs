//! The lexer half of a port of mvdan.cc/sh/v3/syntax (v3.14.1), bash variant only.
//! Names and control flow follow the Go source so the two can be compared line by line.

use super::{
    ALL_ARITHM_EXPR, ALL_KEEP_SPACES, ALL_PARAM_EXP, ALL_REG_TOKENS, ARRAY_ELEMS, DBL_QUOTES,
    HDOC_BODY, HDOC_BODY_TABS, HDOC_WORD, PARAM_EXP_ARITHM, PARAM_EXP_EXP, PARAM_EXP_REPL, Parser,
    RUNE_BY_RUNE, SUB_CMD_BCKQUO, SUB_CMD_BRACES, TEST_EXPR, TEST_EXPR_REGEXP, Tok,
    UNQUOTED_WORD_CONT,
};

pub(super) const EOF: u32 = 0x11_0000;
pub(super) const ESC_NEWL: u32 = 0x11_0001;
const RUNE_SELF: u8 = 0x80;

pub(super) fn ch(r: u32) -> char {
    char::from_u32(r).unwrap_or('\u{fffd}')
}

fn bquote_escaped(b: u8) -> bool {
    matches!(b, b'$' | b'`' | b'\\')
}

fn ascii_letter(r: u32) -> bool {
    (b'a' as u32..=b'z' as u32).contains(&r) || (b'A' as u32..=b'Z' as u32).contains(&r)
}

fn ascii_digit(r: u32) -> bool {
    (b'0' as u32..=b'9' as u32).contains(&r)
}

pub(super) fn positional_rune_param(r: u32) -> bool {
    ascii_digit(r)
}

pub(super) fn single_rune_param(r: u32) -> bool {
    matches!(r, 0x40 | 0x2a | 0x23 | 0x24 | 0x3f | 0x21 | 0x2d) || positional_rune_param(r)
}

pub(super) fn param_name_rune(r: u32) -> bool {
    ascii_letter(r) || ascii_digit(r) || r == b'_' as u32
}

pub(super) fn valid_name(val: &str) -> bool {
    if val.is_empty() {
        return false;
    }
    for (i, r) in val.chars().enumerate() {
        let r = r as u32;
        if ascii_letter(r) || r == b'_' as u32 || (i > 0 && ascii_digit(r)) {
            continue;
        }
        return false;
    }
    true
}

pub(super) fn number_literal(val: &[u8]) -> bool {
    !val.is_empty() && val.iter().all(|b| b.is_ascii_digit())
}

fn utf8_len(r: u32) -> usize {
    char::from_u32(r).map_or(1, char::len_utf8)
}

impl Parser {
    pub(super) fn rune(&mut self) -> u32 {
        let mut bquotes = 0;
        loop {
            if self.bsp >= self.bs.len() {
                self.r = EOF;
                self.w = 1;
                return EOF;
            }
            let b = self.bs[self.bsp];
            if b < RUNE_SELF {
                self.bsp += 1;
                match b {
                    0 => continue,
                    b'\r' => {
                        if self.peek() == b'\n' {
                            continue;
                        }
                    }
                    b'\\' => {
                        if self.r == b'\\' as u32 {
                        } else if self.peek() == b'\n' {
                            self.bsp += 1;
                            self.w = 1;
                            self.r = ESC_NEWL;
                            return ESC_NEWL;
                        } else if self.peek_two() == (b'\r', b'\n') {
                            self.bsp += 2;
                            self.w = 2;
                            self.r = ESC_NEWL;
                            return ESC_NEWL;
                        }
                        if self.open_bquotes > 0
                            && self.bsp < self.bs.len()
                            && ((bquotes < self.open_bquotes && bquote_escaped(self.bs[self.bsp]))
                                || (bquotes < self.open_bquote_dbls && self.bs[self.bsp] == b'"'))
                        {
                            bquotes += 1;
                            continue;
                        }
                    }
                    _ => {}
                }
                if b == b'`' {
                    self.last_bquote_esc = bquotes;
                }
                if let Some(lit) = &mut self.lit_bs {
                    lit.push(b);
                }
                self.w = 1;
                self.r = b as u32;
                return self.r;
            }
            // The input is a &str, so this is always a whole valid rune.
            let rest = &self.bs[self.bsp..];
            let width = match rest[0] {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            }
            .min(rest.len());
            let text = std::str::from_utf8(&rest[..width]).unwrap_or("\u{fffd}");
            self.r = text.chars().next().map_or(0xfffd, |c| c as u32);
            if let Some(lit) = &mut self.lit_bs {
                lit.extend_from_slice(&rest[..width]);
            }
            self.bsp += width;
            self.w = width;
            return self.r;
        }
    }

    pub(super) fn peek(&self) -> u8 {
        self.bs.get(self.bsp).copied().unwrap_or(RUNE_SELF)
    }

    pub(super) fn peek_two(&self) -> (u8, u8) {
        (
            self.bs.get(self.bsp).copied().unwrap_or(RUNE_SELF),
            self.bs.get(self.bsp + 1).copied().unwrap_or(RUNE_SELF),
        )
    }

    fn next_keep_spaces(&mut self) {
        let mut r = self.r;
        if self.quote != HDOC_BODY && self.quote != HDOC_BODY_TABS {
            while r == ESC_NEWL {
                r = self.rune();
            }
        }
        match self.quote {
            RUNE_BY_RUNE => self.tok = Tok::Illegal,
            DBL_QUOTES => match r {
                0x60 | 0x22 | 0x24 => self.tok = self.dq_token(r),
                _ => self.advance_lit_dquote(r),
            },
            HDOC_BODY | HDOC_BODY_TABS => match r {
                0x60 | 0x24 => self.tok = self.dq_token(r),
                _ => self.advance_lit_hdoc(r),
            },
            PARAM_EXP_REPL | PARAM_EXP_EXP => {
                if self.quote == PARAM_EXP_REPL && r == b'/' as u32 {
                    self.rune();
                    self.tok = Tok::Slash;
                } else {
                    match ch(r) {
                        '}' => self.tok = self.param_token(r),
                        '`' | '"' | '$' | '\'' => self.tok = self.reg_token(r),
                        _ => self.advance_lit_other(r),
                    }
                }
            }
            _ => {}
        }
        if self.err {
            self.tok = Tok::Eof;
        }
    }

    pub(super) fn next(&mut self) {
        if self.r == EOF {
            self.tok = Tok::Eof;
            return;
        }
        self.spaced = false;
        if self.quote & ALL_KEEP_SPACES != 0 {
            self.next_keep_spaces();
            return;
        }
        let mut r = self.r;
        while r == ESC_NEWL {
            r = self.rune();
        }
        'again: loop {
            loop {
                match r {
                    EOF => {
                        self.tok = Tok::Eof;
                        return;
                    }
                    ESC_NEWL => r = self.rune(),
                    0x20 | 0x09 | 0x0d => {
                        self.spaced = true;
                        r = self.rune();
                    }
                    0x0a => {
                        if self.tok == Tok::Newl {
                            r = self.rune();
                            continue;
                        }
                        self.spaced = true;
                        self.tok = Tok::Newl;
                        if self.quote != HDOC_WORD && self.heredocs.len() > self.buried_hdocs {
                            self.do_heredocs();
                        }
                        return;
                    }
                    _ => break,
                }
            }
            if self.quote & ALL_REG_TOKENS != 0 {
                match ch(r) {
                    ';' | '"' | '\'' | '(' | ')' | '$' | '|' | '&' | '>' | '<' | '`' => {
                        self.tok = self.reg_token(r);
                    }
                    '#' => {
                        if !self.spaced
                            && (self.quote == UNQUOTED_WORD_CONT || self.quote == TEST_EXPR)
                        {
                            self.advance_lit_none(r);
                            return;
                        }
                        r = self.rune();
                        self.new_lit(r);
                        loop {
                            match r {
                                0x0a | EOF => break,
                                ESC_NEWL => {
                                    if let Some(lit) = &mut self.lit_bs {
                                        lit.extend_from_slice(b"\\\n");
                                    }
                                    break;
                                }
                                0x60 if self.backquote_end() => break,
                                _ => {}
                            }
                            r = self.rune();
                        }
                        self.lit_bs = None;
                        self.next();
                    }
                    '[' => {
                        if self.quote == ARRAY_ELEMS
                            && (self.spaced || self.tok == Tok::LeftParen || self.tok == Tok::Newl)
                        {
                            self.rune();
                            self.tok = Tok::LeftBrack;
                        } else {
                            self.advance_lit_none(r);
                        }
                    }
                    '=' => {
                        if self.peek() == b'(' {
                            self.rune();
                            self.rune();
                            self.tok = Tok::AssgnParen;
                        } else if self.quote == ARRAY_ELEMS {
                            self.rune();
                            self.tok = Tok::Assgn;
                        } else {
                            self.advance_lit_none(r);
                        }
                    }
                    '?' | '*' | '+' | '@' | '!' => {
                        if self.extended_glob() {
                            self.tok = match ch(r) {
                                '?' => Tok::GlobQuest,
                                '*' => Tok::GlobStar,
                                '+' => Tok::GlobPlus,
                                '@' => Tok::GlobAt,
                                _ => Tok::GlobExcl,
                            };
                            self.rune();
                            self.rune();
                        } else {
                            self.advance_lit_none(r);
                        }
                    }
                    _ => self.advance_lit_none(r),
                }
            } else if self.quote == PARAM_EXP_ARITHM && r == b'#' as u32 {
                self.advance_lit_other(r);
            } else if self.quote & ALL_ARITHM_EXPR != 0 && arithm_ops(r) {
                self.tok = self.arithm_token(r);
            } else if self.quote & ALL_PARAM_EXP != 0 && param_ops(r) {
                self.tok = self.param_token(r);
            } else if self.quote == TEST_EXPR_REGEXP {
                if !self.rx_first_part && self.spaced {
                    self.quote = TEST_EXPR;
                    continue 'again;
                }
                self.rx_first_part = false;
                match ch(r) {
                    ';' | '"' | '\'' | '$' | '&' | '>' | '<' | '`' => {
                        self.tok = self.reg_token(r);
                    }
                    ')' => {
                        if self.rx_open_parens > 0 {
                            self.advance_lit_re(r);
                        } else {
                            self.tok = Tok::RightParen;
                            self.quote = TEST_EXPR;
                            self.rune();
                        }
                    }
                    _ => self.advance_lit_re(r),
                }
            } else if reg_ops(r) {
                self.tok = self.reg_token(r);
            } else {
                self.advance_lit_other(r);
            }
            break;
        }
        if self.err {
            self.tok = Tok::Eof;
        }
    }

    fn extended_glob(&mut self) -> bool {
        if self.val == "function" {
            return false;
        }
        if self.peek() == b'(' {
            let (_, p2) = self.peek_two();
            return p2 != b')';
        }
        false
    }

    fn reg_token(&mut self, r: u32) -> Tok {
        match ch(r) {
            '\'' => {
                self.rune();
                Tok::SglQuote
            }
            '"' => {
                self.rune();
                Tok::DblQuote
            }
            '`' => Tok::BckQuote,
            '&' => match ch(self.rune()) {
                '&' => {
                    self.rune();
                    Tok::AndAnd
                }
                '>' => match ch(self.rune()) {
                    '|' => {
                        self.rune();
                        Tok::RdrAllClob
                    }
                    '>' => {
                        if self.rune() == b'|' as u32 {
                            self.rune();
                            Tok::AppAllClob
                        } else {
                            Tok::AppAll
                        }
                    }
                    _ => Tok::RdrAll,
                },
                _ => Tok::And,
            },
            '|' => match ch(self.rune()) {
                '|' => {
                    self.rune();
                    Tok::OrOr
                }
                '&' => {
                    self.rune();
                    Tok::OrAnd
                }
                _ => Tok::Or,
            },
            '$' => match ch(self.rune()) {
                '\'' => {
                    self.rune();
                    Tok::DollSglQuote
                }
                '"' => {
                    self.rune();
                    Tok::DollDblQuote
                }
                '{' => {
                    self.rune();
                    Tok::DollBrace
                }
                '[' => {
                    self.rune();
                    Tok::DollBrack
                }
                '(' => {
                    if self.rune() == b'(' as u32 {
                        self.rune();
                        Tok::DollDblParen
                    } else {
                        Tok::DollParen
                    }
                }
                _ => Tok::Dollar,
            },
            '(' => {
                if self.rune() == b'(' as u32 && self.quote != TEST_EXPR {
                    self.rune();
                    Tok::DblLeftParen
                } else {
                    Tok::LeftParen
                }
            }
            ')' => {
                self.rune();
                Tok::RightParen
            }
            ';' => match ch(self.rune()) {
                ';' => {
                    if self.rune() == b'&' as u32 {
                        self.rune();
                        Tok::DblSemiAnd
                    } else {
                        Tok::DblSemicolon
                    }
                }
                '&' => {
                    self.rune();
                    Tok::SemiAnd
                }
                _ => Tok::Semicolon,
            },
            '<' => match ch(self.rune()) {
                '<' => match ch(self.rune()) {
                    '-' => {
                        self.rune();
                        Tok::DashHdoc
                    }
                    '<' => {
                        self.rune();
                        Tok::WordHdoc
                    }
                    _ => Tok::Hdoc,
                },
                '>' => {
                    self.rune();
                    Tok::RdrInOut
                }
                '&' => {
                    self.rune();
                    Tok::DplIn
                }
                '(' => {
                    self.rune();
                    Tok::CmdIn
                }
                _ => Tok::RdrIn,
            },
            '>' => match ch(self.rune()) {
                '>' => {
                    if self.rune() == b'|' as u32 {
                        self.rune();
                        Tok::AppClob
                    } else {
                        Tok::AppOut
                    }
                }
                '&' => {
                    self.rune();
                    Tok::DplOut
                }
                '|' => {
                    self.rune();
                    Tok::RdrClob
                }
                '(' => {
                    self.rune();
                    Tok::CmdOut
                }
                _ => Tok::RdrOut,
            },
            _ => unreachable!("reg_token called with a non-operator"),
        }
    }

    fn dq_token(&mut self, r: u32) -> Tok {
        match ch(r) {
            '"' => {
                self.rune();
                Tok::DblQuote
            }
            '`' => Tok::BckQuote,
            _ => match ch(self.rune()) {
                '{' => {
                    self.rune();
                    Tok::DollBrace
                }
                '[' => {
                    self.rune();
                    Tok::DollBrack
                }
                '(' => {
                    if self.rune() == b'(' as u32 {
                        self.rune();
                        Tok::DollDblParen
                    } else {
                        Tok::DollParen
                    }
                }
                _ => Tok::Dollar,
            },
        }
    }

    pub(super) fn param_token(&mut self, r: u32) -> Tok {
        match r {
            EOF => return Tok::Eof,
            _ => {}
        }
        match ch(r) {
            '}' => {
                self.rune();
                Tok::RightBrace
            }
            ':' => match ch(self.rune()) {
                '+' => {
                    self.rune();
                    Tok::ColPlus
                }
                '-' => {
                    self.rune();
                    Tok::ColMinus
                }
                '?' => {
                    self.rune();
                    Tok::ColQuest
                }
                '=' => {
                    self.rune();
                    Tok::ColAssgn
                }
                '#' => {
                    self.rune();
                    Tok::ColHash
                }
                '|' => {
                    self.rune();
                    Tok::ColPipe
                }
                '*' => {
                    self.rune();
                    Tok::ColStar
                }
                _ => Tok::Colon,
            },
            '+' => {
                self.rune();
                Tok::Plus
            }
            '-' => {
                self.rune();
                Tok::Minus
            }
            '?' => {
                self.rune();
                Tok::Quest
            }
            '=' => {
                self.rune();
                Tok::Assgn
            }
            '%' => {
                if self.rune() == b'%' as u32 {
                    self.rune();
                    Tok::DblPerc
                } else {
                    Tok::Perc
                }
            }
            '#' => {
                if self.rune() == b'#' as u32 {
                    self.rune();
                    Tok::DblHash
                } else {
                    Tok::Hash
                }
            }
            '!' => {
                self.rune();
                Tok::ExclMark
            }
            ']' => {
                self.rune();
                Tok::RightBrack
            }
            '/' => {
                if self.rune() == b'/' as u32 {
                    self.rune();
                    Tok::DblSlash
                } else {
                    Tok::Slash
                }
            }
            '^' => {
                if self.rune() == b'^' as u32 {
                    self.rune();
                    Tok::DblCaret
                } else {
                    Tok::Caret
                }
            }
            ',' => {
                if self.rune() == b',' as u32 {
                    self.rune();
                    Tok::DblComma
                } else {
                    Tok::Comma
                }
            }
            '@' => {
                self.rune();
                Tok::At
            }
            '*' => {
                self.rune();
                Tok::Star
            }
            _ => Tok::Illegal,
        }
    }

    fn arithm_token(&mut self, r: u32) -> Tok {
        match ch(r) {
            '!' => {
                if self.rune() == b'=' as u32 {
                    self.rune();
                    Tok::Nequal
                } else {
                    Tok::ExclMark
                }
            }
            '=' => {
                if self.rune() == b'=' as u32 {
                    self.rune();
                    Tok::Equal
                } else {
                    Tok::Assgn
                }
            }
            '~' => {
                self.rune();
                Tok::Tilde
            }
            '(' => {
                self.rune();
                Tok::LeftParen
            }
            ')' => {
                self.rune();
                Tok::RightParen
            }
            '&' => match ch(self.rune()) {
                '&' => {
                    self.rune();
                    Tok::AndAnd
                }
                '=' => {
                    self.rune();
                    Tok::AndAssgn
                }
                _ => Tok::And,
            },
            '|' => match ch(self.rune()) {
                '|' => {
                    self.rune();
                    Tok::OrOr
                }
                '=' => {
                    self.rune();
                    Tok::OrAssgn
                }
                _ => Tok::Or,
            },
            '<' => match ch(self.rune()) {
                '<' => {
                    if self.rune() == b'=' as u32 {
                        self.rune();
                        Tok::ShlAssgn
                    } else {
                        Tok::Hdoc
                    }
                }
                '=' => {
                    self.rune();
                    Tok::Lequal
                }
                _ => Tok::RdrIn,
            },
            '>' => match ch(self.rune()) {
                '>' => {
                    if self.rune() == b'=' as u32 {
                        self.rune();
                        Tok::ShrAssgn
                    } else {
                        Tok::AppOut
                    }
                }
                '=' => {
                    self.rune();
                    Tok::Gequal
                }
                _ => Tok::RdrOut,
            },
            '+' => match ch(self.rune()) {
                '+' => {
                    self.rune();
                    Tok::AddAdd
                }
                '=' => {
                    self.rune();
                    Tok::AddAssgn
                }
                _ => Tok::Plus,
            },
            '-' => match ch(self.rune()) {
                '-' => {
                    self.rune();
                    Tok::SubSub
                }
                '=' => {
                    self.rune();
                    Tok::SubAssgn
                }
                _ => Tok::Minus,
            },
            '%' => {
                if self.rune() == b'=' as u32 {
                    self.rune();
                    Tok::RemAssgn
                } else {
                    Tok::Perc
                }
            }
            '*' => match ch(self.rune()) {
                '*' => {
                    if self.rune() == b'=' as u32 {
                        // Only zsh has **=, so bash reads ** and then =.
                    }
                    Tok::Power
                }
                '=' => {
                    self.rune();
                    Tok::MulAssgn
                }
                _ => Tok::Star,
            },
            '/' => {
                if self.rune() == b'=' as u32 {
                    self.rune();
                    Tok::QuoAssgn
                } else {
                    Tok::Slash
                }
            }
            '^' => match ch(self.rune()) {
                '^' => {
                    self.rune();
                    Tok::DblCaret
                }
                '=' => {
                    self.rune();
                    Tok::XorAssgn
                }
                _ => Tok::Caret,
            },
            '[' => {
                self.rune();
                Tok::LeftBrack
            }
            ']' => {
                self.rune();
                Tok::RightBrack
            }
            ',' => {
                self.rune();
                Tok::Comma
            }
            '?' => {
                self.rune();
                Tok::Quest
            }
            ':' => {
                self.rune();
                Tok::Colon
            }
            '#' => {
                self.rune();
                Tok::Hash
            }
            '.' => {
                self.rune();
                Tok::Period
            }
            _ => unreachable!("arithm_token called with a non-operator"),
        }
    }

    pub(super) fn new_lit(&mut self, r: u32) {
        let mut lit = Vec::new();
        if r < RUNE_SELF as u32 {
            lit.push(r as u8);
        } else if r != EOF && r != ESC_NEWL {
            let w = utf8_len(r);
            lit.extend_from_slice(&self.bs[self.bsp - w..self.bsp]);
        }
        self.lit_bs = Some(lit);
    }

    pub(super) fn end_lit_bytes(&mut self) -> Vec<u8> {
        let mut lit = self.lit_bs.take().unwrap_or_default();
        if self.r != EOF && self.r != ESC_NEWL {
            lit.truncate(lit.len().saturating_sub(self.w));
        }
        lit
    }

    pub(super) fn end_lit(&mut self) -> String {
        String::from_utf8_lossy(&self.end_lit_bytes()).into_owned()
    }

    fn lit_len(&self) -> usize {
        self.lit_bs.as_ref().map_or(0, Vec::len)
    }

    fn lit_byte(&self, at: usize) -> u8 {
        self.lit_bs
            .as_ref()
            .and_then(|l| l.get(at))
            .copied()
            .unwrap_or(0)
    }

    fn is_lit_redir(&self) -> bool {
        let Some(all) = &self.lit_bs else {
            return false;
        };
        let lit = &all[..all.len().saturating_sub(1)];
        if lit.is_empty() {
            return false;
        }
        if lit[0] == b'{' && lit[lit.len() - 1] == b'}' {
            let mut name = &lit[1..lit.len() - 1];
            if !name.is_empty() && name[name.len() - 1] == b']' {
                if let Some(i) = name.iter().position(|&b| b == b'[') {
                    if i > 0 && i < name.len() - 2 {
                        name = &name[..i];
                    }
                }
            }
            return valid_name(&String::from_utf8_lossy(name));
        }
        number_literal(lit)
    }

    fn advance_lit_other(&mut self, mut r: u32) {
        let mut tok = Tok::LitWord;
        self.new_lit(r);
        'lit: while r != EOF {
            match ch(r) {
                '\\' => {
                    self.rune();
                }
                '\'' | '"' | '`' | '$' => {
                    tok = Tok::Lit;
                    break 'lit;
                }
                '}' => {
                    if self.quote & ALL_PARAM_EXP != 0 {
                        break 'lit;
                    }
                }
                '/' => {
                    if self.quote != PARAM_EXP_EXP {
                        break 'lit;
                    }
                }
                ':' | '=' | '%' | '^' | ',' | '?' | '!' | '~' | '*' => {
                    if self.quote & ALL_ARITHM_EXPR != 0 {
                        break 'lit;
                    }
                }
                '.' => {
                    if self.quote & ALL_ARITHM_EXPR != 0 {
                        break 'lit;
                    }
                }
                '[' | ']' => {
                    if self.quote & ALL_ARITHM_EXPR != 0 {
                        break 'lit;
                    }
                    if self.quote & ALL_KEEP_SPACES == 0 {
                        break 'lit;
                    }
                }
                '+' | '-' | ' ' | '\t' | ';' | '&' | '>' | '<' | '|' | '(' | ')' | '\n' | '\r' => {
                    if self.quote & ALL_KEEP_SPACES == 0 {
                        break 'lit;
                    }
                }
                _ => {}
            }
            r = self.rune();
        }
        self.tok = tok;
        self.val = self.end_lit();
    }

    fn advance_lit_none(&mut self, mut r: u32) {
        self.eql_offs = -1;
        let mut tok = Tok::LitWord;
        self.new_lit(r);
        'lit: while r != EOF {
            match ch(r) {
                ' ' | '\t' | '\n' | '\r' | '&' | '|' | ';' | ')' | '(' => break 'lit,
                '\\' => {
                    self.rune();
                }
                '>' | '<' => {
                    if self.peek() == b'(' {
                        tok = Tok::Lit;
                    } else if self.is_lit_redir() {
                        tok = Tok::LitRedir;
                    }
                    break 'lit;
                }
                '`' => {
                    if self.quote != SUB_CMD_BCKQUO {
                        tok = Tok::Lit;
                    }
                    break 'lit;
                }
                '"' | '\'' | '$' => {
                    tok = Tok::Lit;
                    break 'lit;
                }
                '?' | '*' | '+' | '@' | '!' => {
                    if self.extended_glob() {
                        tok = Tok::Lit;
                        break 'lit;
                    }
                }
                '=' => {
                    if self.eql_offs < 0 {
                        self.eql_offs = self.lit_len() as isize - 1;
                    }
                }
                '}' => {
                    if self.quote == SUB_CMD_BRACES && self.lit_len() == 1 {
                        self.rune();
                        break 'lit;
                    }
                }
                '[' => {
                    if self.lit_byte(0) == b'{' {
                        // Words beginning with '{' are kept whole in bash.
                    } else if self.lit_len() > 1 && self.lit_byte(0) != b'[' {
                        tok = Tok::Lit;
                        break 'lit;
                    }
                }
                _ => {}
            }
            r = self.rune();
        }
        self.tok = tok;
        self.val = self.end_lit();
    }

    fn advance_lit_dquote(&mut self, mut r: u32) {
        let mut tok = Tok::LitWord;
        self.new_lit(r);
        while r != EOF {
            match r {
                0x22 => break,
                0x5c => {
                    self.rune();
                }
                ESC_NEWL | 0x60 | 0x24 => {
                    tok = Tok::Lit;
                    break;
                }
                _ => {}
            }
            r = self.rune();
        }
        self.tok = tok;
        self.val = self.end_lit();
    }

    fn advance_lit_hdoc(&mut self, mut r: u32) {
        let mut last_tok = self.tok;
        while r == ESC_NEWL {
            r = self.rune();
            last_tok = Tok::Lit;
        }
        self.tok = Tok::Lit;
        self.new_lit(r);
        while self.quote == HDOC_BODY_TABS && r == b'\t' as u32 {
            r = self.rune();
        }
        let mut l_start = self.lit_len() as isize - 1;
        let stop = self
            .hdoc_stops
            .last()
            .cloned()
            .flatten()
            .unwrap_or_default();
        loop {
            match r {
                ESC_NEWL | 0x24 => {
                    self.val = self.end_lit();
                    return;
                }
                0x5c => {
                    self.rune();
                }
                0x60 | 0x0a | EOF => {
                    if r == 0x60 && !self.backquote_end() {
                        self.val = self.end_lit();
                        return;
                    }
                    if l_start == 0 && last_tok == Tok::Lit {
                        // This line starts right after an escaped newline.
                    } else if l_start >= 0 {
                        let all = self.lit_bs.clone().unwrap_or_default();
                        let mut line = &all[l_start as usize..];
                        if r != EOF && !line.is_empty() {
                            line = &line[..line.len() - 1];
                        }
                        if line == &stop[..] {
                            self.tok = Tok::LitWord;
                            let mut full = self.end_lit_bytes();
                            full.truncate(l_start as usize);
                            self.val = String::from_utf8_lossy(&full).into_owned();
                            if self.val.is_empty() {
                                self.tok = Tok::Newl;
                            }
                            if let Some(last) = self.hdoc_stops.last_mut() {
                                *last = None;
                            }
                            return;
                        }
                    }
                    if r != 0x0a {
                        return;
                    }
                    while self.quote == HDOC_BODY_TABS && self.peek() == b'\t' {
                        self.rune();
                    }
                    l_start = self.lit_len() as isize;
                }
                _ => {}
            }
            r = self.rune();
        }
    }

    pub(super) fn quoted_hdoc_word(&mut self) -> Option<String> {
        let mut r = self.r;
        self.new_lit(r);
        let stop = self
            .hdoc_stops
            .last()
            .cloned()
            .flatten()
            .unwrap_or_default();
        loop {
            if r == EOF {
                return None;
            }
            while self.quote == HDOC_BODY_TABS && r == b'\t' as u32 {
                r = self.rune();
            }
            let l_start = self.lit_len() as isize - 1;
            loop {
                match r {
                    EOF | 0x0a => break,
                    0x60 if self.backquote_end() => break,
                    ESC_NEWL => {
                        if let Some(lit) = &mut self.lit_bs {
                            lit.extend_from_slice(b"\\\n");
                        }
                        break;
                    }
                    _ => {}
                }
                r = self.rune();
            }
            if l_start < 0 {
                r = self.rune();
                continue;
            }
            let all = self.lit_bs.clone().unwrap_or_default();
            let mut line = &all[l_start as usize..];
            if r != EOF && !line.is_empty() {
                line = &line[..line.len() - 1];
            }
            if line == &stop[..] {
                if let Some(last) = self.hdoc_stops.last_mut() {
                    *last = None;
                }
                let mut full = self.end_lit_bytes();
                full.truncate(l_start as usize);
                let val = String::from_utf8_lossy(&full).into_owned();
                return if val.is_empty() { None } else { Some(val) };
            }
            r = self.rune();
        }
    }

    fn advance_lit_re(&mut self, mut r: u32) {
        self.new_lit(r);
        loop {
            match ch(r) {
                '\\' => {
                    self.rune();
                }
                '(' => self.rx_open_parens += 1,
                ')' => {
                    self.rx_open_parens -= 1;
                    if self.rx_open_parens < 0 {
                        self.tok = Tok::LitWord;
                        self.val = self.end_lit();
                        self.quote = TEST_EXPR;
                        return;
                    }
                }
                ' ' | '\t' | '\r' | '\n' | ';' | '&' | '>' | '<' => {
                    if self.rx_open_parens <= 0 {
                        self.tok = Tok::LitWord;
                        self.val = self.end_lit();
                        self.quote = TEST_EXPR;
                        return;
                    }
                }
                '"' | '\'' | '$' | '`' => {
                    self.tok = Tok::Lit;
                    self.val = self.end_lit();
                    return;
                }
                _ => {
                    if r == EOF {
                        self.tok = Tok::LitWord;
                        self.val = self.end_lit();
                        self.quote = super::NO_STATE;
                        return;
                    }
                }
            }
            r = self.rune();
        }
    }

    pub(super) fn stop_token(&self) -> bool {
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
            | Tok::DblSemiAnd
            | Tok::RightParen => true,
            Tok::BckQuote => self.backquote_end(),
            _ => false,
        }
    }

    pub(super) fn backquote_end(&self) -> bool {
        self.last_bquote_esc < self.open_bquotes
    }
}

fn reg_ops(r: u32) -> bool {
    matches!(
        ch(r),
        ';' | '"' | '\'' | '(' | ')' | '$' | '|' | '&' | '>' | '<' | '`'
    )
}

fn param_ops(r: u32) -> bool {
    matches!(
        ch(r),
        '}' | '#'
            | '!'
            | ':'
            | '-'
            | '+'
            | '='
            | '?'
            | '%'
            | '['
            | ']'
            | '/'
            | '^'
            | ','
            | '@'
            | '*'
    )
}

fn arithm_ops(r: u32) -> bool {
    matches!(
        ch(r),
        '+' | '-'
            | '!'
            | '~'
            | '*'
            | '/'
            | '%'
            | '('
            | ')'
            | '^'
            | '<'
            | '>'
            | ':'
            | '='
            | ','
            | '?'
            | '|'
            | '&'
            | '['
            | ']'
            | '#'
            | '.'
    )
}
