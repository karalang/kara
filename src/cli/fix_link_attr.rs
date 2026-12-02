//! `karac fix`'s move of Rust's `#[link(name = "..")]` (example:litesql).
//!
//! A Rust binding names the C library it links on its `extern` block:
//! `#[link(name = "sqlite3")] extern "C" { .. }`. Kāra keeps where a
//! library lives out of the source, in the manifest's `[link]` table
//! (design.md § Linking foreign libraries): the block says which
//! symbols the program imports, `kara.toml` which libraries supply them.
//! No edit inside the file can say that, so in a package the move runs
//! before the passes: the attribute leaves the file and its library joins
//! `[link] libs`.

use crate::lexer::Lexer;
use crate::token::{SpannedToken, Token};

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

/// The file without its `#[link(name = "..")]` attributes on `extern`
/// blocks, and the libraries they named, in order. `None` when it has none.
pub(super) fn split_link_attributes(source: &str) -> Option<(String, Vec<String>)> {
    let toks = lex(source);
    let tok = |i: usize| toks.get(i).map(|t| &t.token);
    let mut libs = Vec::new();
    // (from, to) byte ranges to delete, in order.
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let head = tok(i) == Some(&Token::Pound)
            && matches!(tok(i + 1), Some(Token::LeftBracket))
            && is_ident(toks.get(i + 2), "link")
            && matches!(tok(i + 3), Some(Token::LeftParen));
        if !head {
            i += 1;
            continue;
        }
        // `name = "lib"`, with any `kind = ".."` / `modifiers = ".."`
        // beside it: those say how to link, which the linker line decides.
        let mut k = i + 4;
        let mut name = None;
        let mut well_formed = false;
        while let Some(Token::Identifier { name: key, .. }) = tok(k) {
            let key = key.clone();
            let Some(Token::StringLiteral(value)) = tok(k + 2) else {
                break;
            };
            if tok(k + 1) != Some(&Token::Equal) {
                break;
            }
            if key == "name" {
                name = Some(value.clone());
            }
            k += 3;
            match tok(k) {
                Some(Token::Comma) => k += 1,
                Some(Token::RightParen) => {
                    well_formed = tok(k + 1) == Some(&Token::RightBracket);
                    break;
                }
                _ => break,
            }
        }
        let close = k + 1;
        // The item the attribute is on: past any other attribute, `extern`
        // or `unsafe extern`.
        let mut at = close + 1;
        while tok(at) == Some(&Token::Pound) {
            let mut depth = 0usize;
            let mut j = at + 1;
            while let Some(t) = tok(j) {
                match t {
                    Token::LeftBracket => depth += 1,
                    Token::RightBracket => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Token::EOF => break,
                    _ => {}
                }
                j += 1;
            }
            at = j + 1;
        }
        if tok(at) == Some(&Token::Unsafe) {
            at += 1;
        }
        let on_extern = tok(at) == Some(&Token::Extern);
        match (well_formed && on_extern, name) {
            (true, Some(lib)) => {
                let from = toks[i].span.offset;
                let shut = toks[close].span;
                let mut to = shut.offset + shut.length;
                // The whole line when the attribute is alone on it.
                let line_from = source[..from].rfind('\n').map_or(0, |p| p + 1);
                let rest = &source[to..];
                let eol = rest.find('\n').map_or(rest.len(), |p| p + 1);
                if source[line_from..from].trim().is_empty() && rest[..eol].trim().is_empty() {
                    cuts.push((line_from, to + eol));
                } else {
                    while source[to..].starts_with(' ') {
                        to += 1;
                    }
                    cuts.push((from, to));
                }
                if !libs.contains(&lib) {
                    libs.push(lib);
                }
                i = close + 1;
            }
            _ => i += 1,
        }
    }
    if libs.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for (from, to) in cuts {
        out.push_str(&source[last..from]);
        last = to;
    }
    out.push_str(&source[last..]);
    Some((out, libs))
}

