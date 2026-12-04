//! Project mode on v2 (B-2026-10-22-14): a package with several modules is
//! built to MIR as ONE source text, each module's file copied in whole and
//! in dependency order, with the imports between the package's own modules
//! blanked out and the `std` imports gathered, once each, into a header.
//!
//! Whole files rather than printed items, because the copy is exact: a line
//! of the combined text is a line of one file, so a location the program
//! reports (a fault, a `dbg`, a diagnostic) maps back to the file and line
//! the author wrote. Blanking replaces each character with spaces of the
//! same byte length and keeps every newline, so columns and byte offsets
//! inside a file survive too.
//!
//! Names the flat scope cannot hold as written are rewritten in the copy
//! (B-2026-10-23-14): an import that renames (`open as make`) has the
//! file's uses of `make` read `open`; an import of a module as a whole
//! (`import db.connection;`) has its qualified uses (`connection.open`) lose
//! the qualifier; and two modules declaring the same top-level name have
//! the one that gives it up, and its importers, use the name
//! `module_rename::plan` mints, as does a member a module binding reaches
//! (`conn.open`) when the file has something else named `open`. A rewrite pads with spaces when the new name
//! is shorter, so only a longer name moves the columns after it on its line.
//! A module-level inner attribute (`#![..]`) in any file but the first is
//! refused by name.

use super::*;
use crate::ast::{ImportDecl, Item};
use crate::module::ProgramTree;
use std::collections::HashMap;

/// A stretch of a module's copy in the combined source that reads as the
/// module does: (start in the copy, start in the file, length).
type Run = (usize, usize, usize);

/// The combined source of a package, and where each of its lines came from.
pub(super) struct Amalgam {
    pub text: String,
    /// `(first combined line, file, that file's line)`, ascending by the
    /// first field; a line maps through the last entry at or before it.
    pub lines: Vec<(usize, String, usize)>,
    /// `(first combined byte, byte length, file)` for each copied file.
    bytes: Vec<(usize, usize, String)>,
    /// Each file's own text, by the name reports show it: a snippet line
    /// quotes the file, not the combined text a rename rewrote.
    originals: HashMap<String, String>,
    /// `(name in the combined text, module-path name)` for every declaration
    /// that took another name in it (`P__a` is `a.P`, B-2026-11-04-24),
    /// longest first so that no name is replaced inside a longer one.
    names: Vec<(String, String)>,
    /// The package's module-aware check refused it by a type or late-phase
    /// rule: the v2 check of this source reports the refusal if it makes it
    /// too, and this is reported if it does not.
    pub refusal: Option<super::build_cmds::PackageCheck>,
    /// The package check's warnings that only the module boundaries carry
    /// ([`super::build_cmds::boundary_warnings`]), which the v2 check of this
    /// source cannot make.
    pub boundary_warnings: Vec<super::build_cmds::ModuleTypeErrors>,
    /// The dependency traits each copied file does not import, by its byte
    /// range in `text` (`crate::trait_scope`, B-2026-11-16-180).
    pub hidden: crate::trait_scope::HiddenTraits,
    /// Each dependency file's byte range in `text`, with its package's
    /// `public_effects` (`super::public_effects`).
    pub package_effects: Vec<crate::manifest::PackageEffects>,
    /// The root package's first import of each dependency whose public
    /// effects are inferred, placed in `text`.
    pub inferred_imports: Vec<crate::manifest::InferredImport>,
    /// `(start, end, dotted module path)` of each copied file of a module
    /// other than a package's root.
    module_ranges: Vec<(usize, usize, String)>,
    /// Each copied file's stretches of text the copy left as they were, as
    /// `(start in the copy, start in the file, length)`, ascending: a rename
    /// that takes more room than the name shifts every offset after it
    /// (B-2026-11-27-93).
    runs: HashMap<String, Vec<Run>>,
}

impl Amalgam {
    /// The package's files, as reports name them, in the combined order.
    pub fn files(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (_, _, file) in &self.bytes {
            if !out.contains(file) {
                out.push(file.clone());
            }
        }
        out
    }

    /// The file and line a line of the combined text came from.
    pub fn locate(&self, line: usize) -> Option<(&str, usize)> {
        let i = self.lines.partition_point(|(first, _, _)| *first <= line);
        let (first, file, file_line) = self.lines.get(i.checked_sub(1)?)?;
        Some((file, file_line + (line - first)))
    }

    /// The file and offset in it of a byte of the combined text, when that
    /// byte was copied from a file (not the import header).
    pub fn locate_offset(&self, offset: usize) -> Option<(&str, usize)> {
        self.bytes
            .iter()
            .find(|(first, len, _)| (*first..first + len).contains(&offset))
            .map(|(first, _, file)| (file.as_str(), offset - first))
    }

    /// The file and offset in it of the `length` bytes of the combined
    /// text at `offset`, when they were copied from a file unchanged, so
    /// that the same edit can be made to the file itself.
    pub fn locate_original(&self, offset: usize, length: usize) -> Option<(&str, usize)> {
        // Where one copy ends the next begins: an offset there is the start
        // of the later file (an import inserted at a test file's top) before
        // it is the end of the earlier one.
        let starts_here = self.bytes.iter().filter(|(first, _, _)| *first == offset);
        let inside = self
            .bytes
            .iter()
            .filter(|(first, len, _)| *first != offset && (*first..=first + len).contains(&offset));
        starts_here.chain(inside).find_map(|(first, _, file)| {
            let at = offset - first;
            let (copy, orig, _) = self.runs.get(file)?.iter().find(|(copy, _, len)| {
                (*copy..=copy + len).contains(&at) && at + length <= copy + len
            })?;
            Some((file.as_str(), orig + (at - copy)))
        })
    }

    /// Give `config`, the root package's, what holds each dependency's
    /// public functions to its own package's `public_effects`.
    pub fn package_effects_into(&self, config: &mut crate::manifest::ProfileConfig) {
        config.package_effects = self.package_effects.clone();
        config.inferred_imports = self.inferred_imports.clone();
        config.shown_names = self.names.clone();
        config.module_ranges = self.module_ranges.clone();
        config.import_points = self
            .bytes
            .iter()
            .map(|(first, len, file)| {
                // The copy blanks the file's imports in place, so an offset
                // in the file's import lines is the same offset in its copy.
                let (at, has) = self
                    .originals
                    .get(file)
                    .map_or((0, false), |own| crate::library_imports::import_point(own));
                crate::library_imports::FileCopy {
                    start: *first,
                    end: first + len,
                    insert_at: first + at.min(*len),
                    has_imports: has,
                }
            })
            .collect();
    }

    /// Hand the line map to the MIR interpreter and to codegen, which report
    /// a fault's or a `dbg`'s place through it.
    pub fn install(&self) {
        crate::mir::interp::set_source_map(self.lines.clone());
    }

