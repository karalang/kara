//! Imports of Rust code whose Kāra home is the standard library under
//! another name.
//!
//! - The `regex` crate (B-2026-12-03-20): `use regex::Regex;` (or a
//!   `{..}` group of `Regex`, `Match`, `Captures`) is `import
//!   std.regex.{..};` (library/regex.md). The crate's free `regex::escape(s)`
//!   is `Regex.escape(s)`, and `Regex::new(p)` is `Regex.compile(p)`; the
//!   same fix rewrites them where the file calls them.
//! - Unix's file extensions (B-2026-12-03-21): `use
//!   std::os::unix::fs::{symlink, PermissionsExt};`. Kāra's `fs.symlink`
//!   and `fs.set_permissions(path, mode)` need no import, so the line goes,
//!   a bare `symlink(..)` call becomes `fs.symlink(..)`, and
//!   `fs::Permissions::from_mode(m)` becomes the mode `m` itself.

use crate::resolver::{SpanKey, TextEdit};
use crate::token::{Span, Token};

/// The `std.regex` name of an item of the `regex` crate.
fn regex_item(name: &str) -> Option<&'static str> {
    Some(match name {
        "Regex" => "Regex",
        "Match" => "Match",
        "Captures" => "Captures",
        _ => return None,
    })
}

impl super::Parser {
    fn lib_ident(&self, i: usize) -> Option<&str> {
        match self.tokens.get(i).map(|t| &t.token) {
            Some(Token::Identifier { name, .. }) => Some(name.as_str()),
            _ => None,
        }
    }

    fn lib_sep(&self, i: usize) -> bool {
        matches!(
            self.tokens.get(i).map(|t| &t.token),
            Some(Token::ColonColon | Token::Dot)
        )
    }

    /// The leaves of a `use` path from token `from`: one name, or a flat
    /// `{..}` group of names, with the index of the `;` after them.
    fn lib_use_leaves(&self, from: usize) -> Option<(Vec<String>, usize)> {
        let token = |i: usize| self.tokens.get(i).map(|t| &t.token);
        if let Some(name) = self.lib_ident(from) {
            return matches!(token(from + 1), Some(Token::Semicolon))
                .then(|| (vec![name.to_string()], from + 1));
        }
        if !matches!(token(from), Some(Token::LeftBrace)) {
            return None;
        }
        let mut names = Vec::new();
        let mut i = from + 1;
        loop {
            names.push(self.lib_ident(i)?.to_string());
            i += 1;
            match token(i) {
                Some(Token::Comma) if matches!(token(i + 1), Some(Token::RightBrace)) => {
                    i += 1;
                    break;
                }
                Some(Token::Comma) => i += 1,
                Some(Token::RightBrace) => break,
                _ => return None,
            }
        }
        matches!(token(i + 1), Some(Token::Semicolon)).then_some((names, i + 1))
    }

    /// The span from token `first` through token `last`.
    fn lib_span(&self, first: usize, last: usize) -> Span {
        let a = self.tokens[first].span;
        let b = self.tokens[last].span;
        Span {
            length: b.offset + b.length - a.offset,
            ..a
        }
    }

    /// `use regex::Regex;` / `use regex::{Regex, Captures};` with the cursor
    /// at the keyword: one diagnostic whose fix writes the `std.regex`
    /// import and the crate's calls the file makes, the statement skipped,
    /// and `true`. `false`, consuming nothing, for anything else.
    pub(crate) fn reject_rust_regex_import(&mut self) -> bool {
        let at = self.pos;
        if self.lib_ident(at + 1) != Some("regex")
            || !matches!(
                self.tokens.get(at + 2).map(|t| &t.token),
                Some(Token::ColonColon)
            )
        {
            return false;
        }
        let Some((leaves, semi)) = self.lib_use_leaves(at + 3) else {
            return false;
        };
        let Some(mut names) = leaves
            .iter()
            .map(|l| regex_item(l))
            .collect::<Option<Vec<&str>>>()
        else {
            return false;
        };
        let whole = self.lib_span(at, semi);
        let mut edits = Vec::new();
        // The crate's calls after the line: `regex::escape(` and
        // `Regex::new(`. Their `::` becomes a `.` so the path's own fix does
        // not overlap this one.
        let mut i = semi + 1;
        while i + 3 < self.tokens.len() {
            let is_call = matches!(self.tokens[i + 3].token, Token::LeftParen)
                && matches!(self.tokens[i + 1].token, Token::ColonColon)
                && !(i > 0 && self.lib_sep(i - 1));
            match (self.lib_ident(i), self.lib_ident(i + 2)) {
                (Some("regex"), Some("escape")) if is_call => {
                    let span = self.lib_span(i, i + 2);
                    edits.push(TextEdit {
                        offset: span.offset,
                        length: span.length,
                        replacement: "Regex.escape".to_string(),
                    });
                    self.tokens[i].token = Token::Identifier {
                        name: "Regex".to_string(),
                        raw: false,
                    };
                    self.tokens[i + 1].token = Token::Dot;
                    if !names.contains(&"Regex") {
                        names.insert(0, "Regex");
                    }
                }
                (Some("Regex"), Some("new")) if is_call => {
                    let span = self.lib_span(i, i + 2);
                    edits.push(TextEdit {
                        offset: span.offset,
                        length: span.length,
                        replacement: "Regex.compile".to_string(),
                    });
                    self.tokens[i + 1].token = Token::Dot;
                    self.tokens[i + 2].token = Token::Identifier {
                        name: "compile".to_string(),
                        raw: false,
                    };
                }
                _ => {}
            }
            i += 1;
        }
        let import = format!("import std.regex.{{{}}};", names.join(", "));
        edits.insert(
            0,
            TextEdit {
                offset: whole.offset,
                length: whole.length,
                replacement: import.clone(),
            },
        );
        self.error_at(
            &format!(
                "`regex` is a Rust crate -- Kāra's regular expressions are the library's \
                 `std.regex`, with the same pattern syntax (library/regex.md): `{import}`; \
                 its `Regex::new(p)` is `Regex.compile(p)` and `regex::escape(s)` is \
                 `Regex.escape(s)`"
            ),
            whole,
        );
        self.fix_diffs.insert(SpanKey::from_span(&whole), edits);
        self.pos = semi + 1;
        true
    }