/// The manifest with `libs` in its `[link] libs`, or `None` when they all
/// are already, or when its `[link]` table is written in a shape this edit
/// does not read (an inline table, or `libs` over several lines).
pub(super) fn add_link_libs(manifest: &str, libs: &[String]) -> Option<String> {
    let quoted = |l: &str| format!("\"{}\"", l.replace('\\', "\\\\").replace('"', "\\\""));
    let lines: Vec<&str> = manifest.lines().collect();
    let table = lines.iter().position(|l| l.trim() == "[link]");
    let Some(table) = table else {
        let list: Vec<String> = libs.iter().map(|l| quoted(l)).collect();
        let mut out = manifest.trim_end().to_string();
        out.push_str(&format!("\n\n[link]\nlibs = [{}]\n", list.join(", ")));
        return Some(out);
    };
    let end = lines[table + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .map_or(lines.len(), |p| table + 1 + p);
    let libs_line = (table + 1..end).find(|&n| {
        let t = lines[n].trim_start();
        t.starts_with("libs") && t["libs".len()..].trim_start().starts_with('=')
    });
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    match libs_line {
        Some(n) => {
            let line = lines[n];
            let open = line.find('[')?;
            let close = line.rfind(']')?;
            let inner = line[open + 1..close].trim();
            let have: Vec<String> = inner
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let new: Vec<&String> = libs.iter().filter(|l| !have.contains(l)).collect();
            if new.is_empty() {
                return None;
            }
            let mut items: Vec<String> = if inner.is_empty() {
                Vec::new()
            } else {
                vec![inner.trim_end_matches(',').to_string()]
            };
            items.extend(new.iter().map(|l| quoted(l)));
            out[n] = format!(
                "{}[{}]{}",
                &line[..open],
                items.join(", "),
                &line[close + 1..]
            );
        }
        None => {
            let list: Vec<String> = libs.iter().map(|l| quoted(l)).collect();
            out.insert(table + 1, format!("libs = [{}]", list.join(", ")));
        }
    }
    let mut text = out.join("\n");
    if manifest.ends_with('\n') {
        text.push('\n');
    }
    Some(text)
}

/// Rust's stand-in for an opaque C type, `#[repr(C)] pub struct sqlite3 {
/// _private: [u8; 0] }`, is Kāra's opaque type declared in the `unsafe
/// extern` block (design.md § Opaque foreign types): a struct with a
/// placeholder field invents a layout the library never published. The
/// file without those structs and with `type sqlite3;` at the top of its
/// extern block (under `#[kara_name("Sqlite3")]` when the C name does not
/// follow the case rules, CN-8), and each `(C name, Kāra name)`. `None`
/// when the file has no such struct or no extern block to put it in.
pub(super) fn split_opaque_structs(source: &str) -> Option<(String, Vec<(String, String)>)> {
    let toks = lex(source);
    let tok = |i: usize| toks.get(i).map(|t| &t.token);
    // The extern block's `{`.
    let open = (0..toks.len()).find(|&i| {
        tok(i) == Some(&Token::Extern)
            && matches!(tok(i + 1), Some(Token::StringLiteral(_)))
            && tok(i + 2) == Some(&Token::LeftBrace)
    })? + 2;
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let mut names: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < open {
        // `#[repr(C)]`
        let repr = tok(i) == Some(&Token::Pound)
            && tok(i + 1) == Some(&Token::LeftBracket)
            && is_ident(toks.get(i + 2), "repr")
            && tok(i + 3) == Some(&Token::LeftParen)
            && is_ident(toks.get(i + 4), "C")
            && tok(i + 5) == Some(&Token::RightParen)
            && tok(i + 6) == Some(&Token::RightBracket);
        if !repr {
            i += 1;
            continue;
        }
        let mut k = i + 7;
        let is_pub = tok(k) == Some(&Token::Pub);
        if is_pub {
            k += 1;
        }
        // `struct NAME { _field: [u8; 0] (,)? }`
        let name = match (tok(k), tok(k + 1), tok(k + 2)) {
            (Some(Token::Struct), Some(Token::Identifier { name, .. }), Some(Token::LeftBrace)) => {
                name.clone()
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let f = k + 3;
        let placeholder = matches!(tok(f), Some(Token::Identifier { name, .. }) if name.starts_with('_'))
            && tok(f + 1) == Some(&Token::Colon)
            && tok(f + 2) == Some(&Token::LeftBracket)
            && is_ident(toks.get(f + 3), "u8")
            && tok(f + 4) == Some(&Token::Semicolon)
            && matches!(tok(f + 5), Some(Token::Integer(0, _)))
            && tok(f + 6) == Some(&Token::RightBracket);
        let mut close = f + 7;
        if tok(close) == Some(&Token::Comma) {
            close += 1;
        }
        if !placeholder || tok(close) != Some(&Token::RightBrace) {
            i += 1;
            continue;
        }
        let from = toks[i].span.offset;
        let from = source[..from].rfind('\n').map_or(0, |p| p + 1);
        let shut = toks[close].span;
        let mut to = shut.offset + shut.length;
        if source[to..].starts_with('\n') {
            to += 1;
        }
        // The blank line after it goes too.
        if source[to..].starts_with('\n') {
            to += 1;
        }
        cuts.push((from, to));
        let kara = if crate::lexer::classify_ident(&name) == crate::lexer::IdentClass::Type {
            name.clone()
        } else {
            crate::lexer::suggest_type_name(&name)
        };
        names.push((name, kara));
        i = close + 1;
    }
    if names.is_empty() {
        return None;
    }
    let indent = {
        let after = &source[toks[open].span.offset + 1..];
        let line = after.trim_start_matches(['\r', '\n']);
        let width = line.len() - line.trim_start_matches([' ', '\t']).len();
        let w = if width == 0 { 4 } else { width };
        " ".repeat(w)
    };
    let mut decls = String::new();
    for (c, kara) in &names {
        if c != kara {
            decls.push_str(&format!("\n{indent}#[kara_name(\"{kara}\")]"));
        }
        decls.push_str(&format!("\n{indent}pub type {c};"));
    }
    decls.push('\n');
    let insert_at = toks[open].span.offset + 1;
    // Uses take the Kāra name; the declarations keep the C one.
    let renames: Vec<(usize, usize, String)> = toks
        .iter()
        .filter_map(|t| match &t.token {
            Token::Identifier { name, .. } => names
                .iter()
                .find(|(c, k)| c == name && c != k)
                .map(|(_, k)| (t.span.offset, t.span.length, k.clone())),
            _ => None,
        })
        .filter(|(at, _, _)| !cuts.iter().any(|(a, b)| at >= a && at < b))
        .collect();
    let mut edits: Vec<(usize, usize, String)> = renames;
    for (a, b) in &cuts {
        edits.push((*a, b - a, String::new()));
    }
    edits.push((insert_at, 0, decls));
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = source.to_string();
    for (at, len, text) in edits {
        out.replace_range(at..at + len, &text);
    }
    Some((out, names))
}

/// `source` with each use of a C name in `names` spelled as its Kāra name.
pub(super) fn rename_opaque_uses(source: &str, names: &[(String, String)]) -> Option<String> {
    let toks = lex(source);
    let mut edits: Vec<(usize, usize, &str)> = toks
        .iter()
        .filter_map(|t| match &t.token {
            Token::Identifier { name, .. } => names
                .iter()
                .find(|(c, k)| c == name && c != k)
                .map(|(_, k)| (t.span.offset, t.span.length, k.as_str())),
            _ => None,
        })
        .collect();
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = source.to_string();
    for (at, len, text) in edits {
        out.replace_range(at..at + len, text);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_attribute_leaves_and_names_its_library() {
        let src = "// C\n#[link(name = \"sqlite3\")]\nextern \"C\" {\n    fn f();\n}\n";
        let (out, libs) = split_link_attributes(src).unwrap();
        assert_eq!(out, "// C\nextern \"C\" {\n    fn f();\n}\n");
        assert_eq!(libs, vec!["sqlite3".to_string()]);
        // `kind` beside it, and on an `unsafe extern` block.
        let src = "#[link(name = \"z\", kind = \"dylib\")]\nunsafe extern \"C\" {}\n";
        assert_eq!(split_link_attributes(src).unwrap().1, vec!["z".to_string()]);
        // Not on an extern block: left alone.
        assert!(split_link_attributes("#[link(name = \"z\")]\nfn f() {}\n").is_none());
    }

    #[test]
    fn the_library_joins_the_link_table() {
        let m = "[package]\nname = \"a\"\n";
        assert_eq!(
            add_link_libs(m, &["sqlite3".to_string()]).unwrap(),
            "[package]\nname = \"a\"\n\n[link]\nlibs = [\"sqlite3\"]\n"
        );
        let m = "[link]\nlibs = [\"m\"]\n\n[dependencies]\n";
        assert_eq!(
            add_link_libs(m, &["z".to_string(), "m".to_string()]).unwrap(),
            "[link]\nlibs = [\"m\", \"z\"]\n\n[dependencies]\n"
        );
        assert!(add_link_libs("[link]\nlibs = [\"z\"]\n", &["z".to_string()]).is_none());
    }
}