    /// Rewrite one rendered text diagnostic: its `name:line:col` header and
    /// its snippet's line gutter name the file and line it came from.
    pub fn remap_text(&self, name: &str, block: &str) -> String {
        let mut out = String::with_capacity(block.len());
        // A snippet line: `<n> | text`, or `<pad> | carets`; the bare rows
        // before the first numbered one take its width too.
        let numbered = |line: &str| {
            let trimmed = line.trim_start();
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            (digits > 0 && trimmed[digits..].starts_with(" |"))
                .then(|| trimmed[..digits].parse::<usize>().ok())
                .flatten()
                .and_then(|n| Some((digits, self.locate(n)?.1)))
        };
        let mut gutter: Option<(usize, usize)> = block
            .split_inclusive('\n')
            .skip(1)
            .find_map(numbered)
            .map(|(digits, l)| (digits, l.to_string().len()));
        let mut file = None;
        // The last snippet line quoted from its file where the combined text
        // differs (a rename), as `(combined, file's)` characters: the caret
        // rows under it move with the text.
        let mut quoted: Option<(Vec<char>, Vec<char>)> = None;
        for (i, line) in block.split_inclusive('\n').enumerate() {
            if i == 0 {
                let header = self.remap_header(name, line);
                file = self.header_file(name, line).map(str::to_string);
                out.push_str(&self.remap_message_lines(file.as_deref(), &header));
                continue;
            }
            if let Some((digits, l)) = numbered(line) {
                let trimmed = line.trim_start();
                let indent = &line[..line.len() - trimmed.len()];
                gutter = Some((digits, l.to_string().len()));
                out.push_str(indent);
                out.push_str(&l.to_string());
                let rest = &trimmed[digits..];
                quoted = None;
                match self.quote_line(trimmed[..digits].parse().ok(), rest) {
                    Some((combined, own)) => {
                        out.push_str(" | ");
                        out.push_str(&own.iter().collect::<String>());
                        if rest.ends_with('\n') {
                            out.push('\n');
                        }
                        quoted = Some((combined, own));
                    }
                    None => out.push_str(rest),
                }
                continue;
            }
            let line = &match &quoted {
                Some((combined, own)) => move_carets(line, combined, own),
                None => line.to_string(),
            };
            // A `help:` / `note:` line can name a place too.
            if !line.trim_start().starts_with('|') {
                out.push_str(&self.remap_message_lines(file.as_deref(), line));
                continue;
            }
            match gutter {
                // Re-pad the bare gutter rows to the new number's width.
                Some((old, new)) if line.starts_with(&" ".repeat(old + 1)) && old != new => {
                    out.push_str(&" ".repeat(new));
                    out.push_str(&line[old..]);
                }
                _ => out.push_str(line),
            }
        }
        out
    }

    /// A snippet line's text (`rest` is ` | text`) as its file has it, with
    /// the combined line's characters, when the two differ: a rename wrote
    /// `P__b` where the file says `BP`.
    fn quote_line(
        &self,
        combined_line: Option<usize>,
        rest: &str,
    ) -> Option<(Vec<char>, Vec<char>)> {
        let shown = rest.strip_prefix(" | ")?.trim_end_matches('\n');
        let (file, l) = self.locate(combined_line?)?;
        let own = self.originals.get(file)?.lines().nth(l.checked_sub(1)?)?;
        (own != shown).then(|| (shown.chars().collect(), own.chars().collect()))
    }

    /// `text` with each name a rename minted written as the module-path name
    /// it stands for (`P__a` -> `a.P`), whole words only.
    fn demangle(&self, text: &str) -> String {
        if self.names.is_empty() {
            return text.to_string();
        }
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        'scan: while at < text.len() {
            let rest = &text[at..];
            let starts_word = !text[..at].ends_with(word);
            if starts_word {
                for (fresh, shown) in &self.names {
                    if rest.starts_with(fresh.as_str()) && !rest[fresh.len()..].starts_with(word) {
                        out.push_str(shown);
                        at += fresh.len();
                        continue 'scan;
                    }
                }
            }
            let c = rest.chars().next().unwrap_or_default();
            out.push(c);
            at += c.len_utf8();
        }
        out
    }

    /// The file a rendered diagnostic's `name:L:C` header places it in.
    pub(super) fn header_file(&self, name: &str, line: &str) -> Option<&str> {
        let rest = &line[line.find(&format!("{name}:"))? + name.len() + 1..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        Some(self.locate(rest[..digits].parse().ok()?)?.0)
    }

    /// Each `line L` (or `line L:C`) a message names, a line of the
    /// combined text, as the line of the file it came from: `line l` in
    /// `file` itself, `file:l` in another (`moved at line 10:17` is
    /// main.kara's line 4, B-2026-10-25-35).
    fn remap_message_lines(&self, file: Option<&str>, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find("line ") {
            let after = &rest[at + 5..];
            let digits = after.chars().take_while(char::is_ascii_digit).count();
            let word_start = at == 0 || !rest[..at].ends_with(|c: char| c.is_alphanumeric());
            let place = after[..digits]
                .parse()
                .ok()
                .filter(|_| digits > 0 && word_start)
                .and_then(|n: usize| self.locate(n));
            out.push_str(&rest[..at]);
            match place {
                Some((f, l)) if Some(f) == file => out.push_str(&format!("line {l}")),
                Some((f, l)) if f != "<generated>" => out.push_str(&format!("{f}:{l}")),
                _ => out.push_str(&rest[at..at + 5 + digits]),
            }
            rest = &after[digits..];
        }
        out.push_str(rest);
        self.demangle(&out)
    }

    /// `… name:L:C: …` → `… file:l:C: …`, for the first such place.
    fn remap_header(&self, name: &str, line: &str) -> String {
        let needle = format!("{name}:");
        let Some(at) = line.find(&needle) else {
            return line.to_string();
        };
        let rest = &line[at + needle.len()..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let Some((file, l)) = rest[..digits]
            .parse()
            .ok()
            .and_then(|n: usize| self.locate(n))
        else {
            return line.to_string();
        };
        // `:C` names a column of the combined line; the file's line may be
        // shorter or longer before it where a rename differs.
        let after = &rest[digits..];
        let col_digits = after
            .strip_prefix(':')
            .map_or(0, |c| c.chars().take_while(char::is_ascii_digit).count());
        if col_digits > 0 {
            let combined_line = rest[..digits].parse().unwrap_or(0);
            if let Ok(col) = after[1..1 + col_digits].parse::<usize>() {
                let col = self.own_column(combined_line, col);
                return format!(
                    "{}{file}:{l}:{col}{}",
                    &line[..at],
                    &after[1 + col_digits..]
                );
            }
        }
        format!("{}{file}:{l}{}", &line[..at], after)
    }

    /// Column `col` (1-based) of combined line `line`, as a column of the
    /// file's own line.
    fn own_column(&self, line: usize, col: usize) -> usize {
        let Some((file, l)) = self.locate(line) else {
            return col;
        };
        let combined = self.text.lines().nth(line.saturating_sub(1));
        let own = self
            .originals
            .get(file)
            .and_then(|t| t.lines().nth(l.checked_sub(1)?));
        match (combined, own) {
            // A statement blanked in place (an import): the columns hold.
            (Some(c), Some(_)) if c.chars().all(char::is_whitespace) => col,
            (Some(c), Some(o)) if c != o && col > 0 => {
                let c: Vec<char> = c.chars().collect();
                let o: Vec<char> = o.chars().collect();
                word_map(&c, &o).0[(col - 1).min(c.len())] + 1
            }
            _ => col,
        }
    }

    /// Rewrite a JSON value's locations in place: an object whose `file` is
    /// `name` takes the file and line its `line` came from, and every
    /// `offset` names a byte of that file.
    pub fn remap_json(&self, name: &str, v: &mut serde_json::Value) {
        self.remap_json_in(name, None, v);
    }

    /// [`Self::remap_json`] under the diagnostic whose file is `file`: a
    /// message names its places by that file's lines, and an edit
    /// (`offset`) in another module carries that module's `file`.
    fn remap_json_in(&self, name: &str, file: Option<&str>, v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                if map.get("file").and_then(|f| f.as_str()) == Some(name) {
                    if let Some((file, l)) = map
                        .get("line")
                        .and_then(|l| l.as_u64())
                        .and_then(|l| self.locate(l as usize))
                    {
                        let file = file.to_string();
                        if let (Some(line), Some(col)) = (
                            map.get("line").and_then(|l| l.as_u64()),
                            map.get("column").and_then(|c| c.as_u64()),
                        ) {
                            let col = self.own_column(line as usize, col as usize);
                            map.insert("column".into(), col.into());
                        }
                        map.insert("file".into(), file.into());
                        map.insert("line".into(), l.into());
                    }
                }
                let here = map
                    .get("file")
                    .and_then(|f| f.as_str())
                    .map(str::to_string)
                    .or_else(|| file.map(str::to_string));
                for key in ["message", "description"] {
                    if let Some(m) = map.get(key).and_then(|m| m.as_str()) {
                        let m = self.remap_message_lines(here.as_deref(), m);
                        map.insert(key.into(), m.into());
                    }
                }
                for key in ["expected", "got"] {
                    if let Some(t) = map.get(key).and_then(|t| t.as_str()) {
                        let t = self.demangle(t);
                        map.insert(key.into(), t.into());
                    }
                }
                if let Some(off) = map.get("offset").and_then(|o| o.as_u64()) {
                    if let Some((f, o)) = self.locate_offset(off as usize) {
                        if !map.contains_key("file") && here.as_deref() != Some(f) {
                            map.insert("file".into(), f.into());
                        }
                        map.insert("offset".into(), o.into());
                    }
                }
                for (_, child) in map.iter_mut() {
                    self.remap_json_in(name, here.as_deref(), child);
                }
                // A fix's hint diff was taken from the combined text, where a
                // module qualifier is blanked; its edits now name bytes of the
                // file itself, so the diff is taken again from that file.
                if map.contains_key("severity") {
                    self.rehint(map);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.remap_json_in(name, file, item);
                }
            }
            _ => {}
        }
    }

    /// Re-derive a remapped diagnostic's hint diffs from its own file.
    fn rehint(&self, map: &mut serde_json::Map<String, serde_json::Value>) {
        let Some(own) = map
            .get("file")
            .and_then(|f| f.as_str())
            .and_then(|f| self.originals.get(f))
        else {
            return;
        };
        let Some(hints) = map.get_mut("hints").and_then(|h| h.as_array_mut()) else {
            return;
        };
        let mut had = false;
        for h in hints.iter_mut() {
            if let Some(h) = h.as_object_mut() {
                had |= h.remove("diff").is_some();
            }
        }
        if had {
            super::diag_json::add_hint_diffs(map, own, "");
        }
    }

    /// One rendered JSON diagnostic, remapped; the text unchanged when it
    /// does not parse.
    pub fn remap_json_text(&self, name: &str, text: &str) -> String {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(mut v) => {
                self.remap_json(name, &mut v);
                v.to_string()
            }
            Err(_) => text.to_string(),
        }
    }
}

