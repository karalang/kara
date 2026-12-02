//! Rust's C type names (example:litesql): `use std::os::raw::{c_char,
//! c_int, c_void};` (or the same names from `std::ffi`) and `c_int` in a
//! foreign signature. Kāra writes a C type as the fixed-width type it is
//! (design.md § 15, review ruling 2026-12-02): C's `int` is `i32`, `char`
//! is `u8`, `void` behind a pointer is `u8`. The names leave the import
//! (the whole line when nothing else is on it), and each use becomes the
//! width. `c_long` / `c_ulong` have no one width (`i64` on LP64 Linux and
//! macOS, `i32` on Windows), so their uses are reported with no fix.

use crate::resolver::TextEdit;
use crate::token::{Span, Token};

/// The fixed-width type a Rust C type name is, `Some("")` for one with no
/// single width, `None` for a name that is not one.
pub(crate) fn c_type_width(name: &str) -> Option<&'static str> {
    Some(match name {
        "c_char" | "c_uchar" | "c_void" => "u8",
        "c_schar" => "i8",
        "c_short" => "i16",
        "c_ushort" => "u16",
        "c_int" => "i32",
        "c_uint" => "u32",
        "c_longlong" => "i64",
        "c_ulonglong" => "u64",
        "c_float" => "f32",
        "c_double" => "f64",
        "size_t" => "usize",
        "c_long" | "c_ulong" => "",
        _ => return None,
    })
}

impl super::Parser {
    /// `use std::os::raw::{c_char, c_int};` / `use std::ffi::{CStr,
    /// c_int};` (or the `import` a fix made of it), with the cursor at the
    /// keyword. The C type names are recorded, so their uses are rewritten
    /// where they are written. When every name is one: the line's
    /// diagnostic, whose fix deletes it, the statement skipped, and `true`.
    /// When only some are: a diagnostic for each run, whose fix deletes it,
    /// the names left out of the import, and `false` with nothing consumed.
    /// `false` for anything else.
    pub(crate) fn reject_rust_c_type_import(&mut self) -> bool {
        let at = self.pos;
        let token = |i: usize| self.tokens.get(i).map(|t| &t.token);
        let ident = |i: usize| match token(i) {
            Some(Token::Identifier { name, .. }) => Some(name.as_str()),
            _ => None,
        };
        let sep = |i: usize| matches!(token(i), Some(Token::ColonColon | Token::Dot));
        if ident(at + 1) != Some("std") || !sep(at + 2) {
            return false;
        }
        // The first leaf: past `std::os::raw::` or `std::ffi::`.
        let leaf_at = match ident(at + 3) {
            Some("os") if sep(at + 4) && ident(at + 5) == Some("raw") && sep(at + 6) => at + 7,
            Some("ffi") if sep(at + 4) => at + 5,
            _ => return false,
        };
        let mut leaves: Vec<usize> = Vec::new();
        let semi =
            if ident(leaf_at).is_some() && matches!(token(leaf_at + 1), Some(Token::Semicolon)) {
                leaves.push(leaf_at);
                leaf_at + 1
            } else if matches!(token(leaf_at), Some(Token::LeftBrace)) {
                let mut i = leaf_at + 1;
                loop {
                    if ident(i).is_none() {
                        return false;
                    }
                    leaves.push(i);
                    i += 1;
                    match token(i) {
                        Some(Token::Comma) if matches!(token(i + 1), Some(Token::RightBrace)) => {
                            i += 1;
                            break;
                        }
                        Some(Token::Comma) => i += 1,
                        Some(Token::RightBrace) => break,
                        _ => return false,
                    }
                }
                if !matches!(token(i + 1), Some(Token::Semicolon)) {
                    return false;
                }
                i + 1
            } else {
                return false;
            };
        let names: Vec<String> = leaves
            .iter()
            .map(|&i| ident(i).unwrap_or_default().to_string())
            .collect();
        let bad: Vec<bool> = names.iter().map(|n| c_type_width(n).is_some()).collect();
        if !bad.iter().any(|b| *b) {
            return false;
        }
        for (n, b) in names.iter().zip(&bad) {
            if *b {
                self.rust_c_type_names.insert(n.clone());
            }
        }
        const WHY: &str = "Kāra writes a C type as the fixed-width type it is (C's `int` is \
                           `i32`, `char` is `u8`, `void` behind a pointer is `u8`), with no \
                           import";
        let spans_at: Vec<Span> = leaves.iter().map(|&i| self.tokens[i].span).collect();
        if bad.iter().all(|b| *b) {
            let first = self.tokens[at].span;
            let end = self.tokens[semi].span;
            let whole = Span {
                length: end.offset + end.length - first.offset,
                ..first
            };
            self.error_at(
                &format!("Rust's C type names -- {WHY}: delete the line"),
                whole,
            );
            let length = self.rust_use_line_length(whole);
            self.fix_diffs.insert(
                crate::resolver::SpanKey::from_span(&whole),
                vec![TextEdit {
                    offset: whole.offset,
                    length,
                    replacement: String::new(),
                }],
            );
            self.pos = semi + 1;
            return true;
        }
        let mut k = 0;
        while k < leaves.len() {
            if !bad[k] {
                k += 1;
                continue;
            }
            let mut j = k;
            while j + 1 < leaves.len() && bad[j + 1] {
                j += 1;
            }
            let (from, to) = if j + 1 < leaves.len() {
                (spans_at[k].offset, spans_at[j + 1].offset)
            } else {
                let prev = spans_at[k - 1];
                let last = spans_at[j];
                (prev.offset + prev.length, last.offset + last.length)
            };
            let shown: Vec<String> = (k..=j).map(|n| format!("`{}`", names[n])).collect();
            let at_names = Span {
                length: spans_at[j].offset + spans_at[j].length - spans_at[k].offset,
                ..spans_at[k]
            };
            self.error_at(
                &format!(
                    "{} {} Rust's C type name{} -- {WHY}: delete {}",
                    shown.join(", "),
                    if k == j { "is" } else { "are" },
                    if k == j { "" } else { "s" },
                    if k == j { "it" } else { "them" }
                ),
                at_names,
            );
            self.fix_diffs.insert(
                crate::resolver::SpanKey::from_span(&at_names),
                vec![TextEdit {
                    offset: from,
                    length: to - from,
                    replacement: String::new(),
                }],
            );
            self.rust_only_import_leaves
                .extend(spans_at[k..=j].iter().map(|s| s.offset));
            k = j + 1;
        }
        false
    }

    /// A type path that is one of the C type names the file imported from
    /// Rust's `std::os::raw` / `std::ffi`: the diagnostic, the fix to its
    /// width, and the width, which the type then reads as. `c_long` keeps
    /// its name, with no fix.
    pub(crate) fn rust_c_type_use(&mut self, name: &str, span: Span) -> Option<String> {
        if !self.rust_c_type_names.contains(name) {
            return None;
        }
        let width = c_type_width(name)?;
        if width.is_empty() {
            self.error_at(
                &format!(
                    "`{name}` is Rust's C `long`, which has no one width: it is `{}` on LP64 \
                     (Linux, macOS) and `{}` on Windows; write the width the target has",
                    if name == "c_long" { "i64" } else { "u64" },
                    if name == "c_long" { "i32" } else { "u32" },
                ),
                span,
            );
            return None;
        }
        self.error_at(
            &format!("`{name}` is Rust's name for a C type; Kāra writes it as `{width}`"),
            span,
        );
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(&span),
            TextEdit {
                offset: span.offset,
                length: span.length,
                replacement: width.to_string(),
            },
        );
        Some(width.to_string())
    }
}
