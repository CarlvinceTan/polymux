//! The arithmetic expression parser of the mvdan port (parser_arithm.go).

use super::lex::valid_name;
use super::{ARITHM_EXPR_LET, Effect, PARAM_EXP_ARITHM, Parser, Part, Tok, Word};

/// A parsed arithmetic expression, kept as the effects inside it and whether it is a name.
#[derive(Default, Clone)]
pub(crate) struct Arith {
    pub fx: Vec<Effect>,
    pub name: bool,
}

type Next = fn(&mut Parser, bool) -> Option<Arith>;

fn binary(x: Option<Arith>, y: Option<Arith>) -> Option<Arith> {
    let mut fx = x.map(|a| a.fx).unwrap_or_default();
    fx.extend(y.map(|a| a.fx).unwrap_or_default());
    Some(Arith { fx, name: false })
}

impl Parser {
    pub(super) fn arithm_expr(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_comma(compact)
    }

    fn arithm_expr_comma(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(compact, Parser::arithm_expr_assign, &[Tok::Comma])
    }

    fn arithm_expr_assign(&mut self, compact: bool) -> Option<Arith> {
        let value = self.arithm_expr_ternary(compact);
        if matches!(
            self.tok,
            Tok::AddAssgn
                | Tok::SubAssgn
                | Tok::MulAssgn
                | Tok::QuoAssgn
                | Tok::RemAssgn
                | Tok::AndAssgn
                | Tok::OrAssgn
                | Tok::XorAssgn
                | Tok::ShlAssgn
                | Tok::ShrAssgn
                | Tok::Assgn
        ) {
            if compact && self.spaced {
                return value;
            }
            if !value.as_ref().is_some_and(|v| v.name) {
                self.pos_err();
            }
            self.next_arith_op(compact);
            let y = self.arithm_expr_assign(compact);
            if y.is_none() {
                self.pos_err();
            }
            return binary(value, y);
        }
        value
    }

    fn arithm_expr_ternary(&mut self, compact: bool) -> Option<Arith> {
        let value = self.arithm_expr_lor(compact);
        if self.tok != Tok::Quest || (compact && self.spaced) {
            return value;
        }
        if value.is_none() {
            self.pos_err();
        }
        self.next_arith_op(compact);
        if self.tok == Tok::Colon {
            self.pos_err();
        }
        let true_expr = self.arithm_expr(compact);
        if true_expr.is_none() {
            self.pos_err();
        }
        if self.tok != Tok::Colon {
            self.pos_err();
        }
        self.next_arith_op(compact);
        let false_expr = self.arithm_expr_ternary(compact);
        if false_expr.is_none() {
            self.pos_err();
        }
        binary(value, binary(true_expr, false_expr))
    }

    fn arithm_expr_lor(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(
            compact,
            Parser::arithm_expr_land,
            &[Tok::OrOr, Tok::DblCaret],
        )
    }

    fn arithm_expr_land(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(compact, Parser::arithm_expr_bor, &[Tok::AndAnd])
    }

    fn arithm_expr_bor(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(compact, Parser::arithm_expr_bxor, &[Tok::Or])
    }

    fn arithm_expr_bxor(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(compact, Parser::arithm_expr_band, &[Tok::Caret])
    }

    fn arithm_expr_band(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(compact, Parser::arithm_expr_equality, &[Tok::And])
    }

    fn arithm_expr_equality(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(
            compact,
            Parser::arithm_expr_comparison,
            &[Tok::Equal, Tok::Nequal],
        )
    }

    fn arithm_expr_comparison(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(
            compact,
            Parser::arithm_expr_shift,
            &[Tok::RdrIn, Tok::RdrOut, Tok::Lequal, Tok::Gequal],
        )
    }

    fn arithm_expr_shift(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(
            compact,
            Parser::arithm_expr_addition,
            &[Tok::Hdoc, Tok::AppOut],
        )
    }

    fn arithm_expr_addition(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(
            compact,
            Parser::arithm_expr_multiplication,
            &[Tok::Plus, Tok::Minus],
        )
    }

    fn arithm_expr_multiplication(&mut self, compact: bool) -> Option<Arith> {
        self.arithm_expr_binary(
            compact,
            Parser::arithm_expr_power,
            &[Tok::Star, Tok::Slash, Tok::Perc],
        )
    }

    fn arithm_expr_power(&mut self, compact: bool) -> Option<Arith> {
        let value = self.arithm_expr_unary(compact);
        if self.tok != Tok::Power || (compact && self.spaced) {
            return value;
        }
        if value.is_none() {
            self.pos_err();
        }
        self.next_arith_op(compact);
        let y = self.arithm_expr_power(compact);
        if y.is_none() {
            self.pos_err();
        }
        binary(value, y)
    }