/// A MIR build error's places named by file, when the program is a
/// package's combined source; unchanged otherwise. A place is an `L:C`
/// after a space or at the start, followed by `:`, `)`, a space or the
/// end: `12:5 in `f``, `borrow check f: 12:5: ..`, `(borrow at bb5[1] at
/// 12:18)` (B-2026-10-30-8).
pub(super) fn remap_build_error(e: &str) -> String {
    if !crate::mir::interp::has_source_map() {
        return e.to_string();
    }
    remap_places(e, crate::mir::interp::source_at)
}

fn remap_places(e: &str, at: impl Fn(usize) -> (&'static str, usize)) -> String {
    let b = e.as_bytes();
    let digits = |i: usize| b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut out = String::with_capacity(e.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        let starts = (i == 0 || b[i - 1] == b' ') && b[i].is_ascii_digit();
        let l = if starts { digits(i) } else { 0 };
        let c = if l > 0 && b.get(i + l) == Some(&b':') {
            digits(i + l + 1)
        } else {
            0
        };
        let end = i + l + 1 + c;
        if c == 0 || !matches!(b.get(end), None | Some(b':' | b')' | b' ')) {
            i += 1;
            continue;
        }
        let (line, col) = (&e[i..i + l], &e[i + l + 1..end]);
        let Ok(line) = line.parse::<usize>() else {
            i = end;
            continue;
        };
        let (file, fl) = at(line);
        out.push_str(&e[copied..i]);
        out.push_str(&format!("{file}:{fl}:{col}"));
        (i, copied) = (end, end);
    }
    out.push_str(&e[copied..]);
    out
}

/// One change to a file's text before it is copied: `start..end` becomes
/// `text`. Edits never overlap.
pub(super) struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

/// `start..end` of `src` as spaces, keeping its newlines and byte length.
pub(super) fn blank(src: &str, start: usize, end: usize) -> Edit {
    let text = src[start..end]
        .chars()
        .map(|c| {
            if c == '\n' {
                "\n".to_string()
            } else {
                " ".repeat(c.len_utf8())
            }
        })
        .collect();
    Edit { start, end, text }
}

/// A module file as project mode reads it.
pub(super) struct SourceFile<'a> {
    pub module: &'a crate::module::Module,
    pub path: &'a std::path::Path,
    pub text: String,
    pub items: Vec<Item>,
}

/// The package's files in dependency order (synthetic modules skipped), each
/// re-parsed so its spans are offsets into its own text. `with_tests` adds
/// each module's `_test.kara` companion after its production file.
pub(super) fn source_files(
    tree: &ProgramTree,
    with_tests: bool,
) -> Result<Vec<SourceFile<'_>>, String> {
    source_files_with_buffer(tree, with_tests, None)
}

/// [`source_files`] with one file's text taken from an editor buffer rather
/// than the disk (B-2026-11-25-53).
pub(super) fn source_files_with_buffer<'t>(
    tree: &'t ProgramTree,
    with_tests: bool,
    buffer: Option<(&std::path::Path, &str)>,
) -> Result<Vec<SourceFile<'t>>, String> {
    let is_buffer = |p: &std::path::Path| {
        buffer.is_some_and(
            |(b, _)| match (std::fs::canonicalize(p), std::fs::canonicalize(b)) {
                (Ok(x), Ok(y)) => x == y,
                _ => p == b,
            },
        )
    };
    let mut out = Vec::new();
    for id in crate::module::emission_order(tree) {
        let m = &tree.modules[id];
        if m.is_synthetic {
            continue;
        }
        let mut paths = vec![m.file.as_path()];
        if with_tests {
            // A test file with no production sibling is the module's own
            // file as well as its companion.
            if let Some(t) = m.test_file.as_ref().filter(|t| **t != m.file) {
                paths.push(t.as_path());
            }
        }
        for path in paths {
            let text = match buffer {
                Some((_, text)) if is_buffer(path) => text.to_string(),
                _ => std::fs::read_to_string(path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?,
            };
            let mut parsed = crate::parse(&text);
            // A dependency's imports name its own dependencies as its
            // source writes them; the tree registers them by import name.
            for item in &mut parsed.program.items {
                if let Item::Import(imp) = item {
                    tree.rename_dependency_import(m, &mut imp.path);
                }
            }
            if let Some(e) = parsed.errors.first() {
                return Err(format!(
                    "{}:{}:{}: {}",
                    path.display(),
                    e.span.line,
                    e.span.column,
                    e.message
                ));
            }
            if !parsed.program.inner_attrs.is_empty() && !out.is_empty() {
                return Err(format!(
                    "{} has a module-level inner attribute (`#![..]`), which a \
                     package takes only in its first file",
                    path.display()
                ));
            }
            out.push(SourceFile {
                module: m,
                path,
                text,
                items: parsed.program.items,
            });
        }
    }
    Ok(out)
}

