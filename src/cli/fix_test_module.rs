//! `karac fix`'s move of Rust's inline test module (B-2026-11-27-92).
//!
//! A Rust file keeps its unit tests in `#[cfg(test)] mod tests { use
//! super::*; #[test] fn name() { .. } }`. Kāra keeps them in the file's
//! `_test.kara` sibling, which is the same module and sees its private
//! items, as `test "name" { .. }` blocks (design.md § 14). No edit inside
//! one file can say that, so the move runs before the passes: the module
//! leaves the file, its `use super::..` lines go (the sibling is the same
//! module), each `#[test] fn name()` becomes `test "name"`, and the body
//! lands dedented in the sibling, where the passes then fix it like any
//! other file.

use crate::lexer::Lexer;
use crate::token::{SpannedToken, Token};

/// The file without its test module, and the module's body as Kāra test
/// text.
pub(super) struct TestModuleMove {
    pub source: String,
    pub tests: String,
}

fn lex(source: &str) -> Vec<SpannedToken> {
    let mut lexer = Lexer::new(source);
    let mut out = Vec::new();
    loop {
        let t = lexer.next_token();
        let end = t.token == Token::EOF;
        out.push(t);
        if end {
            return out;
        }
    }
}

fn is_ident(t: Option<&SpannedToken>, want: &str) -> bool {
    matches!(t.map(|t| &t.token), Some(Token::Identifier { name, .. }) if name == want)
}

/// The index of the token that closes the group opened at `open`.
fn matching(toks: &[SpannedToken], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth += 1,
            Token::RightParen | Token::RightBracket | Token::RightBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            Token::EOF => return None,
            _ => {}
        }
    }
    None
}

/// Where the line holding `offset` starts, when only whitespace is before
/// `offset` on it.
fn line_start(source: &str, offset: usize) -> Option<usize> {
    let start = source[..offset].rfind('\n').map_or(0, |p| p + 1);
    source[start..offset]
        .chars()
        .all(|c| c == ' ' || c == '\t')
        .then_some(start)
}

/// Past the end of the line holding `offset`, newline included, when only
/// whitespace follows it there.
fn line_end(source: &str, offset: usize) -> Option<usize> {
    let rest = &source[offset..];
    let end = rest.find('\n').map_or(rest.len(), |p| p + 1);
    rest[..end]
        .trim_end_matches('\n')
        .chars()
        .all(|c| c == ' ' || c == '\t' || c == '\r')
        .then_some(offset + end)
}

