use std::fmt;

use super::Expr;
use crate::analysis::Analyzer;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseError {
    pub offset: usize,
    pub message: String,
}
impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "query error at {}: {}", self.offset, self.message)
    }
}
impl std::error::Error for ParseError {}

pub struct QueryParser {
    analyzer: Analyzer,
}
impl Default for QueryParser {
    fn default() -> Self {
        Self {
            analyzer: Analyzer::v2(),
        }
    }
}

impl QueryParser {
    pub fn new(analyzer: Analyzer) -> Self {
        Self { analyzer }
    }
    pub fn parse(&self, input: &str) -> Result<Expr, ParseError> {
        let tokens = lex(input)?;
        let mut parser = Parser {
            tokens,
            cursor: 0,
            analyzer: &self.analyzer,
        };
        let expr = parser.parse_or()?;
        if parser.cursor != parser.tokens.len() {
            return Err(parser.error("unexpected trailing token"));
        }
        Ok(expr)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum T {
    Word(String),
    Phrase(String),
    Colon,
    LParen,
    RParen,
    And,
    Or,
    Not,
}
#[derive(Clone, Debug)]
struct Spanned {
    token: T,
    start: usize,
}

fn lex(input: &str) -> Result<Vec<Spanned>, ParseError> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < input.len() {
        let ch = input[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        match ch {
            ':' => {
                out.push(Spanned {
                    token: T::Colon,
                    start: i,
                });
                i += 1;
            }
            '(' => {
                out.push(Spanned {
                    token: T::LParen,
                    start: i,
                });
                i += 1;
            }
            ')' => {
                out.push(Spanned {
                    token: T::RParen,
                    start: i,
                });
                i += 1;
            }
            '"' => {
                let start = i;
                i += 1;
                let mut value = String::new();
                let mut closed = false;
                while i < input.len() {
                    let c = input[i..].chars().next().unwrap();
                    i += c.len_utf8();
                    if c == '"' {
                        closed = true;
                        break;
                    } else if c == '\\' && i < input.len() {
                        let e = input[i..].chars().next().unwrap();
                        i += e.len_utf8();
                        value.push(e);
                    } else {
                        value.push(c);
                    }
                }
                if !closed {
                    return Err(ParseError {
                        offset: start,
                        message: "unterminated phrase".into(),
                    });
                }
                out.push(Spanned {
                    token: T::Phrase(value),
                    start,
                });
            }
            _ => {
                let start = i;
                while i < input.len() {
                    let c = input[i..].chars().next().unwrap();
                    if c.is_whitespace() || ":()\"".contains(c) {
                        break;
                    }
                    i += c.len_utf8();
                }
                let word = &input[start..i];
                let token = match word.to_ascii_uppercase().as_str() {
                    "AND" => T::And,
                    "OR" => T::Or,
                    "NOT" => T::Not,
                    _ => T::Word(word.into()),
                };
                out.push(Spanned { token, start });
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: Vec<Spanned>,
    cursor: usize,
    analyzer: &'a Analyzer,
}
impl<'a> Parser<'a> {
    fn parse_or(&mut self) -> Result<Expr, ParseError> {
        let mut nodes = vec![self.parse_and()?];
        while self.peek_is(&T::Or) {
            self.cursor += 1;
            nodes.push(self.parse_and()?)
        }
        Ok(if nodes.len() == 1 {
            nodes.pop().unwrap()
        } else {
            Expr::Or(nodes)
        })
    }
    fn parse_and(&mut self) -> Result<Expr, ParseError> {
        let mut nodes = vec![self.parse_unary()?];
        loop {
            if self.peek_is(&T::And) {
                self.cursor += 1;
                nodes.push(self.parse_unary()?)
            } else if self.starts_primary() {
                nodes.push(self.parse_unary()?)
            } else {
                break;
            }
        }
        Ok(if nodes.len() == 1 {
            nodes.pop().unwrap()
        } else {
            Expr::And(nodes)
        })
    }
    fn parse_unary(&mut self) -> Result<Expr, ParseError> {
        if self.peek_is(&T::Not) {
            self.cursor += 1;
            Ok(Expr::Not(Box::new(self.parse_unary()?)))
        } else {
            self.parse_primary()
        }
    }
    fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        if self.peek_is(&T::LParen) {
            self.cursor += 1;
            let e = self.parse_or()?;
            if !self.peek_is(&T::RParen) {
                return Err(self.error("expected ')'"));
            }
            self.cursor += 1;
            return Ok(e);
        }
        let first = match self.next() {
            Some(value) => value.clone(),
            None => return Err(self.error("expected term")),
        };
        let mut field = None;
        let value = if matches!(&first.token, T::Word(_)) && self.peek_is(&T::Colon) {
            if let T::Word(name) = first.token {
                field = Some(name)
            }
            self.cursor += 1;
            match self.next() {
                Some(value) => value.clone(),
                None => return Err(self.error("expected value after field ':'")),
            }
        } else {
            first
        };
        match value.token {
            T::Word(mut word) => {
                let prefix = word.ends_with('*');
                if prefix {
                    word.pop();
                }
                if word.is_empty() {
                    return Err(self.error("empty term"));
                }
                Ok(Expr::Term {
                    field,
                    term: self.analyzer.normalize_term(&word),
                    prefix,
                    boost: 1.0,
                })
            }
            T::Phrase(text) => {
                let terms = self
                    .analyzer
                    .analyze(&text)
                    .into_iter()
                    .map(|t| t.term)
                    .collect::<Vec<_>>();
                if terms.is_empty() {
                    Err(self.error("empty phrase"))
                } else {
                    Ok(Expr::Phrase {
                        field,
                        terms,
                        slop: 0,
                        boost: 1.0,
                    })
                }
            }
            _ => Err(self.error("expected term or phrase")),
        }
    }
    fn starts_primary(&self) -> bool {
        matches!(
            self.tokens.get(self.cursor).map(|s| &s.token),
            Some(T::Word(_) | T::Phrase(_) | T::LParen | T::Not)
        )
    }
    fn peek_is(&self, t: &T) -> bool {
        self.tokens
            .get(self.cursor)
            .is_some_and(|s| std::mem::discriminant(&s.token) == std::mem::discriminant(t))
    }
    fn next(&mut self) -> Option<&Spanned> {
        let i = self.cursor;
        if i < self.tokens.len() {
            self.cursor += 1;
            Some(&self.tokens[i])
        } else {
            None
        }
    }
    fn error(&self, message: &str) -> ParseError {
        ParseError {
            offset: self.tokens.get(self.cursor).map(|s| s.start).unwrap_or(0),
            message: message.into(),
        }
    }
}