/// A snippet's caret row (`<pad> | <spaces>^^^<label>`) under a line shown
/// as `own` where the combined text had `combined`: the columns move with
/// the text. The two differ only in names (a rename writes `P__b` where the
/// file says `BP`), so a word that differs maps onto the word in its place.
fn move_carets(row: &str, combined: &[char], own: &[char]) -> String {
    let Some(bar) = row.find("| ").filter(|_| row.trim_start().starts_with('|')) else {
        return row.to_string();
    };
    let body = &row[bar + 2..];
    let lead = body.chars().take_while(|c| *c == ' ').count();
    let marks = body[lead..].chars().take_while(|c| *c == '^').count();
    // A statement blanked in place (an import) keeps its columns.
    if marks == 0 || combined.iter().all(|c| c.is_whitespace()) {
        return row.to_string();
    }
    let (starts, ends) = word_map(combined, own);
    let at = |v: &Vec<usize>, k: usize| v[k.min(combined.len())];
    let from = at(&starts, lead);
    let to = at(&ends, lead + marks).max(from + 1);
    let label = &body[lead + marks..];
    format!(
        "{}| {}{}{label}",
        &row[..bar],
        " ".repeat(from),
        "^".repeat(to - from)
    )
}

/// Where each column of `combined` begins and ends in `own`, two texts that
/// differ only in names: a word that differs maps onto the word in its place.
fn word_map(combined: &[char], own: &[char]) -> (Vec<usize>, Vec<usize>) {
    let word = |c: &char| c.is_alphanumeric() || *c == '_';
    let mut starts = vec![own.len(); combined.len() + 1];
    let mut ends = vec![own.len(); combined.len() + 1];
    let (mut i, mut j) = (0, 0);
    ends[0] = 0;
    while i < combined.len() && j < own.len() {
        if combined[i] == own[j] {
            starts[i] = j;
            ends[i + 1] = j + 1;
            i += 1;
            j += 1;
            continue;
        }
        // Spaces the file does not have: a blanked qualifier (`util.` in
        // `util.old()`, the same bytes as spaces) or the padding after a
        // shorter rename. Whichever lines the text after the run up with the
        // file decides; read as a word, the run moved every column after it
        // (B-2026-11-05-24).
        if combined[i] == ' ' && !own[j].is_whitespace() {
            let k = combined[i..].iter().take_while(|c| **c == ' ').count();
            // The file's characters the run blanked, byte for byte.
            let mut bytes = 0;
            let mut m = 0;
            while bytes < k && j + m < own.len() && !own[j + m].is_whitespace() {
                bytes += own[j + m].len_utf8();
                m += 1;
            }
            let agree = |a: usize, b: usize| {
                combined[a.min(combined.len())..]
                    .iter()
                    .zip(&own[b.min(own.len())..])
                    .take_while(|(x, y)| x == y)
                    .count()
            };
            let blanked = bytes == k && agree(i + k, j + m) >= agree(i + k, j);
            for n in 0..k {
                if blanked {
                    // Each blanked character's spaces map onto it.
                    let mut b = 0;
                    let mut c = 0;
                    while c < m && b + own[j + c].len_utf8() <= n {
                        b += own[j + c].len_utf8();
                        c += 1;
                    }
                    starts[i + n] = j + c;
                    ends[i + n + 1] = j + c + 1;
                } else {
                    // Padding takes no room in the file.
                    starts[i + n] = j;
                    ends[i + n + 1] = j;
                }
            }
            i += k;
            if blanked {
                j += m;
            }
            continue;
        }
        // Back up to the start of the word both sides are in, then map the
        // whole word onto the whole word.
        while i > 0 && j > 0 && word(&combined[i - 1]) && combined[i - 1] == own[j - 1] {
            i -= 1;
            j -= 1;
        }
        let wi = i + combined[i..].iter().take_while(|c| word(c)).count().max(1);
        let wj = j + own[j..].iter().take_while(|c| word(c)).count().max(1);
        for k in i..wi {
            starts[k] = j;
            ends[k + 1] = wj;
        }
        i = wi;
        j = wj.min(own.len());
    }
    (starts, ends)
}