    fn arithm_expr_unary(&mut self, compact: bool) -> Option<Arith> {
        if !compact {
            self.got(Tok::Newl);
        }
        if matches!(
            self.tok,
            Tok::ExclMark | Tok::Tilde | Tok::Plus | Tok::Minus
        ) {
            self.next_arith_op(compact);
            let x = self.arithm_expr_unary(compact);
            if x.is_none() {
                self.pos_err();
            }
            return Some(Arith {
                fx: x.map(|a| a.fx).unwrap_or_default(),
                name: false,
            });
        }
        self.arithm_expr_value(compact)
    }

    fn arithm_expr_value(&mut self, compact: bool) -> Option<Arith> {
        let x: Arith;
        match self.tok {
            Tok::AddAdd | Tok::SubSub => {
                self.next_arith(compact);
                if self.tok != Tok::LitWord {
                    self.pos_err();
                }
                let inner = self.arithm_expr_value(compact);
                return Some(Arith {
                    fx: inner.map(|a| a.fx).unwrap_or_default(),
                    name: false,
                });
            }
            Tok::LeftParen => {
                self.next_arith_op(compact);
                let inner = self.follow_arithm();
                self.matched(Tok::RightParen);
                if self.quote == PARAM_EXP_ARITHM && self.tok == Tok::LitWord {
                    // Subscript flags are a zsh feature.
                    self.pos_err();
                }
                x = Arith {
                    fx: inner.fx,
                    name: false,
                };
            }
            Tok::LeftBrack | Tok::Colon => {
                self.pos_err();
                return None;
            }
            Tok::LitWord => {
                let lit = self.get_lit();
                if self.tok != Tok::LeftBrack {
                    let name = valid_name(&lit);
                    x = Arith {
                        fx: Vec::new(),
                        name,
                    };
                } else {
                    let index = self.either_index();
                    x = Arith {
                        fx: index.fx,
                        name: true,
                    };
                }
            }
            _ => {
                if self.tok == Tok::BckQuote
                    && self.quote == ARITHM_EXPR_LET
                    && self.open_bquotes > 0
                {
                    return None;
                }
                match self.get_word() {
                    Some(w) => {
                        let name = word_is_name(&w);
                        x = Arith { fx: w.fx, name };
                    }
                    None => return None,
                }
            }
        }
        if compact && self.spaced {
            return Some(x);
        }
        if !compact {
            self.got(Tok::Newl);
        }
        if self.tok == Tok::AddAdd || self.tok == Tok::SubSub {
            if !x.name {
                self.pos_err();
            }
            self.next_arith(compact);
            return Some(Arith {
                fx: x.fx,
                name: false,
            });
        }
        Some(x)
    }

    fn next_arith(&mut self, compact: bool) -> bool {
        self.next();
        if compact && self.spaced {
            return true;
        }
        if !compact {
            self.got(Tok::Newl);
        }
        false
    }

    fn next_arith_op(&mut self, compact: bool) {
        if self.next_arith(compact) {
            self.pos_err();
        }
    }

    fn arithm_expr_binary(&mut self, compact: bool, next_op: Next, ops: &[Tok]) -> Option<Arith> {
        let mut value = next_op(self, compact);
        loop {
            let found = ops.contains(&self.tok);
            if !found || (compact && self.spaced) {
                return value;
            }
            if value.is_none() {
                self.pos_err();
            }
            self.next_arith_op(compact);
            let y = next_op(self, compact);
            if y.is_none() {
                self.pos_err();
            }
            value = binary(value, y);
        }
    }

    pub(super) fn follow_arithm(&mut self) -> Arith {
        match self.arithm_expr(false) {
            Some(x) => x,
            None => {
                self.pos_err();
                Arith::default()
            }
        }
    }

    pub(super) fn peek_arithm_end(&self) -> bool {
        self.tok == Tok::RightParen && self.r == b')' as u32
    }

    pub(super) fn matched_arithm(&mut self, right: Tok) {
        if !self.got(right) {
            self.pos_err();
        }
    }

    pub(super) fn arithm_end(&mut self, old: super::SaveState) {
        if !self.peek_arithm_end() {
            self.pos_err();
            return;
        }
        self.rune();
        self.post_nested(old);
        self.next();
    }
}

fn word_is_name(word: &Word) -> bool {
    word.parts.len() == 1 && matches!(&word.parts[0], Part::Lit(v) if valid_name(v))
}