    /// `use std::os::unix::fs::{symlink, PermissionsExt};` (or one of the
    /// two alone), with the cursor at the keyword: one diagnostic whose fix
    /// deletes the line and rewrites the calls it served, the statement
    /// skipped, and `true`. `false`, consuming nothing, for anything else.
    pub(crate) fn reject_rust_unix_fs_import(&mut self) -> bool {
        let at = self.pos;
        let path = ["std", "os", "unix", "fs"];
        for (k, seg) in path.iter().enumerate() {
            if self.lib_ident(at + 1 + 2 * k) != Some(seg) || !self.lib_sep(at + 2 + 2 * k) {
                return false;
            }
        }
        if !matches!(
            self.tokens.get(at + 2).map(|t| &t.token),
            Some(Token::ColonColon)
        ) {
            return false;
        }
        let Some((leaves, semi)) = self.lib_use_leaves(at + 9) else {
            return false;
        };
        if !leaves
            .iter()
            .all(|l| l == "symlink" || l == "PermissionsExt")
        {
            return false;
        }
        let whole = self.lib_span(at, semi);
        let length = self.rust_use_line_length(whole);
        let mut edits = vec![TextEdit {
            offset: whole.offset,
            length,
            replacement: String::new(),
        }];
        let token = |p: &Self, i: usize| p.tokens.get(i).map(|t| t.token.clone());
        let mut i = semi + 1;
        while i + 1 < self.tokens.len() {
            let after_sep = i > 0 && self.lib_sep(i - 1);
            if leaves.iter().any(|l| l == "symlink")
                && self.lib_ident(i) == Some("symlink")
                && matches!(token(self, i + 1), Some(Token::LeftParen))
                && !after_sep
            {
                edits.push(TextEdit {
                    offset: self.tokens[i].span.offset,
                    length: 0,
                    replacement: "fs.".to_string(),
                });
            }
            // `Permissions::from_mode(m)`, after `fs::` or `std::fs::`.
            if self.lib_ident(i) == Some("Permissions")
                && matches!(token(self, i + 1), Some(Token::ColonColon))
                && self.lib_ident(i + 2) == Some("from_mode")
                && matches!(token(self, i + 3), Some(Token::LeftParen))
            {
                let mut first = i;
                if first >= 2 && self.lib_ident(first - 2) == Some("fs") && self.lib_sep(first - 1)
                {
                    first -= 2;
                    if first >= 2
                        && self.lib_ident(first - 2) == Some("std")
                        && self.lib_sep(first - 1)
                    {
                        first -= 2;
                    }
                }
                // The matching `)`.
                let mut depth = 0usize;
                let mut j = i + 3;
                let close = loop {
                    match token(self, j) {
                        Some(Token::LeftParen | Token::LeftBracket | Token::LeftBrace) => {
                            depth += 1
                        }
                        Some(Token::RightParen | Token::RightBracket | Token::RightBrace) => {
                            depth -= 1;
                            if depth == 0 {
                                break Some(j);
                            }
                        }
                        Some(Token::EOF) | None => break None,
                        _ => {}
                    }
                    j += 1;
                };
                if let Some(close) = close {
                    if close > i + 4 {
                        let open = self.lib_span(first, i + 3);
                        edits.push(TextEdit {
                            offset: open.offset,
                            length: open.length,
                            replacement: String::new(),
                        });
                        let c = self.tokens[close].span;
                        edits.push(TextEdit {
                            offset: c.offset,
                            length: c.length,
                            replacement: String::new(),
                        });
                        for k in first..=i + 2 {
                            if matches!(self.tokens[k].token, Token::ColonColon) {
                                self.tokens[k].token = Token::Dot;
                            }
                        }
                    }
                }
            }
            i += 1;
        }
        self.error_at(
            "`std::os::unix::fs` is Rust's -- Kāra's `fs.symlink(target, link)` and \
             `fs.set_permissions(path, mode)` need no import, and a mode is the number \
             itself (`fs.set_permissions(path, 0o755)`, library/io.md § Files): delete \
             the line",
            whole,
        );
        self.fix_diffs.insert(SpanKey::from_span(&whole), edits);
        self.pos = semi + 1;
        true
    }
}