/// Combine the package's files into one source text. `extra` adds edits per
/// file (by its index in `files`) on top of the import handling; `tail` is
/// appended after the last file and maps to no file.
pub(super) fn amalgamate(
    tree: &ProgramTree,
    files: &[SourceFile<'_>],
    mut extra: impl FnMut(usize, &SourceFile<'_>) -> Vec<Edit>,
    tail: &str,
) -> Result<Amalgam, String> {
    let quals_of: Vec<Vec<(String, Vec<String>)>> = files
        .iter()
        .map(|f| {
            f.items
                .iter()
                .filter_map(|item| match item {
                    Item::Import(imp) => match import_kind(tree, f.module, imp) {
                        Kind::ModuleImport(modules) => Some(modules),
                        _ => None,
                    },
                    _ => None,
                })
                .flatten()
                .collect()
        })
        .collect();
    let renames = Flat::new(tree, crate::module_rename::plan(tree), files, &quals_of);
    let mut names: Vec<(String, String)> = tree
        .modules
        .iter()
        .flat_map(|m| {
            renames.renamed_in(m.id).map(|(name, fresh)| {
                let shown = if m.path.is_empty() {
                    name
                } else {
                    format!("{}.{name}", m.path.join("."))
                };
                (fresh, shown)
            })
        })
        .collect();
    names.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    names.dedup();
    let mut header: Vec<(String, String, usize)> = Vec::new();
    let mut seen_std: std::collections::HashSet<(Vec<String>, String)> = Default::default();
    let mut bodies: Vec<(String, Vec<Run>)> = Vec::new();
    let mut sibling_subst: HashMap<usize, HashMap<String, String>> = HashMap::new();
    for (index, f) in files.iter().enumerate() {
        let mut edits = Vec::new();
        // The names this file's text must read differently in the flat
        // scope: its own renamed declarations, and what it imports under
        // another name or from a module that renamed it.
        let mut subst: HashMap<String, String> = renames.renamed_in(f.module.id).collect();
        // What a wildcard import brings in under a name its module gave up,
        // unless the file declares or names that item itself.
        let mut wild: Vec<(String, String)> = Vec::new();
        // Module names this file uses as qualifiers, with each module's path.
        let quals = &quals_of[index];
        for item in &f.items {
            let Item::Import(imp) = item else { continue };
            let end = statement_end(&f.text, imp);
            match import_kind(tree, f.module, imp) {
                Kind::Project(target) => {
                    for it in &imp.items {
                        let bound = it.alias.as_ref().unwrap_or(&it.name);
                        let flat = target
                            .and_then(|t| flat_item(tree, &renames, t, &it.name, 8))
                            .unwrap_or_else(|| it.name.clone());
                        if *bound != flat {
                            subst.insert(bound.clone(), flat);
                        }
                    }
                    if let Some(t) = target.filter(|_| imp.is_wildcard) {
                        wild.extend(renames.renamed_in(t));
                    }
                    edits.push(blank(&f.text, statement_start(&f.text, imp), end));
                }
                Kind::ModuleImport(_) => {
                    edits.push(blank(&f.text, statement_start(&f.text, imp), end));
                }
                Kind::Other => {
                    // A `std` (or unknown) import moves to the header, once.
                    let fresh: Vec<String> = imp
                        .items
                        .iter()
                        .filter(|it| {
                            let bound = it.alias.clone().unwrap_or_else(|| it.name.clone());
                            seen_std.insert((imp.path.clone(), bound))
                        })
                        .map(|it| match &it.alias {
                            Some(a) => format!("{} as {a}", it.name),
                            None => it.name.clone(),
                        })
                        .collect();
                    let wildcard =
                        imp.is_wildcard && seen_std.insert((imp.path.clone(), "*".to_string()));
                    let path = imp.path.join(".");
                    let line = if wildcard {
                        Some(format!("import {path}.*;"))
                    } else if fresh.is_empty() {
                        None
                    } else {
                        Some(format!("import {path}.{{{}}};", fresh.join(", ")))
                    };
                    if let Some(line) = line {
                        header.push((line, shown(f.path), imp.span.line));
                    }
                    edits.push(blank(&f.text, statement_start(&f.text, imp), end));
                }
            }
        }
        if !wild.is_empty() {
            let own = crate::import_alias::declared_names(&f.items);
            for (name, flat) in wild {
                if !own.contains(&name) {
                    subst.entry(name).or_insert(flat);
                }
            }
        }
        // A test companion is part of its module, so it reads the names its
        // production file imports as that file does (`Result` from an alias
        // that narrows the prelude's, example:litesql), unless it declares
        // or imports the name itself. The production file comes first.
        if f.path == f.module.file.as_path() {
            sibling_subst.insert(f.module.id, subst.clone());
        } else if let Some(sib) = sibling_subst.get(&f.module.id) {
            let own = crate::import_alias::declared_names(&f.items);
            for (name, flat) in sib {
                if !own.contains(name) {
                    subst.entry(name.clone()).or_insert_with(|| flat.clone());
                }
            }
        }
        // `//!` lines are the module's doc, legal only at the top of a file.
        let mut at = 0;
        for line in f.text.split_inclusive('\n') {
            if line.trim_start().starts_with("//!") {
                edits.push(blank(&f.text, at, at + line.trim_end_matches('\n').len()));
            }
            at += line.len();
        }
        if !subst.is_empty() || !quals.is_empty() {
            edits.extend(flat_names(tree, &renames, f, &subst, quals)?);
        }
        edits.extend(extra(index, f));
        bodies.push(apply_mapped(&f.text, edits)?);
    }

    let mut text = String::new();
    let mut lines = Vec::new();
    let mut bytes = Vec::new();
    let mut module_ranges = Vec::new();
    let mut line = 1;
    for (h, file, l) in header {
        lines.push((line, file, l));
        text.push_str(&h);
        text.push('\n');
        line += 1;
    }
    let mut hidden = crate::trait_scope::HiddenTraits::computed();
    let policies = super::public_effects::dependency_policies(tree);
    let inferred = |package: &str| {
        policies.get(package) == Some(&crate::effectchecker::PublicEffectsPolicy::Inferred)
    };
    let mut package_effects = Vec::new();
    let mut inferred_imports: Vec<crate::manifest::InferredImport> = Vec::new();
    let mut runs = HashMap::new();
    for (f, (body, file_runs)) in files.iter().zip(bodies) {
        runs.insert(shown(f.path), file_runs);
        lines.push((line, shown(f.path), 1));
        bytes.push((text.len(), body.len(), shown(f.path)));
        if !f.module.path.is_empty() {
            module_ranges.push((text.len(), text.len() + body.len(), f.module.path.join(".")));
        }
        match &f.module.package {
            Some(package) => package_effects.push(crate::manifest::PackageEffects {
                start: text.len(),
                end: text.len() + body.len(),
                package: package.clone(),
                policy: policies.get(package).copied().unwrap_or_default(),
                module: f.module.path.join("."),
            }),
            // The root package's own file: its imports of a dependency
            // whose effects are inferred, the first of each. The import is
            // blanked in the copy, in place, so its line and column hold.
            None => {
                for item in &f.items {
                    let Item::Import(imp) = item else { continue };
                    let Some(package) = imp.path.first() else {
                        continue;
                    };
                    if tree.dependency_packages.contains_key(package)
                        && inferred(package)
                        && !inferred_imports.iter().any(|i| i.package == *package)
                    {
                        // At the package's name in the import.
                        let at = imp.path_spans.first().copied().unwrap_or(imp.span);
                        inferred_imports.push(crate::manifest::InferredImport {
                            package: package.clone(),
                            line: line + at.line.saturating_sub(1),
                            column: at.column,
                            offset: text.len() + at.offset,
                            length: at.length,
                        });
                    }
                }
            }
        }
        hidden.push(
            text.len(),
            body.len(),
            crate::trait_scope::hidden_traits(tree, f.module.id),
        );
        line += body.matches('\n').count();
        text.push_str(&body);
        if !body.ends_with('\n') {
            text.push('\n');
            line += 1;
        }
    }
    // The tail maps to no file: its lines keep their combined numbers.
    lines.push((line, String::from("<generated>"), line));
    text.push_str(tail);
    let originals = files
        .iter()
        .map(|f| (shown(f.path), f.text.clone()))
        .collect();
    Ok(Amalgam {
        text,
        lines,
        bytes,
        originals,
        names,
        refusal: None,
        boundary_warnings: Vec::new(),
        hidden,
        package_effects,
        inferred_imports,
        module_ranges,
        runs,
    })
}

/// A file's path as reports show it: relative to the working directory when
/// it is under it, as `karac run src/main.kara` names its file. A relative
/// path is written with `/` on every platform, so a diagnostic's `file` (and
/// a tool that matches on it) reads the same on Windows as elsewhere.
pub(super) fn shown(path: &std::path::Path) -> String {
    let cwd = std::env::current_dir().ok();
    let canonical = cwd.as_ref().and_then(|c| std::fs::canonicalize(c).ok());
    for base in [cwd, canonical].into_iter().flatten() {
        if let Ok(rel) = path.strip_prefix(&base) {
            return rel
                .display()
                .to_string()
                .replace(std::path::MAIN_SEPARATOR, "/");
        }
    }
    path.display().to_string()
}

/// Apply non-overlapping edits to `src`.
/// `src` with `edits` made, and the stretches of it they left as they
/// were, as `(start in the result, start in src, length)`.
#[allow(clippy::type_complexity)]
fn apply_mapped(src: &str, mut edits: Vec<Edit>) -> Result<(String, Vec<Run>), String> {
    edits.sort_by_key(|e| e.start);
    let mut out = String::with_capacity(src.len());
    let mut runs = Vec::new();
    let mut at = 0;
    for e in edits {
        if e.start < at {
            // Two edits of one desugared statement (`import a.{b.{c}, d}`):
            // the earlier one already covered it, unless it reaches further.
            if e.end > at {
                return Err("overlapping edits in one import statement".into());
            }
            continue;
        }
        runs.push((out.len(), at, e.start - at));
        out.push_str(&src[at..e.start]);
        out.push_str(&e.text);
        at = e.end;
    }
    runs.push((out.len(), at, src.len() - at));
    out.push_str(&src[at..]);
    Ok((out, runs))
}

/// Where an import statement starts: its span, after the `pub` of a
/// re-export, which the span leaves out.
fn statement_start(src: &str, imp: &ImportDecl) -> usize {
    let start = imp.span.offset.min(src.len());
    let before = src[..start].trim_end();
    match before.strip_suffix("pub") {
        Some(rest) if imp.is_pub && !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_') => {
            rest.len()
        }
        _ => start,
    }
}

/// Where an import statement ends: its span, and the `;` after it.
fn statement_end(src: &str, imp: &ImportDecl) -> usize {
    let end = (imp.span.offset + imp.span.length).min(src.len());
    let rest = &src[end..];
    let ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if rest[ws..].starts_with(';') {
        end + ws + 1
    } else {
        end
    }
}

enum Kind {
    /// Items of one of the package's own modules (that module, when the
    /// tree has it): blanked, a renamed one's uses rewritten.
    Project(Option<crate::module::ModuleId>),
    /// Modules as a whole, each as the name it binds and its path: blanked,
    /// their qualified uses unqualified.
    ModuleImport(Vec<(String, Vec<String>)>),
    /// `std`, or a path the checker reports.
    Other,
}

fn import_kind(tree: &ProgramTree, m: &crate::module::Module, imp: &ImportDecl) -> Kind {
    // A dependency's own imports are written without the package prefix the
    // tree registers its modules under.
    let lookup = |path: &[String]| -> bool {
        tree.graph.lookup(path).is_some()
            || m.package.as_ref().is_some_and(|p| {
                let mut full = vec![p.clone()];
                full.extend_from_slice(path);
                tree.graph.lookup(&full).is_some()
            })
    };
    let own = |path: &[String]| {
        lookup(path)
            && !path.first().is_some_and(|s| s == "std")
            && tree
                .graph
                .lookup(path)
                .is_none_or(|id| !tree.modules[id].is_synthetic)
    };
    let modules: Vec<(String, Vec<String>)> = imp
        .items
        .iter()
        .filter_map(|it| {
            let mut full = imp.path.clone();
            full.push(it.name.clone());
            own(&full).then(|| (it.alias.clone().unwrap_or_else(|| it.name.clone()), full))
        })
        .collect();
    if !modules.is_empty() {
        return Kind::ModuleImport(modules);
    }
    if !own(&imp.path) {
        return Kind::Other;
    }
    Kind::Project(module_id(tree, m, &imp.path))
}

/// The package module at `path` as `m`'s imports write it.
fn module_id(
    tree: &ProgramTree,
    m: &crate::module::Module,
    path: &[String],
) -> Option<crate::module::ModuleId> {
    tree.graph.lookup(path).or_else(|| {
        let mut full = vec![m.package.clone()?];
        full.extend_from_slice(path);
        tree.graph.lookup(&full)
    })
}

/// What every renamed item is called in the flat scope: the names
/// `module_rename::plan` mints for colliding declarations, and the ones a
/// contested member reached through a module binding takes.
///
/// A member is contested when the file that writes `conn.open` also has
/// something else under `open` (a local, its own item, another import):
/// unqualified, the use would bind to that instead. Legacy's module-binding
/// desugar reached such a member under an alias; here the member's module
/// gives the name up, as a collision would make it.
struct Flat {
    plan: crate::module_rename::FlatRenames,
    extra: HashMap<crate::module::ModuleId, HashMap<String, String>>,
}

impl Flat {
    fn new(
        tree: &ProgramTree,
        plan: crate::module_rename::FlatRenames,
        files: &[SourceFile<'_>],
        quals_of: &[Vec<(String, Vec<String>)>],
    ) -> Flat {
        let mut flat = Flat {
            plan,
            extra: HashMap::new(),
        };
        let mut taken: Option<std::collections::HashSet<String>> = None;
        for (f, quals) in files.iter().zip(quals_of) {
            if quals.is_empty() {
                continue;
            }
            let mut items = f.items.clone();
            // `DONE => ..` compares with a constant; it binds nothing.
            crate::const_patterns::rewrite_const_patterns_in(&mut items);
            let bound = crate::import_alias::bound_value_names(&mut items);
            let hidden = crate::import_alias::local_uses(&mut items);
            let quals: Vec<_> = quals.iter().collect();
            let mut toks = Vec::new();
            idents(&f.text, 0, &mut toks);
            let uses = live_uses(qualified_uses(tree, f, &toks, &quals), &toks, &hidden);
            if uses.iter().all(|u| u.member.is_none()) {
                continue;
            }
            // Every name the file's text answers to besides its qualified uses.
            let mut names = bound;
            names.extend(crate::import_alias::declared_names(&f.items));
            for item in &f.items {
                let Item::Import(imp) = item else { continue };
                match import_kind(tree, f.module, imp) {
                    Kind::Project(target) => {
                        for it in &imp.items {
                            names.insert(
                                target
                                    .and_then(|t| flat_item(tree, &flat, t, &it.name, 8))
                                    .unwrap_or_else(|| it.name.clone()),
                            );
                        }
                        if let Some(t) = target.filter(|_| imp.is_wildcard) {
                            for n in crate::import_alias::declared_names(&tree.modules[t].items) {
                                names.insert(flat.get(t, &n).cloned().unwrap_or(n));
                            }
                        }
                    }
                    Kind::Other => {
                        names.extend(
                            imp.items
                                .iter()
                                .map(|it| it.alias.clone().unwrap_or_else(|| it.name.clone())),
                        );
                    }
                    Kind::ModuleImport(_) => {}
                }
            }
            for u in &uses {
                let (Some(m), Some(member)) = (u.module, u.member) else {
                    continue;
                };
                let Some((origin, name)) = origin(tree, m, &toks[member].name, 8) else {
                    continue;
                };
                if !names.contains(&name) || flat.get(origin, &name).is_some() {
                    continue;
                }
                let module = &tree.modules[origin];
                // The root keeps its names, and a linkage name cannot be
                // rewritten, as in `module_rename::plan`. A local of the name
                // keeps its spelling where it is in scope (`flat_names`).
                if origin == tree.root || crate::module_rename::name_is_linkage(module, &name) {
                    continue;
                }
                let taken = taken.get_or_insert_with(|| {
                    let mut taken: std::collections::HashSet<String> = tree
                        .modules
                        .iter()
                        .flat_map(|m| crate::import_alias::declared_names(&m.items))
                        .collect();
                    for m in &tree.modules {
                        taken.extend(flat.plan.renamed_in(m.id).map(|(_, b)| b.clone()));
                    }
                    taken
                });
                let fresh = crate::module_rename::qualified_name(&name, &module.path, taken);
                flat.extra.entry(origin).or_default().insert(name, fresh);
            }
        }
        flat
    }

    fn get(&self, m: crate::module::ModuleId, name: &str) -> Option<&String> {
        self.extra
            .get(&m)
            .and_then(|x| x.get(name))
            .or_else(|| self.plan.flat_name(m, name))
    }

    /// Every name module `m` gave up, with the name it takes instead.
    fn renamed_in(
        &self,
        m: crate::module::ModuleId,
    ) -> impl Iterator<Item = (String, String)> + '_ {
        self.plan
            .renamed_in(m)
            .chain(self.extra.get(&m).into_iter().flatten())
            .map(|(a, b)| (a.clone(), b.clone()))
    }
}

/// The module that declares the item module `m` offers as `name`, and the
/// name it declares it under: `m` itself, or, for a `pub import`
/// re-export, the re-exported item's, followed `depth` deep.
fn origin(
    tree: &ProgramTree,
    m: crate::module::ModuleId,
    name: &str,
    depth: u32,
) -> Option<(crate::module::ModuleId, String)> {
    let module = &tree.modules[m];
    if crate::import_alias::declared_names(&module.items).contains(name) {
        return Some((m, name.to_string()));
    }
    if depth == 0 {
        return None;
    }
    module
        .imports
        .iter()
        .filter(|imp| imp.is_pub)
        .find_map(|imp| {
            let it = imp
                .items
                .iter()
                .find(|it| it.alias.as_deref().unwrap_or(&it.name) == name)?;
            origin(
                tree,
                module_id(tree, module, &imp.path)?,
                &it.name,
                depth - 1,
            )
        })
}

/// The flat name of the item module `m` offers as `name`: its own, or, for
/// a `pub import` re-export, the re-exported item's, followed `depth` deep.
fn flat_item(
    tree: &ProgramTree,
    renames: &Flat,
    m: crate::module::ModuleId,
    name: &str,
    depth: u32,
) -> Option<String> {
    if let Some(flat) = renames.get(m, name) {
        return Some(flat.clone());
    }
    let module = &tree.modules[m];
    if depth == 0 || crate::import_alias::declared_names(&module.items).contains(name) {
        return None;
    }
    module
        .imports
        .iter()
        .filter(|imp| imp.is_pub)
        .find_map(|imp| {
            let it = imp
                .items
                .iter()
                .find(|it| it.alias.as_deref().unwrap_or(&it.name) == name)?;
            let from = module_id(tree, module, &imp.path)?;
            Some(
                flat_item(tree, renames, from, &it.name, depth - 1)
                    .unwrap_or_else(|| it.name.clone()),
            )
        })
}

/// An identifier token of a file, with what is written on either side.
struct Ident {
    offset: usize,
    name: String,
    /// Written after a `.`: a field, a method or a later path segment.
    after_dot: bool,
    /// Written before a `.`.
    before_dot: bool,
    /// Written before a single `:`: a field, a parameter or a label.
    before_colon: bool,
    /// Written after `const` or `let`: the name a declaration binds.
    declared: bool,
}

/// Every identifier token of `src`, an f-string's holes included, with
/// offsets from `base`.
fn idents(src: &str, base: usize, out: &mut Vec<Ident>) {
    use crate::token::{InterpolationPart, Token};
    let mut lexer = crate::lexer::Lexer::new(src);
    let mut toks = Vec::new();
    loop {
        let t = lexer.next_token();
        if t.token == Token::EOF {
            break;
        }
        toks.push(t);
    }
    for (i, t) in toks.iter().enumerate() {
        match &t.token {
            Token::Identifier { name, raw: false } => out.push(Ident {
                offset: base + t.span.offset,
                name: name.clone(),
                after_dot: i > 0 && toks[i - 1].token == Token::Dot,
                before_dot: toks.get(i + 1).is_some_and(|n| n.token == Token::Dot),
                before_colon: toks.get(i + 1).is_some_and(|n| n.token == Token::Colon),
                declared: i > 0 && matches!(toks[i - 1].token, Token::Const | Token::Let),
            }),
            Token::InterpolatedStringLiteral(parts) => {
                for p in parts {
                    if let InterpolationPart::Expr { raw, offset, .. } = p {
                        idents(raw, *offset, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The qualified uses whose qualifier names the module: `connection.v` on a
/// local `connection` in scope is a field access, and a local hides the
/// module only inside its own scope (design.md § Imports, B-2026-11-16-6).
fn live_uses(
    uses: Vec<Qualified>,
    toks: &[Ident],
    hidden: &crate::import_alias::LocalUses,
) -> Vec<Qualified> {
    uses.into_iter()
        .filter(|u| !hidden.is_local_use(toks[u.first].offset))
        .collect()
}

/// A use of a module binding as a qualifier (`connection.open`,
/// `db.connection.open`).
struct Qualified {
    /// The first token of the qualifier.
    first: usize,
    /// Where the `.` before the member ends.
    end: usize,
    /// The module the qualifier chain names.
    module: Option<crate::module::ModuleId>,
    /// The member's token.
    member: Option<usize>,
}

/// Every qualified use of `quals` in `toks`, in order.
fn qualified_uses(
    tree: &ProgramTree,
    f: &SourceFile<'_>,
    toks: &[Ident],
    quals: &[&(String, Vec<String>)],
) -> Vec<Qualified> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        i += 1;
        if t.after_dot || !t.before_dot {
            continue;
        }
        let Some((_, path)) = quals.iter().find(|(q, _)| *q == t.name) else {
            continue;
        };
        let first = i - 1;
        // `q.` and each submodule after it, up to the item.
        let mut path = path.clone();
        let mut end = t.offset + t.name.len();
        while let Some(n) = toks.get(i).filter(|n| n.after_dot && n.before_dot) {
            let mut sub = path.clone();
            sub.push(n.name.clone());
            if module_id(tree, f.module, &sub).is_none() {
                break;
            }
            path = sub;
            end = n.offset + n.name.len();
            i += 1;
        }
        let end = f.text[end..].find('.').map_or(end, |d| end + d + 1);
        let member = toks.get(i).filter(|n| n.after_dot).map(|_| i);
        if member.is_some() {
            i += 1;
        }
        out.push(Qualified {
            first,
            end,
            module: module_id(tree, f.module, &path),
            member,
        });
    }
    out
}

/// The edits that make `f`'s text name items as the flat scope does: each
/// use of a name in `subst` reads its flat name, and each use of a module
/// in `quals` as a qualifier loses it, its member taking the member's flat
/// name. A name the file also binds as a local keeps its spelling.
fn flat_names(
    tree: &ProgramTree,
    renames: &Flat,
    f: &SourceFile<'_>,
    subst: &HashMap<String, String>,
    quals: &[(String, Vec<String>)],
) -> Result<Vec<Edit>, String> {
    let mut items = f.items.clone();
    // `DONE => ..` compares with a constant; it hides no import.
    crate::const_patterns::rewrite_const_patterns_in(&mut items);
    let hidden = crate::import_alias::local_uses(&mut items);
    let quals: Vec<_> = quals.iter().collect();
    let mut toks = Vec::new();
    idents(&f.text, 0, &mut toks);
    let mut edits = Vec::new();
    let mut skip = vec![false; toks.len()];
    for u in live_uses(qualified_uses(tree, f, &toks, &quals), &toks, &hidden) {
        edits.push(blank(&f.text, toks[u.first].offset, u.end));
        skip[u.first..u.member.map_or(u.first + 1, |m| m + 1)].fill(true);
        let (Some(m), Some(member)) = (u.module, u.member) else {
            continue;
        };
        let n = &toks[member];
        if let Some(flat) = flat_item(tree, renames, m, &n.name, 8) {
            if flat != n.name {
                edits.push(rename(n, &flat));
            }
        }
    }
    // An alias's own name in its right-hand side is the type outside it
    // (`type Result[T] = Result[T, DbError]`), which keeps its name.
    let outer = crate::mir::lower::alias_self_rhs_ranges(&f.text);
    for (t, _) in toks.iter().zip(&skip).filter(|(_, s)| !**s) {
        if t.after_dot || (t.before_colon && !t.declared) || hidden.hides(t.offset, &t.name) {
            continue;
        }
        if outer
            .iter()
            .any(|(name, r)| *name == t.name && r.contains(&t.offset))
        {
            continue;
        }
        if let Some(flat) = subst.get(&t.name) {
            edits.push(rename(t, flat));
        }
    }
    Ok(edits)
}

/// `t` spelled `flat`, padded to its length when `flat` is shorter.
fn rename(t: &Ident, flat: &str) -> Edit {
    let mut text = flat.to_string();
    if text.len() < t.name.len() {
        text.push_str(&" ".repeat(t.name.len() - text.len()));
    }
    Edit {
        start: t.offset,
        end: t.offset + t.name.len(),
        text,
    }
}

/// What the walker refuses about the package whose `src/` holds
/// `filename`, as `check` and `build` report it: a package with both a
/// `main.kara` and a `lib.kara`, a `mod.kara`, a module written twice
/// (design.md § Modules). [`package_tree`] reads a refused walk as "no
/// package", so without this `run` ran such a file as a lone one
/// (B-2026-11-04-23).
pub(super) fn package_walk_refusal(
    filename: &str,
    no_manifest: bool,
) -> Option<walker::WalkerError> {
    if no_manifest {
        return None;
    }
    let entry = std::fs::canonicalize(filename).ok()?;
    let root = manifest::discover_project_root(entry.parent()?)?;
    if !entry.starts_with(root.join(walker::SRC_DIRNAME)) {
        return None;
    }
    match walker::walk_project(&root, WalkerOpts::default()) {
        Err(walker::WalkerError::SrcDirMissing { .. }) | Ok(_) => None,
        Err(e) => Some(e),
    }
}

/// The package `filename` belongs to, when `filename` is one of its modules:
/// its root and module tree. `with_tests` merges each module's `_test.kara`
/// companion into it. A script inside the package but outside `src/` gets a
/// tree of its own beside the package's dependencies (B-2026-11-13-30), and
/// [`script_of`] tells such a tree apart.
pub(super) fn package_tree(
    filename: &str,
    no_manifest: bool,
    with_tests: bool,
) -> Option<(std::path::PathBuf, ProgramTree)> {
    package_tree_at(filename, no_manifest, with_tests, None)
}

/// [`package_tree`] for the package whose manifest `karac run --manifest`
/// names, when it names one (design.md § 4, Finding the package): the file
/// is that package's script, or its own module, wherever it lies.
pub(super) fn package_tree_at(
    filename: &str,
    no_manifest: bool,
    with_tests: bool,
    manifest: Option<&std::path::Path>,
) -> Option<(std::path::PathBuf, ProgramTree)> {
    if no_manifest {
        return None;
    }
    let entry = std::fs::canonicalize(filename).ok()?;
    let root = match manifest {
        Some(m) => std::fs::canonicalize(m).ok()?.parent()?.to_path_buf(),
        None => manifest::discover_project_root(entry.parent()?)?,
    };
    let dep_walks = quiet_dep_package_walks(&root);
    // A script outside `src/` is a program of its own that gets the
    // package's dependencies (design.md § 4, Finding the package). With none
    // it is a lone file, as before.
    let walked = if entry.starts_with(root.join(walker::SRC_DIRNAME)) {
        walker::walk_project(
            &root,
            WalkerOpts {
                include_tests: with_tests,
                ..WalkerOpts::default()
            },
        )
        .ok()?
    } else if dep_walks.is_empty() {
        return None;
    } else {
        walker::walk_script(&entry)
    };
    let built = module::build_program_tree_with_deps(
        &walked,
        &dep_walks,
        module::BuildTreeOpts {
            merge_test_companions: with_tests,
            overlay_first: false,
        },
    )
    .ok()?;
    if !built.parse_errors.is_empty() {
        return None;
    }
    let tree = built.tree;
    let in_tree = tree.modules.iter().filter(|m| !m.is_synthetic).any(|m| {
        std::fs::canonicalize(&m.file)
            .map(|p| p == entry)
            .unwrap_or(false)
    });
    in_tree.then_some((root, tree))
}

/// The script a [`package_tree`] was built for, when it was built for one:
/// the entry module, which lies outside the package's `src/`.
pub(super) fn script_of(root: &std::path::Path, tree: &ProgramTree) -> Option<std::path::PathBuf> {
    let src = std::fs::canonicalize(root.join(walker::SRC_DIRNAME)).ok();
    tree.modules
        .iter()
        .filter(|m| !m.is_synthetic && m.path.is_empty())
        .map(|m| std::fs::canonicalize(&m.file).unwrap_or_else(|_| m.file.clone()))
        .find(|f| src.as_ref().is_none_or(|src| !f.starts_with(src)))
}

#[cfg(test)]
mod remap_tests {
    use super::{remap_places, word_map};

    /// Where the word `name` of `combined` starts and ends in `own`.
    fn mapped(combined: &str, own: &str, name: &str) -> (usize, usize) {
        let c: Vec<char> = combined.chars().collect();
        let o: Vec<char> = own.chars().collect();
        let at = combined[..combined.find(name).unwrap()].chars().count();
        let (starts, ends) = word_map(&c, &o);
        (starts[at], ends[at + name.chars().count()])
    }

    #[test]
    fn a_blanked_qualifier_keeps_the_columns_after_it() {
        // B-2026-11-05-24: `old` read 5 columns late, under the `)`.
        let own = "fn main() { println(util.old()); }";
        assert_eq!(
            mapped("fn main() { println(     old()); }", own, "old"),
            (25, 28)
        );
        // The qualifier starts with the member's letter.
        let own = "fn f() { m.max(1) + m.min(2) }";
        assert_eq!(
            mapped("fn f() {   max(1) +   min(2) }", own, "min"),
            (22, 25)
        );
        // A qualifier's two-byte letter is blanked as two spaces.
        let own = "fn f() { \u{e9}t\u{e9}.go() }";
        assert_eq!(mapped("fn f() {       go() }", own, "go"), (13, 15));
        // A shorter rename's padding takes no room, and a longer rename
        // before a blank keeps the blank's columns.
        let own = "fn f() { connection(x) + db.q() }";
        assert_eq!(
            mapped("fn f() { open      (x) +    q() }", own, "q"),
            (28, 29)
        );
        let own = "fn f() { BP(x) + db.q() }";
        assert_eq!(mapped("fn f() { P__b(x) +    q() }", own, "q"), (20, 21));
    }

    fn at(line: usize) -> (&'static str, usize) {
        if line > 100 {
            ("src/main_test.kara", line - 100)
        } else {
            ("src/main.kara", line)
        }
    }

    #[test]
    fn remap_build_error_names_every_place_by_file() {
        assert_eq!(
            remap_places("in main at bb7[term]: 12:5 in `f`", at),
            "in main at bb7[term]: src/main.kara:12:5 in `f`"
        );
        assert_eq!(
            remap_places(
                "borrow check t{FileSystem=MemFs}: 292:5: bb5[term]: a view (borrow at bb5[1] at 292:18); x",
                at
            ),
            "borrow check t{FileSystem=MemFs}: src/main_test.kara:192:5: bb5[term]: a view \
             (borrow at bb5[1] at src/main_test.kara:192:18); x"
        );
        // Not a place: a time-like token inside a word, or a bare count.
        assert_eq!(remap_places("a1:2 b 3 c 4:x", at), "a1:2 b 3 c 4:x");
    }
}