/// The file's top-level `#[cfg(test)] mod NAME { .. }`, moved out.
pub(super) fn split_rust_test_module(source: &str) -> Option<TestModuleMove> {
    let toks = lex(source);
    let tok = |i: usize| toks.get(i).map(|t| &t.token);
    let mut depth = 0usize;
    let mut found = None;
    for i in 0..toks.len() {
        match tok(i) {
            Some(Token::LeftBrace | Token::LeftParen | Token::LeftBracket) => depth += 1,
            Some(Token::RightBrace | Token::RightParen | Token::RightBracket) => {
                depth = depth.saturating_sub(1)
            }
            _ => {}
        }
        if depth != 0 || tok(i) != Some(&Token::Pound) {
            continue;
        }
        let head = matches!(tok(i + 1), Some(Token::LeftBracket))
            && is_ident(toks.get(i + 2), "cfg")
            && matches!(tok(i + 3), Some(Token::LeftParen))
            && is_ident(toks.get(i + 4), "test")
            && matches!(tok(i + 5), Some(Token::RightParen))
            && matches!(tok(i + 6), Some(Token::RightBracket));
        if !head {
            continue;
        }
        let mut m = i + 7;
        if matches!(tok(m), Some(Token::Pub)) {
            m += 1;
        }
        if is_ident(toks.get(m), "mod")
            && matches!(tok(m + 1), Some(Token::Identifier { .. }))
            && matches!(tok(m + 2), Some(Token::LeftBrace))
        {
            found = Some((i, m + 2));
            break;
        }
    }
    let (pound, open) = found?;
    let close = matching(&toks, open)?;
    let from = line_start(source, toks[pound].span.offset)?;
    let shut = toks[close].span;
    let to = line_end(source, shut.offset + shut.length)?;
    let body_from = toks[open].span.offset + 1;
    let body_to = shut.offset;

    // The edits inside the body, as (offset, length, replacement) over the
    // whole source, in order.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut i = open + 1;
    while i < close {
        // `use super::..;` (or the `import super. ..;` a fix made of it):
        // the sibling is the same module.
        let use_super = (is_ident(toks.get(i), "use") || tok(i) == Some(&Token::Import))
            && is_ident(toks.get(i + 1), "super");
        if use_super {
            if let Some(semi) = (i..close).find(|&k| tok(k) == Some(&Token::Semicolon)) {
                let s = toks[i].span.offset;
                let e = toks[semi].span.offset + 1;
                match (line_start(source, s), line_end(source, e)) {
                    (Some(a), Some(b)) => edits.push((a, b - a, String::new())),
                    _ => edits.push((s, e - s, String::new())),
                }
                i = semi + 1;
                continue;
            }
        }
        // `#[test] fn name() {` is `test "name" {`.
        let test_fn = tok(i) == Some(&Token::Pound)
            && matches!(tok(i + 1), Some(Token::LeftBracket))
            && is_ident(toks.get(i + 2), "test")
            && matches!(tok(i + 3), Some(Token::RightBracket))
            && matches!(tok(i + 4), Some(Token::Fn))
            && matches!(tok(i + 6), Some(Token::LeftParen))
            && matches!(tok(i + 7), Some(Token::RightParen))
            && matches!(tok(i + 8), Some(Token::LeftBrace));
        if test_fn {
            if let Some(Token::Identifier { name, .. }) = tok(i + 5) {
                let s = toks[i].span.offset;
                let e = toks[i + 8].span.offset;
                edits.push((s, e - s, format!("test \"{}\" ", name.replace('_', " "))));
                i += 9;
                continue;
            }
        }
        i += 1;
    }
    let mut body = String::new();
    let mut at = body_from;
    for (offset, length, replacement) in &edits {
        body.push_str(&source[at..*offset]);
        body.push_str(replacement);
        at = offset + length;
    }
    body.push_str(&source[at..body_to]);

    // Dedent by the body's least indent, and drop the blank lines at its
    // ends.
    let lines: Vec<&str> = body.lines().collect();
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                &l[indent..]
            }
        })
        .collect();
    let first = lines.iter().position(|l| !l.is_empty())?;
    let last = lines.iter().rposition(|l| !l.is_empty())?;
    let mut tests = lines[first..=last].join("\n");
    tests.push('\n');

    let mut rest = String::new();
    rest.push_str(source[..from].trim_end());
    let after = source[to..].trim_start_matches('\n');
    if after.trim().is_empty() {
        rest.push('\n');
    } else {
        rest.push_str("\n\n");
        rest.push_str(after);
    }
    Some(TestModuleMove {
        source: rest,
        tests,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_a_rust_test_module_out() {
        let src = "fn add(a: i64, b: i64) -> i64 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn adds_two() {\n        assert_eq!(add(1, 2), 3);\n    }\n\n    fn helper() -> i64 {\n        4\n    }\n}\n";
        let m = split_rust_test_module(src).unwrap();
        assert_eq!(m.source, "fn add(a: i64, b: i64) -> i64 {\n    a + b\n}\n");
        assert_eq!(
            m.tests,
            "test \"adds two\" {\n    assert_eq!(add(1, 2), 3);\n}\n\nfn helper() -> i64 {\n    4\n}\n"
        );
    }

    #[test]
    fn leaves_a_file_without_one() {
        assert!(split_rust_test_module("fn main() {}\n").is_none());
        assert!(split_rust_test_module("#[cfg(test)]\nfn only_in_tests() {}\n").is_none());
    }
}
