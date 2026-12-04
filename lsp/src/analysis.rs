//! The analysis seam between `karac` and the LSP wire types.
//!
//! Everything here is pure (`&str` in, LSP values out) and has no I/O, so it
//! is unit-testable without standing up a server. The server loop
//! (`main.rs`) is deliberately thin over this module.

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CompletionItem, CompletionItemKind,
    Diagnostic, DiagnosticSeverity, DocumentSymbol, Documentation, Hover, HoverContents, InlayHint,
    InlayHintKind, InlayHintLabel, MarkupContent, MarkupKind, NumberOrString, ParameterInformation,
    ParameterLabel, Position, Range, SignatureHelp, SignatureInformation, SymbolKind, TextEdit,
    Uri, WorkspaceEdit,
};
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;

/// Byte-offset → LSP [`Position`] converter for one source document.
///
/// LSP positions are **0-based** `(line, character)` where `character` counts
/// **UTF-16 code units** from the line start — not bytes, not Unicode scalar
/// values. `karac` spans are byte `offset` + `length` (with 1-based
/// line/column for humans, which we do not use here — byte offsets are the
/// unambiguous key). This precomputes the byte offset of each line start once
/// so every span maps in `O(log lines + line length)` and non-ASCII source
/// (Kāra source routinely contains non-ASCII — the language is named `Kāra`)
/// still places squiggles correctly.
pub struct LineIndex<'a> {
    source: &'a str,
    /// Byte offset of the first character of each line. Always starts with 0;
    /// one entry per line.
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    pub fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0usize];
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        LineIndex {
            source,
            line_starts,
        }
    }

    /// Map a byte offset (clamped into `[0, len]`) to an LSP position.
    pub fn position(&self, byte_offset: usize) -> Position {
        let offset = byte_offset.min(self.source.len());
        // Largest line whose start is <= offset.
        let line = self.line_starts.partition_point(|&s| s <= offset) - 1;
        let line_start = self.line_starts[line];
        // `offset` may land inside a multi-byte char if a span is malformed;
        // walk only whole chars up to it and stop at the last char boundary
        // <= offset so we never slice mid-codepoint.
        let mut character = 0u32;
        for (i, ch) in self.source[line_start..].char_indices() {
            if line_start + i >= offset {
                break;
            }
            character += ch.len_utf16() as u32;
        }
        Position {
            line: line as u32,
            character,
        }
    }

    /// Map a byte `offset..offset+length` span to an LSP range.
    pub fn range(&self, offset: usize, length: usize) -> Range {
        Range {
            start: self.position(offset),
            end: self.position(offset.saturating_add(length)),
        }
    }

    /// Map an LSP [`Position`] (0-based line, UTF-16 character) back to a byte
    /// offset — the inverse of [`Self::position`]. A `character` past the end
    /// of its line clamps to the line end (before the newline); a `line` past
    /// EOF clamps to the document end. Used to turn a hover/definition request
    /// position into the byte offset `karac`'s span-keyed tables expect.
    pub fn offset(&self, pos: Position) -> usize {
        let line = pos.line as usize;
        let Some(&line_start) = self.line_starts.get(line) else {
            return self.source.len();
        };
        let mut utf16 = 0u32;
        for (i, ch) in self.source[line_start..].char_indices() {
            if utf16 >= pos.character || ch == '\n' {
                return line_start + i;
            }
            utf16 += ch.len_utf16() as u32;
        }
        self.source.len()
    }
}

/// Build a hover response for `position` in `text`: the inferred type of the
/// innermost expression under the cursor, rendered as a fenced `kara` code
/// block, ranged to that expression. `None` when nothing typed sits there.
/// `catch_unwind`-guarded for the same reason as [`diagnostics`] — a phase
/// panic on half-typed source must not drop the connection.
pub fn hover(text: &str, position: Position) -> Option<Hover> {
    hover_in(text, None, position)
}

/// [`hover`] for the document at `path`: a module of a package is checked
/// with its package, so the names it imports have types (B-2026-11-17-71).
pub fn hover_in(text: &str, path: Option<&std::path::Path>, position: Position) -> Option<Hover> {
    let index = LineIndex::new(text);
    let offset = index.offset(position);
    let query = || match path {
        Some(p) => karac::hover_at_in(text, offset, p),
        None => karac::hover_at(text, offset),
    };
    let info = match std::panic::catch_unwind(AssertUnwindSafe(query)) {
        Ok(info) => info?,
        Err(_) => {
            eprintln!("kara-lsp: hover analysis panicked; returning no hover");
            return None;
        }
    };
    // Type in a fenced `kara` block; for a function reference, its effect
    // signature below (Kāra's flagship surface — effects belong next to the
    // type). The signature uses the shared *grouped* rendering
    // (`Resource: … / Execution: … / Panic: …`) — the IDE-hover form per
    // design.md § Effect-set rendering library. A single-line signature
    // (`(pure)` / `_`) renders inline; the multi-line bucketed form renders as
    // a Markdown list so each bucket is its own line in the editor.
    //
    // A function whose `with` clause declares more than its body does (a
    // public function's ceiling) shows both, as `karac query effects` lists
    // `declared_effects` and `inferred_effects` (B-2026-12-04-5): the clause
    // under **effects**, the body's set under **body's effects**.
    let mut value = format!("```kara\n{}\n```", info.type_display);
    let mut section = |heading: &str, sig: &str| {
        if sig.contains('\n') || sig.contains(": ") {
            value.push_str(&format!("\n\n**{heading}:**"));
            for line in sig.lines() {
                value.push_str(&format!("\n- {line}"));
            }
        } else {
            value.push_str(&format!("\n\n**{heading}:** {sig}"));
        }
    };
    if let Some(sig) = &info.effect_signature_grouped {
        section("effects", sig);
    }
    if let Some(body) = &info.body_effects_grouped {
        section("body's effects", body);
    }
    Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: Some(index.range(info.span_offset, info.span_length)),
    })
}

/// Render a `std.panic` crash report (`docs/design.md § 4. Crash Report
/// Format`) from its JSON text to the human-readable form — the LSP-side
/// counterpart of `karac debug`, so an editor command ("Kāra: Render Crash
/// Report") gets byte-identical output to the CLI. Shares the same
/// [`karac::crash_report`] model + renderer the compiler binary uses (the
/// "rendering logic shared by `karac` and the LSP server" contract); the effect
/// summaries flow through the same `effect_render` compact form as hover.
///
/// Uncoloured — the LSP delivers plain text to an editor panel, not a TTY.
/// `Err` carries a human message for `InvalidParams` (bad JSON / not a crash
/// report).
pub fn render_crash_report(json_text: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(json_text).map_err(|e| format!("not valid JSON: {e}"))?;
    let report = karac::crash_report::CrashReport::from_value(&value)?;
    Ok(karac::crash_report::render(
        &report,
        karac::effect_render::ColorChoice::Never,
    ))
}

/// Resolve the definition range for the reference at `position` (in the same
/// document — single-file today). `None` when nothing navigable sits there
/// (not a resolved reference, or a prelude/builtin with no source location).
/// `catch_unwind`-guarded like [`diagnostics`].
pub fn definition(text: &str, position: Position) -> Option<Range> {
    match definition_site(text, position)? {
        (None, range) => Some(range),
        (Some(_), _) => None,
    }
}

/// [`definition`], and also a method's or field's name (B-2026-11-07-45). A
/// definition in the Kāra library comes with the URI of a read-only copy of
/// its library file, written under the system temp directory once per
/// compiler version; `None` means the same document.
pub fn definition_site(text: &str, position: Position) -> Option<(Option<Uri>, Range)> {
    definition_site_in(text, None, position)
}

/// [`definition_site`] for the document at `path`: a name a module imports
/// goes to the module that declares it (B-2026-11-17-71).
pub fn definition_site_in(
    text: &str,
    path: Option<&std::path::Path>,
    position: Position,
) -> Option<(Option<Uri>, Range)> {
    let index = LineIndex::new(text);
    let offset = index.offset(position);
    let query = || match path {
        Some(p) => karac::goto_definition_site_in(text, offset, p),
        None => karac::goto_definition_site(text, offset),
    };
    let def = match std::panic::catch_unwind(AssertUnwindSafe(query)) {
        Ok(def) => def?,
        Err(_) => {
            eprintln!("kara-lsp: definition analysis panicked; returning no definition");
            return None;
        }
    };
    def_location(&index, def)
}

/// A definition site as the protocol places it: `None` for the same
/// document, else the file's URI.
fn def_location(index: &LineIndex, def: karac::DefSite) -> Option<(Option<Uri>, Range)> {
    match def {
        karac::DefSite::Buffer(def) => Some((None, index.range(def.span_offset, def.span_length))),
        karac::DefSite::Library {
            file,
            text: lib,
            span_offset,
            span_length,
        } => {
            let uri = library_file_uri(file, lib)?;
            Some((
                Some(uri),
                LineIndex::new(lib).range(span_offset, span_length),
            ))
        }
        karac::DefSite::Module {
            file,
            span_offset,
            span_length,
        } => {
            let text = std::fs::read_to_string(&file).ok()?;
            Some((
                Some(path_uri(&file)?),
                LineIndex::new(&text).range(span_offset, span_length),
            ))
        }
    }
}

/// Each shorthand struct field of the document at `path` (`P { x }`) as
/// its byte range and its field's definition (B-2026-12-03-68).
pub fn shorthand_fields_in(
    text: &str,
    path: &std::path::Path,
) -> Vec<(usize, usize, Option<Uri>, Range)> {
    let index = LineIndex::new(text);
    let sites = std::panic::catch_unwind(AssertUnwindSafe(|| {
        karac::shorthand_field_sites_in(text, path)
    }))
    .unwrap_or_default();
    sites
        .into_iter()
        .filter_map(|(a, len, def)| {
            let (uri, range) = def_location(&index, def)?;
            Some((a, a + len, uri, range))
        })
        .collect()
}

/// A `file:` URI for a copy of library file `file` holding `text`, written
/// if it is missing or stale.
fn library_file_uri(file: &str, text: &str) -> Option<Uri> {
    let dir = std::env::temp_dir().join(format!("kara-library-{}", env!("CARGO_PKG_VERSION")));
    let path = dir.join(file);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(&path, text).ok()?;
    }
    path_uri(&path)
}

/// The `file:` URI of a local path.
pub fn path_uri(path: &std::path::Path) -> Option<Uri> {
    let mut uri = String::from("file://");
    for b in path.to_str()?.replace('\\', "/").bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    if !uri.starts_with("file:///") {
        uri.insert(7, '/');
    }
    uri.parse().ok()
}

/// Find every reference to the symbol under `position` (all use-sites that
/// resolve to the same symbol), in the same document. `include_declaration`
/// adds the definition span. Returns the ranges; empty when nothing sits there.
/// `catch_unwind`-guarded like [`diagnostics`].
pub fn references(text: &str, position: Position, include_declaration: bool) -> Vec<Range> {
    let index = LineIndex::new(text);
    let offset = index.offset(position);
    let refs = match std::panic::catch_unwind(AssertUnwindSafe(|| {
        karac::find_references(text, offset, include_declaration)
    })) {
        Ok(refs) => refs,
        Err(_) => {
            eprintln!("kara-lsp: references analysis panicked; returning none");
            return Vec::new();
        }
    };
    refs.into_iter()
        .map(|r| index.range(r.span_offset, r.span_length))
        .collect()
}

/// Completion at `position`: after a `.`, the receiver type's fields and
/// methods; after `std.`, library modules and their items; elsewhere, the
/// locals, parameters and items in scope. `catch_unwind`-guarded like
/// [`diagnostics`].
pub fn completion(text: &str, position: Position) -> Vec<CompletionItem> {
    completion_in(text, None, position)
}

/// [`completion`] for the document at `path` (B-2026-11-17-71).
pub fn completion_in(
    text: &str,
    path: Option<&std::path::Path>,
    position: Position,
) -> Vec<CompletionItem> {
    let offset = LineIndex::new(text).offset(position);
    let query = || match path {
        Some(p) => karac::completions_at_in(text, offset, p),
        None => karac::completions_at(text, offset),
    };
    let entries = match std::panic::catch_unwind(AssertUnwindSafe(query)) {
        Ok(entries) => entries,
        Err(_) => {
            eprintln!("kara-lsp: completion analysis panicked; returning none");
            return Vec::new();
        }
    };
    let index = LineIndex::new(text);
    entries
        .into_iter()
        .map(|e| CompletionItem {
            // A library name the document has not imported brings its
            // import with it.
            additional_text_edits: e.import.map(|(at, text)| {
                vec![TextEdit {
                    range: index.range(at, 0),
                    new_text: text,
                }]
            }),
            label: e.label,
            kind: Some(match e.kind {
                karac::CompletionKind::Method => CompletionItemKind::METHOD,
                karac::CompletionKind::Field => CompletionItemKind::FIELD,
                karac::CompletionKind::Variable => CompletionItemKind::VARIABLE,
                karac::CompletionKind::Function => CompletionItemKind::FUNCTION,
                karac::CompletionKind::Struct => CompletionItemKind::STRUCT,
                karac::CompletionKind::Enum => CompletionItemKind::ENUM,
                karac::CompletionKind::Trait => CompletionItemKind::INTERFACE,
                karac::CompletionKind::Constant => CompletionItemKind::CONSTANT,
                karac::CompletionKind::TypeAlias => CompletionItemKind::TYPE_PARAMETER,
                karac::CompletionKind::Module => CompletionItemKind::MODULE,
            }),
            detail: e.detail,
            ..Default::default()
        })
        .collect()
}

/// The signature of the call whose parentheses hold `position`: the
/// callee's declaration, each parameter's place in it and what its mode
/// means for the argument, and the parameter the cursor is on. `None`
/// outside a call, or for a builtin method with no Kāra declaration.
/// `catch_unwind`-guarded like [`diagnostics`].
pub fn signature_help(text: &str, position: Position) -> Option<SignatureHelp> {
    signature_help_in(text, None, position)
}

/// [`signature_help`] for the document at `path` (B-2026-11-17-71).
pub fn signature_help_in(
    text: &str,
    path: Option<&std::path::Path>,
    position: Position,
) -> Option<SignatureHelp> {
    let offset = LineIndex::new(text).offset(position);
    let query = || match path {
        Some(p) => karac::signature_help_at_in(text, offset, p),
        None => karac::signature_help_at(text, offset),
    };
    let help = match std::panic::catch_unwind(AssertUnwindSafe(query)) {
        Ok(help) => help?,
        Err(_) => {
            eprintln!("kara-lsp: signature help panicked; returning none");
            return None;
        }
    };
    let utf16 = |b: usize| help.label[..b].encode_utf16().count() as u32;
    let markdown = |value: String| {
        Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        })
    };
    let parameters = help
        .params
        .iter()
        .map(|p| {
            let mut doc = mode_text(p.mode).to_string();
            if let Some(d) = &p.doc {
                doc.push_str("\n\n");
                doc.push_str(d.trim());
            }
            ParameterInformation {
                label: ParameterLabel::LabelOffsets([utf16(p.start), utf16(p.end)]),
                documentation: Some(markdown(doc)),
            }
        })
        .collect::<Vec<_>>();
    // Past the last parameter, an index out of range highlights none.
    let active = help.active.unwrap_or(parameters.len()) as u32;
    Some(SignatureHelp {
        signatures: vec![SignatureInformation {
            label: help.label.clone(),
            documentation: help.doc.clone().map(markdown),
            parameters: Some(parameters),
            active_parameter: Some(active),
        }],
        active_signature: Some(0),
        active_parameter: Some(active),
    })
}

/// What a parameter's mode means for the argument passed to it
/// (core-semantics §4.1).
fn mode_text(mode: karac::ParamMode) -> &'static str {
    match mode {
        karac::ParamMode::Borrowed => {
            "**borrowed**: the call reads the argument, which stays the caller's \
             (a copy, for a `Copy` type)."
        }
        karac::ParamMode::Owned => {
            "**`own`**: the argument moves into the call and the caller cannot use it \
             afterwards; pass `x.clone()` to keep `x`."
        }
        karac::ParamMode::MutRef => {
            "**`mut ref`**: the call may change the argument, which the call marks \
             `mut` (`f(mut x)`)."
        }
    }
}

/// The inlay hints of `checker`'s last check of `text` that fall in `range`:
/// a `let` binding's inferred type after its name, and a private function's
/// inferred effects after its signature.
pub fn inlay_hints(text: &str, hints: &[karac::InlayHint], range: Range) -> Vec<InlayHint> {
    let index = LineIndex::new(text);
    hints
        .iter()
        .filter(|h| h.offset <= text.len())
        .map(|h| (index.position(h.offset), h))
        .filter(|(p, _)| !pos_lt(*p, range.start) && !pos_lt(range.end, *p))
        .map(|(position, h)| {
            let types = h.kind == karac::InlayHintKind::Type;
            InlayHint {
                position,
                label: InlayHintLabel::String(h.label.clone()),
                kind: types.then_some(InlayHintKind::TYPE),
                text_edits: None,
                tooltip: None,
                padding_left: Some(!types),
                padding_right: None,
                data: None,
            }
        })
        .collect()
}

/// Rename the name under `position` to `new_name`: one edit per occurrence,
/// declaration included, a struct field's accesses, literal and pattern
/// fields too. `Err` with the reason when `new_name` is not a name (a
/// keyword, `1 bad`), which the server answers with a `ResponseError`;
/// `Ok(None)` when the cursor is not on a name it can rename.
/// `catch_unwind`-guarded like [`diagnostics`].
pub fn rename(
    text: &str,
    position: Position,
    new_name: &str,
) -> Result<Option<Vec<TextEdit>>, String> {
    let index = LineIndex::new(text);
    let offset = index.offset(position);
    let edits = std::panic::catch_unwind(AssertUnwindSafe(|| {
        karac::rename_edits(text, offset, new_name)
    }))
    .unwrap_or(Ok(None))?;
    Ok(edits.map(|edits| {
        edits
            .into_iter()
            .map(|e| TextEdit {
                range: index.range(e.span_offset, e.span_length),
                new_text: e.new_text,
            })
            .collect()
    }))
}

/// Document outline: one [`DocumentSymbol`] per top-level item, in source
/// order, with an impl's or trait's methods, a struct's fields and an enum's
/// variants as its children. `catch_unwind`-guarded like [`diagnostics`].
pub fn document_symbols(text: &str) -> Vec<DocumentSymbol> {
    let raw = match std::panic::catch_unwind(AssertUnwindSafe(|| karac::document_symbols(text))) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("kara-lsp: document-symbol analysis panicked; returning none");
            return Vec::new();
        }
    };
    let index = LineIndex::new(text);
    raw.into_iter().map(|s| outline_symbol(&index, s)).collect()
}

/// One outline entry, its members nested under it.
fn outline_symbol(index: &LineIndex, s: karac::SymbolOutline) -> DocumentSymbol {
    let range = index.range(s.span_offset, s.span_length);
    let name_len = if s.name_offset + s.name.len() <= s.span_offset + s.span_length {
        s.name.len()
    } else {
        0
    };
    let selection_range = index.range(s.name_offset, name_len);
    let children: Vec<DocumentSymbol> = s
        .children
        .into_iter()
        .map(|c| outline_symbol(index, c))
        .collect();
    #[allow(deprecated)] // `deprecated` field is required by the struct
    DocumentSymbol {
        name: s.name,
        detail: None,
        kind: symbol_kind(s.kind),
        tags: None,
        deprecated: None,
        range,
        // The item's name (B-2026-11-20-sym), inside `range`.
        selection_range,
        children: (!children.is_empty()).then_some(children),
    }
}

/// Format the whole document. Returns the edits to apply:
/// - `Some(vec![one full-document replace])` when formatting changes the text;
/// - `Some(vec![])` when it is already formatted (no edits — avoids a needless
///   whole-buffer churn / cursor jump);
/// - `None` when the source doesn't parse (nothing to format) or analysis
///   panics — both map to a null formatting response.
pub fn formatting(text: &str) -> Option<Vec<TextEdit>> {
    let formatted = match std::panic::catch_unwind(AssertUnwindSafe(|| karac::format_source(text)))
    {
        Ok(f) => f?,
        Err(_) => {
            eprintln!("kara-lsp: format analysis panicked; returning no edits");
            return None;
        }
    };
    if formatted == text {
        return Some(Vec::new());
    }
    let index = LineIndex::new(text);
    // A single edit replacing the whole document, from the start to the mapped
    // end position of the original text.
    Some(vec![TextEdit {
        range: Range {
            start: Position::new(0, 0),
            end: index.position(text.len()),
        },
        new_text: formatted,
    }])
}

/// Map `karac`'s coarse kind slug to the LSP symbol kind.
fn symbol_kind(slug: &str) -> SymbolKind {
    match slug {
        "function" => SymbolKind::FUNCTION,
        "method" => SymbolKind::METHOD,
        "field" => SymbolKind::FIELD,
        "variant" => SymbolKind::ENUM_MEMBER,
        "struct" => SymbolKind::STRUCT,
        "enum" => SymbolKind::ENUM,
        "interface" => SymbolKind::INTERFACE,
        "constant" => SymbolKind::CONSTANT,
        "variable" => SymbolKind::VARIABLE,
        "class" => SymbolKind::CLASS,
        "namespace" => SymbolKind::NAMESPACE,
        _ => SymbolKind::OBJECT,
    }
}

/// Run `source` through `karac`'s static-check pipeline and shape the result
/// into LSP diagnostics.
///
/// The analysis is wrapped in [`std::panic::catch_unwind`]: a compiler-phase
/// panic on half-typed source must never take down the language server (the
/// editor would drop the connection and the user would see the whole feature
/// die on one keystroke). On a panic we return no diagnostics for this pass —
/// a stale-but-alive server beats a dead one — and log to stderr.
pub fn diagnostics(source: &str) -> Vec<Diagnostic> {
    analyze(source, None).into_iter().map(|(d, _)| d).collect()
}

/// [`diagnostics`] for the document at `uri`: a file inside a `kara.toml`
/// package is checked with its package, so `import util;` resolves the
/// sibling module the way `karac check` does (B-2026-11-05-15).
pub fn diagnostics_for(source: &str, uri: &Uri) -> Vec<Diagnostic> {
    let path = file_path(uri);
    let mut out: Vec<Diagnostic> = analyze(source, path.as_deref())
        .into_iter()
        .map(|(d, _)| d)
        .collect();
    out.extend(toolchain_warning(path.as_deref()));
    out
}

/// A `karac-toolchain.toml` above the file that this compiler does not satisfy
/// (or cannot read) is a warning at the top of the file. `karac check` refuses
/// to check such a package; the editor keeps checking, because a server that
/// goes dark over a pin helps nobody (review-thread ruling 2026-11-18).
fn toolchain_warning(path: Option<&std::path::Path>) -> Option<Diagnostic> {
    let dir = path?.parent()?;
    let (code, message) = karac::karac_toolchain::pin_problem(dir)?;
    Some(Diagnostic {
        range: lsp_types::Range::default(),
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(code.to_string())),
        source: Some("kara".to_string()),
        message: format!(
            "{message}\nhelp: `karac check` and `karac build` refuse this package until the \
             toolchain matches; diagnostics here come from the running compiler"
        ),
        ..Default::default()
    })
}

/// [`diagnostics_for`], re-checking only what the edit since `checker`'s
/// last result touched (B-2026-11-09-33); `full` checks the whole buffer,
/// as a save does, so nothing an edit-by-edit result missed can stay.
pub fn diagnostics_with(
    checker: &mut karac::DocumentChecker,
    source: &str,
    uri: &Uri,
    full: bool,
) -> Vec<Diagnostic> {
    let path = file_path(uri);
    let check = || {
        if full {
            checker.full_at(source, path.as_deref())
        } else {
            checker.check_at(source, path.as_deref())
        }
    };
    match std::panic::catch_unwind(AssertUnwindSafe(check)) {
        Ok(raw) => {
            let mut out: Vec<Diagnostic> =
                to_lsp(source, raw).into_iter().map(|(d, _)| d).collect();
            out.extend(toolchain_warning(path.as_deref()));
            out
        }
        Err(_) => {
            *checker = karac::DocumentChecker::new();
            eprintln!("kara-lsp: analysis panicked; skipping diagnostics for this revision");
            Vec::new()
        }
    }
}

/// The local path a `file:` URI names, percent-decoded; `None` for any other
/// scheme or a path that does not decode as UTF-8.
pub fn file_path(uri: &Uri) -> Option<std::path::PathBuf> {
    let rest = uri.as_str().strip_prefix("file://")?;
    // `file:///p` and `file://localhost/p` name the local `/p`.
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let mut decoded = String::from_utf8(out).ok()?;
    // `file:///C:/x` is the Windows path `C:/x`.
    if decoded.len() > 2 && decoded.as_bytes()[2] == b':' {
        decoded.remove(0);
    }
    Some(std::path::PathBuf::from(decoded))
}

/// Every diagnostic paired with the machine-applicable edits that resolve it.
///
/// The single analysis pass behind both [`diagnostics`] and [`code_actions`],
/// so a quick-fix can never describe a diagnostic the editor was not shown.
fn analyze(
    source: &str,
    path: Option<&std::path::Path>,
) -> Vec<(Diagnostic, Vec<karac::SourceFix>)> {
    let check = || match path {
        Some(p) => karac::check_source_at(source, p),
        None => karac::check_source(source),
    };
    let raw = match std::panic::catch_unwind(AssertUnwindSafe(check)) {
        Ok(diags) => diags,
        Err(_) => {
            eprintln!("kara-lsp: analysis panicked; skipping diagnostics for this revision");
            return Vec::new();
        }
    };
    to_lsp(source, raw)
}

fn to_lsp(
    source: &str,
    raw: Vec<karac::PlaygroundDiagnostic>,
) -> Vec<(Diagnostic, Vec<karac::SourceFix>)> {
    let index = LineIndex::new(source);
    raw.into_iter()
        .map(|d| {
            let diag = Diagnostic {
                range: index.range(d.offset, d.length),
                severity: Some(match d.severity {
                    "warning" => DiagnosticSeverity::WARNING,
                    "note" => DiagnosticSeverity::INFORMATION,
                    _ => DiagnosticSeverity::ERROR,
                }),
                // The catalogue code `karac explain` takes (`E0500`), as
                // `karac check --output=json` gives it; the producing phase
                // only where the diagnostic has none. The `help:` lines
                // `karac check` prints follow the message (B-2026-11-07-46).
                code: Some(NumberOrString::String(
                    d.code.clone().unwrap_or_else(|| d.phase.to_string()),
                )),
                source: Some("kara".to_string()),
                message: std::iter::once(d.message)
                    .chain(d.help.iter().map(|h| format!("help: {h}")))
                    .collect::<Vec<_>>()
                    .join("\n"),
                ..Default::default()
            };
            (diag, d.fixes)
        })
        .collect()
}

/// Quick-fix code actions for the diagnostics overlapping `range`.
///
/// `karac fix` has been able to apply these edits from the CLI for a long
/// time; this is the seam that lets an editor apply the same edit in place.
/// The fix data is the compiler's own — the machine-applicable `replacement` /
/// `fix_it` / multi-edit envelope each phase already produces — so a quick fix
/// here and `karac fix` on the same file make the identical change.
///
/// Overlap, not containment: an editor asks with the cursor's range, which is
/// usually empty and sits somewhere inside the squiggle, so requiring the
/// diagnostic to contain the request would offer nothing for a caret at the
/// end of a token.
// `WorkspaceEdit.changes` is `HashMap<Uri, Vec<TextEdit>>` in `lsp_types`, and
// `Uri` carries an internal hash-cache cell — so the lint fires on a key type
// the protocol picked, not one we chose. Sound here because these maps are
// built and handed straight to serialization; nothing mutates a key while it
// is in the map. (`main_loop` sidesteps the same lint by keying its own doc map
// on `Uri::to_string`, which is not open to us: this map's type is fixed.)
#[allow(clippy::mutable_key_type)]
pub fn code_actions(source: &str, uri: &Uri, range: Range) -> Vec<CodeActionOrCommand> {
    code_actions_only(source, uri, range, None)
}

/// [`code_actions`] limited to the kinds the client asked for (`only`, a
/// kind matching itself and every kind under it, as `source` matches
/// `source.fixAll`). The `source.fixAll` action runs `karac fix`'s passes
/// over the whole file, so it is computed only when asked for by kind (an
/// editor's fix-on-save, or its source-action menu), never for a cursor's
/// light bulb.
#[allow(clippy::mutable_key_type)] // see `code_actions`
pub fn code_actions_only(
    source: &str,
    uri: &Uri,
    range: Range,
    only: Option<&[CodeActionKind]>,
) -> Vec<CodeActionOrCommand> {
    let wants = |kind: &CodeActionKind| {
        only.is_none_or(|only| {
            only.iter().any(|o| {
                kind.as_str() == o.as_str()
                    || kind.as_str().starts_with(&format!("{}.", o.as_str()))
            })
        })
    };
    let index = LineIndex::new(source);
    let mut actions = Vec::new();
    if wants(&CodeActionKind::QUICKFIX) {
        let analyzed = analyze(source, file_path(uri).as_deref());
        actions.extend(fix_actions(source, uri, range, &index, &analyzed));
    }
    if wants(&CodeActionKind::REFACTOR_REWRITE) {
        actions.extend(unwrap_to_expect_actions(source, uri, range, &index));
    }
    if only.is_some() && wants(&CodeActionKind::SOURCE_FIX_ALL) {
        actions.extend(fix_all_action(source, uri, &index));
    }
    actions
}

/// `source.fixAll`: the whole file as `karac fix` would leave it, computed
/// by the CLI's own passes (`karac::fix_source_at`), so the editor and the
/// CLI apply fixes along one path. That includes the CLI's last step, which
/// drops an import a fix left unused: no diagnostic flags such an import, so
/// no quick fix can (B-2026-12-03-97). Offered only for a file on disk,
/// since `karac fix` reads a package module's package from there.
#[allow(clippy::mutable_key_type)] // see `code_actions`
fn fix_all_action(source: &str, uri: &Uri, index: &LineIndex) -> Option<CodeActionOrCommand> {
    let path = file_path(uri)?;
    let fixed =
        match std::panic::catch_unwind(AssertUnwindSafe(|| karac::fix_source_at(source, &path))) {
            Ok(fixed) => fixed,
            Err(_) => {
                eprintln!("kara-lsp: `karac fix` panicked; offering no fix-all");
                return None;
            }
        };
    if fixed == source {
        return None;
    }
    let mut changes = HashMap::new();
    changes.insert(
        uri.clone(),
        vec![TextEdit {
            range: index.range(0, source.len()),
            new_text: fixed,
        }],
    );
    Some(CodeActionOrCommand::CodeAction(CodeAction {
        title: "Apply every Kāra fix (as `karac fix`)".to_string(),
        kind: Some(CodeActionKind::SOURCE_FIX_ALL),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    }))
}

/// The rewrite of `.unwrap()` on an ordinary `Option` to `.expect("…")`, at
/// each such call overlapping `range`: design.md §11 weak Ergonomics offers
/// it as a code action and never as a check warning, since `.unwrap()` on an
/// ordinary `Option` is common and usually fine (B-2026-11-05-3). A `weak`
/// read's `.unwrap()` is a warning with its own quick fix instead. The
/// message is a placeholder for the invariant, so the action is not
/// preferred.
#[allow(clippy::mutable_key_type)] // see `code_actions`
fn unwrap_to_expect_actions(
    source: &str,
    uri: &Uri,
    range: Range,
    index: &LineIndex,
) -> Vec<CodeActionOrCommand> {
    let sites =
        match std::panic::catch_unwind(AssertUnwindSafe(|| karac::option_unwrap_sites(source))) {
            Ok(sites) => sites,
            Err(_) => {
                eprintln!("kara-lsp: unwrap-site analysis panicked; offering no rewrite");
                return Vec::new();
            }
        };
    sites
        .into_iter()
        .map(|(offset, length)| index.range(offset, length))
        .filter(|r| ranges_overlap(*r, range))
        .map(|r| {
            let mut changes = HashMap::new();
            changes.insert(
                uri.clone(),
                vec![TextEdit {
                    range: r,
                    new_text: UNWRAP_TO_EXPECT.to_string(),
                }],
            );
            CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Replace `unwrap()` with `{UNWRAP_TO_EXPECT}`"),
                kind: Some(CodeActionKind::REFACTOR_REWRITE),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                }),
                is_preferred: Some(false),
                ..Default::default()
            })
        })
        .collect()
}

/// The rewrite's text: design.md's own spelling of the invariant to write.
const UNWRAP_TO_EXPECT: &str = "expect(\"…\")";

/// The quick fixes of the diagnostics overlapping `range`.
#[allow(clippy::mutable_key_type)] // see `code_actions`
fn fix_actions(
    source: &str,
    uri: &Uri,
    range: Range,
    index: &LineIndex,
    analyzed: &[(Diagnostic, Vec<karac::SourceFix>)],
) -> Vec<CodeActionOrCommand> {
    analyzed
        .iter()
        .filter(|(d, fixes)| !fixes.is_empty() && ranges_overlap(d.range, range))
        .map(|(diag, fixes)| {
            let (diag, fixes) = (diag.clone(), fixes.clone());
            // A multi-edit fix is applied as ONE action: the envelope shapes
            // (a rename touching use sites, the `par struct` migration) are
            // only correct applied whole, and offering them piecewise would
            // let a user leave a half-renamed program behind.
            let edits: Vec<TextEdit> = fixes
                .iter()
                .map(|f| TextEdit {
                    range: index.range(f.offset, f.length),
                    new_text: f.replacement.clone(),
                })
                .collect();
            let title = fix_title(source, &fixes);
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), edits);
            CodeActionOrCommand::CodeAction(CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                }),
                // The compiler emitted this as machine-applicable, meaning it
                // is safe to apply unattended — which is exactly what
                // `isPreferred` means to a client offering "fix all".
                is_preferred: Some(true),
                ..Default::default()
            })
        })
        .collect()
}

/// True when two ranges share at least a point (touching counts).
fn ranges_overlap(a: Range, b: Range) -> bool {
    !(pos_lt(a.end, b.start) || pos_lt(b.end, a.start))
}

fn pos_lt(a: Position, b: Position) -> bool {
    (a.line, a.character) < (b.line, b.character)
}

/// A title describing what the edit does, built from the edit itself.
///
/// Phases record machine-applicable edits, not prose for them, so there is no
/// author-written title to use. Rendering the actual change beats a generic
/// "Apply fix": the action list is what a user picks from, and `Replace `foo`
/// with `bar`` is decidable at a glance.
fn fix_title(source: &str, fixes: &[karac::SourceFix]) -> String {
    if fixes.len() > 1 {
        return format!("Apply Kāra fix ({} edits)", fixes.len());
    }
    let Some(fix) = fixes.first() else {
        return "Apply Kāra fix".to_string();
    };
    let original = source
        .get(fix.offset..fix.offset.saturating_add(fix.length))
        .unwrap_or("");
    match (original.is_empty(), fix.replacement.is_empty()) {
        (true, false) => format!("Insert `{}`", elide(&fix.replacement)),
        (false, true) => format!("Remove `{}`", elide(original)),
        _ => format!(
            "Replace `{}` with `{}`",
            elide(original),
            elide(&fix.replacement)
        ),
    }
}

/// Single-line, length-capped rendering for a title — a multi-line insertion
/// (a generated match arm) must not turn the action list into a wall of text.
fn elide(text: &str) -> String {
    let flat = text.replace(['\n', '\r', '\t'], " ");
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 40 {
        let head: String = flat.chars().take(39).collect();
        format!("{head}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_uri() -> Uri {
        use std::str::FromStr;
        Uri::from_str("file:///t.kara").unwrap()
    }

    fn full_range() -> Range {
        Range::new(Position::new(0, 0), Position::new(999, 0))
    }

    /// A resolve-phase typo carries a rename edit, and it reaches the editor
    /// as a quick fix whose edit is the compiler's own.
    ///
    /// This is the seam the LSP was missing: `karac fix` has always applied
    /// this edit from the CLI (`karac fix --dry-run` prints
    /// ``cout` → `count``), but no editor could, because the server declared
    /// no `code_action_provider` and had no handler.
    #[test]
    #[allow(clippy::mutable_key_type)] // see `code_actions`
    fn code_action_offers_the_resolver_rename_fix() {
        let src = "fn main() {\n    let count: i64 = 1;\n    println(cout);\n}\n";
        let actions = code_actions(src, &test_uri(), full_range());
        assert_eq!(actions.len(), 1, "expected one quick fix: {actions:?}");
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("expected a CodeAction, got a Command");
        };
        assert_eq!(action.title, "Replace `cout` with `count`");
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        // The action must carry the diagnostic it fixes, or a client cannot
        // associate it with the squiggle the user right-clicked.
        let diags = action
            .diagnostics
            .as_ref()
            .expect("no diagnostics attached");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("cout"), "{:?}", diags[0].message);

        let changes = action
            .edit
            .as_ref()
            .and_then(|e| e.changes.as_ref())
            .expect("no workspace edit");
        let edits = changes.get(&test_uri()).expect("no edits for the document");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "count");
        // `cout` sits on line 2 (0-based), starting at character 12.
        assert_eq!(edits[0].range.start, Position::new(2, 12));
        assert_eq!(edits[0].range.end, Position::new(2, 16));
    }

    /// A typecheck fix-it that INSERTS (zero-length span) titles as an insert
    /// and produces an empty-range edit — the missing-match-arm shape.
    #[test]
    fn code_action_offers_an_insertion_fix() {
        let src = "enum C { A, B }\nfn main() {\n    let c = C.A;\n    match c { A => { println(1); } }\n}\n";
        let actions = code_actions(src, &test_uri(), full_range());
        let titles: Vec<&str> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) => Some(a.title.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            titles.iter().any(|t| t.starts_with("Insert `")),
            "expected an insertion quick fix, got {titles:?}"
        );
    }

    /// Actions are filtered to the requested range. An editor asks with the
    /// cursor's position, so a fix on another line must not be offered.
    #[test]
    fn code_actions_are_filtered_to_the_requested_range() {
        let src = "fn main() {\n    let count: i64 = 1;\n    println(cout);\n}\n";
        // Line 0 holds no diagnostic.
        let away = Range::new(Position::new(0, 0), Position::new(0, 0));
        assert!(
            code_actions(src, &test_uri(), away).is_empty(),
            "a fix on line 2 must not be offered for a cursor on line 0"
        );
        // An EMPTY range inside the squiggle still matches — this is the
        // common case (a bare caret), and requiring containment would offer
        // nothing for a cursor sitting at the end of the token.
        let caret = Range::new(Position::new(2, 14), Position::new(2, 14));
        assert_eq!(code_actions(src, &test_uri(), caret).len(), 1);
    }

    /// A clean program offers nothing, and a diagnostic with no fix produces
    /// no action — the list must not fill with un-actionable entries.
    #[test]
    fn no_actions_without_a_machine_applicable_fix() {
        assert!(code_actions("fn main() {}\n", &test_uri(), full_range()).is_empty());
        // A type mismatch: a real diagnostic, but the compiler offers no edit.
        let src = "fn main() {\n    let x: i64 = \"s\";\n    println(x);\n}\n";
        assert!(!diagnostics(src).is_empty(), "expected a diagnostic");
        assert!(
            code_actions(src, &test_uri(), full_range()).is_empty(),
            "a diagnostic with no fix must offer no action"
        );
    }

    #[test]
    fn line_index_ascii_positions() {
        let src = "fn main() {\n    let x = 1;\n}";
        let idx = LineIndex::new(src);
        // offset 0 → line 0, char 0
        assert_eq!(idx.position(0), Position::new(0, 0));
        // the `let` on line 1 starts at byte 16 (after "fn main() {\n" = 12
        // bytes, then 4 spaces = 16)
        assert_eq!(idx.position(16), Position::new(1, 4));
        // the closing brace is on line 2, char 0
        let brace = src.rfind('}').unwrap();
        assert_eq!(idx.position(brace), Position::new(2, 0));
    }

    #[test]
    fn line_index_counts_utf16_units_not_bytes() {
        // `ā` is 2 bytes in UTF-8 but 1 UTF-16 code unit; an emoji outside the
        // BMP is 4 bytes / 2 UTF-16 units. The character column must reflect
        // UTF-16 units so editors place the cursor correctly.
        let src = "let s = \"Kāra🌀\";";
        let idx = LineIndex::new(src);
        // byte offset just past the closing quote
        let after_quote = src.rfind('"').unwrap() + 1;
        let pos = idx.position(after_quote);
        assert_eq!(pos.line, 0);
        // "let s = \"" = 9 chars/units, then K=1, ā=1, r=1, a=1, 🌀=2, "=1
        // → 9 + 1+1+1+1 + 2 + 1 = 16 UTF-16 units
        assert_eq!(pos.character, 16);
    }

    #[test]
    fn line_index_clamps_out_of_range_offset() {
        let src = "abc";
        let idx = LineIndex::new(src);
        // A malformed span past EOF must clamp to the end, not panic.
        assert_eq!(idx.position(999), Position::new(0, 3));
    }

    #[test]
    fn diagnostics_clean_source_is_empty() {
        assert!(diagnostics("fn main() { let x = 1 + 2; }").is_empty());
    }

    #[test]
    fn diagnostics_reports_resolve_error_with_range_and_phase() {
        let diags = diagnostics("fn main() { let _ = undefined_name(); }");
        assert!(!diags.is_empty());
        let d = &diags[0];
        assert_eq!(d.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(d.source.as_deref(), Some("kara"));
        // The catalogue code `karac explain` takes, not the phase name
        // (B-2026-11-07-46).
        assert_eq!(d.code, Some(NumberOrString::String("E0100".to_string())));
        // A non-empty, well-ordered range on line 0.
        assert_eq!(d.range.start.line, 0);
        assert!(d.range.end >= d.range.start);
        assert!(d.range.end.character > d.range.start.character);
    }

    #[test]
    fn diagnostics_reports_parse_error() {
        let diags = diagnostics("fn main() { let = ; }");
        assert!(!diags.is_empty());
        assert!(diags
            .iter()
            .all(|d| d.code == Some(NumberOrString::String("E0002".to_string()))));
    }

    /// An ownership diagnostic carries its catalogue code and the `help:`
    /// line `karac check` prints under it (B-2026-11-07-46).
    #[test]
    fn diagnostics_carry_the_catalogue_code_and_help_line() {
        let src = "struct U { name: String }\nfn main() {\n    let u = U { name: \"a\" };\n    let w = u;\n    println(u.name);\n}\n";
        let diags = diagnostics(src);
        let d = diags
            .iter()
            .find(|d| d.code == Some(NumberOrString::String("E0500".to_string())))
            .unwrap_or_else(|| panic!("no E0500 diagnostic: {diags:?}"));
        let mut lines = d.message.lines();
        assert!(lines.next().is_some_and(|l| !l.starts_with("help:")));
        assert!(
            lines.any(|l| l.starts_with("help: add `#[derive(Clone)]` to 'U'")),
            "help line missing: {:?}",
            d.message
        );
    }

    #[test]
    fn offset_is_inverse_of_position() {
        let src = "fn main() {\n    let x = 1;\n}";
        let idx = LineIndex::new(src);
        for probe in [0usize, 4, 16, 20, src.len()] {
            let pos = idx.position(probe);
            assert_eq!(idx.offset(pos), probe, "roundtrip failed at {probe}");
        }
    }

    #[test]
    fn offset_counts_utf16_and_clamps() {
        let src = "let s = \"Kāra\";";
        let idx = LineIndex::new(src);
        // position (line 0, char 9) is just after the opening quote (byte 9,
        // since "let s = \"" is 9 ASCII bytes).
        assert_eq!(idx.offset(Position::new(0, 9)), 9);
        // A character past the line end clamps to the line's end (EOF here).
        assert_eq!(idx.offset(Position::new(0, 999)), src.len());
        // A line past EOF clamps to the document end.
        assert_eq!(idx.offset(Position::new(50, 0)), src.len());
    }

    #[test]
    fn hover_reports_type_as_kara_code_block() {
        let src = "fn f(a: i64) -> i64 { a }";
        let idx = LineIndex::new(src);
        let body_a = src.rfind('a').unwrap();
        let pos = idx.position(body_a);
        let h = hover(src, pos).expect("expected a hover");
        match h.contents {
            HoverContents::Markup(m) => {
                assert_eq!(m.kind, MarkupKind::Markdown);
                assert_eq!(m.value, "```kara\ni64\n```");
            }
            other => panic!("expected markup hover, got {other:?}"),
        }
        // Ranged to the single-char `a` under the cursor.
        let r = h.range.expect("hover should carry a range");
        assert_eq!(r.start, pos);
    }

    #[test]
    fn hover_none_on_keyword() {
        assert!(hover("fn f() {}", Position::new(0, 0)).is_none());
    }

    #[test]
    fn render_crash_report_matches_shared_renderer() {
        let json = r#"{
            "panic_kind": "index_out_of_bounds",
            "message": "boom",
            "logical_stack": [
                { "function": "f", "file": "a.kara", "line": 1, "column": 1,
                  "effects": [ {"verb":"sends","resource":"Net"}, {"verb":"reads","resource":"Db"} ] }
            ]
        }"#;
        let out = render_crash_report(json).expect("valid crash report");
        assert!(out.contains("panic: index out of bounds"));
        // Effect summary uses the shared compact list form (B-2026-11-24-25).
        assert!(out.contains("reads(Db), sends(Net)"));
        // No ANSI in the LSP surface.
        assert!(!out.contains('\u{1b}'));
    }

    #[test]
    fn render_crash_report_rejects_bad_input() {
        assert!(render_crash_report("{not json").is_err());
        assert!(render_crash_report("[1,2,3]").is_err());
    }

    #[test]
    fn hover_renders_grouped_effect_signature_for_a_function() {
        // Multiple groups so the grouped list rendering is exercised: a
        // resource verb and `panics` (its own bucket), empty Execution omitted.
        let src = "effect resource Db;\nfn save(x: i64) with writes(Db) panics { }\nfn main() { save(1); }";
        let idx = LineIndex::new(src);
        let call = src.rfind("save").unwrap();
        let h = hover(src, idx.position(call)).expect("expected hover");
        match h.contents {
            HoverContents::Markup(m) => {
                assert!(m.value.contains("```kara"));
                // Grouped form: one Markdown list item per non-empty bucket.
                assert!(
                    m.value.contains("**effects:**"),
                    "effects heading missing: {:?}",
                    m.value
                );
                assert!(
                    m.value.contains("- Resource: writes(Db)"),
                    "grouped resource line missing: {:?}",
                    m.value
                );
                assert!(
                    m.value.contains("- Panic: panics"),
                    "grouped panic line missing: {:?}",
                    m.value
                );
            }
            other => panic!("expected markup, got {other:?}"),
        }
    }

    #[test]
    fn hover_renders_pure_effect_signature_inline() {
        // A single-line signature ((pure)/`_`) has no group label, so it stays
        // inline rather than becoming a list.
        // `a + b` is a `panics` atom (B-2026-11-04-29); the wrapping form is pure.
        let src =
            "fn add(a: i64, b: i64) -> i64 { a.wrapping_add(b) }\nfn main() { let _ = add(1, 2); }";
        let idx = LineIndex::new(src);
        let call = src.rfind("add").unwrap();
        let h = hover(src, idx.position(call)).expect("expected hover");
        match h.contents {
            HoverContents::Markup(m) => {
                assert!(
                    m.value.contains("**effects:** (pure)"),
                    "got: {:?}",
                    m.value
                );
            }
            other => panic!("expected markup, got {other:?}"),
        }
    }

    #[test]
    fn definition_ranges_to_the_definition() {
        let src = "fn helper() -> i64 { 1 }\nfn main() { let _ = helper(); }";
        let idx = LineIndex::new(src);
        // the call `helper` is on line 1; find its position
        let call = src.rfind("helper").unwrap();
        let range = definition(src, idx.position(call)).expect("expected a definition range");
        // definition is the item on line 0.
        assert_eq!(range.start, Position::new(0, 0));
        assert!(range.end > range.start);
    }

    #[test]
    fn definition_none_on_prelude() {
        let src = "fn main() { println(\"hi\"); }";
        let idx = LineIndex::new(src);
        let call = src.find("println").unwrap();
        assert!(definition(src, idx.position(call)).is_none());
    }

    #[test]
    fn formatting_replaces_whole_document() {
        let messy = "fn   main( ){let x=1+2;}";
        let edits = formatting(messy).expect("expected format edits");
        assert_eq!(edits.len(), 1, "one full-document replace edit");
        let e = &edits[0];
        assert_eq!(e.range.start, Position::new(0, 0));
        // The replacement is the (changed) formatted text.
        assert_ne!(e.new_text, messy);
        assert!(e.new_text.contains("fn main"));
    }

    #[test]
    fn formatting_already_formatted_yields_no_edits() {
        // Format once, then formatting the result must produce zero edits.
        let formatted = karac::format_source("fn   main(){ }").unwrap();
        assert_eq!(
            formatting(&formatted),
            Some(Vec::new()),
            "already-formatted source needs no edits"
        );
    }

    #[test]
    fn formatting_none_on_parse_error() {
        assert!(formatting("fn main( {").is_none());
    }

    #[test]
    fn references_finds_all_use_sites() {
        let src = "fn g() -> i64 { 1 }\nfn main() -> i64 { g() + g() }";
        let idx = LineIndex::new(src);
        let call = src.find("g()").unwrap();
        let refs = references(src, idx.position(call), false);
        assert_eq!(refs.len(), 2, "two call sites: {refs:?}");
        // Both on line 1 (the `main` body).
        assert!(refs.iter().all(|r| r.start.line == 1));
    }

    #[test]
    fn references_none_off_any_symbol() {
        let src = "   fn main() {}";
        let idx = LineIndex::new(src);
        assert!(references(src, idx.position(0), true).is_empty());
    }

    #[test]
    fn document_symbols_maps_kinds() {
        let src = "struct Point { x: i64 }\nfn area() -> i64 { 0 }\nenum Color { Red }";
        let syms = document_symbols(src);
        let got: Vec<(&str, SymbolKind)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert_eq!(
            got,
            vec![
                ("Point", SymbolKind::STRUCT),
                ("area", SymbolKind::FUNCTION),
                ("Color", SymbolKind::ENUM),
            ]
        );
        // Each symbol's selection range is within its range.
        for s in &syms {
            assert!(s.selection_range.start >= s.range.start);
            assert!(s.selection_range.end <= s.range.end);
        }
    }

    /// B-2026-11-05-3: `.unwrap()` on an ordinary Option offers the rewrite
    /// to `.expect("…")` as a code action (design.md §11), with no
    /// diagnostic; a `weak` read's keeps its quick fix and gets no rewrite.
    #[test]
    #[allow(clippy::mutable_key_type)] // see `code_actions`
    fn unwrap_on_an_option_offers_the_expect_rewrite() {
        let src = "fn main() {\n    let o: Option[i64] = Some(1);\n    println(o.unwrap());\n}\n";
        assert!(diagnostics(src).is_empty(), "{:?}", diagnostics(src));
        let caret = Range::new(Position::new(2, 16), Position::new(2, 16));
        let actions = code_actions(src, &test_uri(), caret);
        assert_eq!(actions.len(), 1, "{actions:?}");
        let CodeActionOrCommand::CodeAction(a) = &actions[0] else {
            panic!("expected a CodeAction");
        };
        assert_eq!(a.title, "Replace `unwrap()` with `expect(\"…\")`");
        assert_eq!(a.kind, Some(CodeActionKind::REFACTOR_REWRITE));
        assert_eq!(a.is_preferred, Some(false));
        let edits = &a.edit.as_ref().unwrap().changes.as_ref().unwrap()[&test_uri()];
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].range,
            Range::new(Position::new(2, 14), Position::new(2, 22))
        );
        assert_eq!(edits[0].new_text, "expect(\"…\")");
        // Away from the call, nothing.
        let away = Range::new(Position::new(1, 0), Position::new(1, 0));
        assert!(code_actions(src, &test_uri(), away).is_empty());
    }

    #[test]
    fn a_weak_read_unwrap_keeps_its_quick_fix_without_the_rewrite() {
        let src = "shared struct P { name: String, mut kids: Vec[C] }\nshared struct C { mut parent: weak P }\nfn main() {\n    let p = P { name: \"r\".to_string(), kids: [] };\n    let c = C { parent: p };\n    p.kids.push(c);\n    println(p.kids[0].parent.unwrap().name);\n}\n";
        let titles: Vec<String> = code_actions(src, &test_uri(), full_range())
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) => Some(a.title),
                CodeActionOrCommand::Command(_) => None,
            })
            .collect();
        assert!(
            titles.contains(
                &"Replace `unwrap()` with `expect(\"the referent is alive\")`".to_string()
            ),
            "{titles:?}"
        );
        assert!(
            !titles.iter().any(|t| t.ends_with("`expect(\"…\")`")),
            "{titles:?}"
        );
    }
    /// Go-to-definition reaches the names the typechecker resolves: a method
    /// call's, a field access's (`self.name` too) and a library method's;
    /// hover on a `let` binding's own name gives its type, and on a method's
    /// name its declaration (B-2026-11-07-45).
    #[test]
    fn definition_and_hover_reach_members_and_bindings() {
        let src = "struct User { name: String, age: i64 }\n\nimpl User {\n    fn greet(self) -> String {\n        f\"hi {self.name}\"\n    }\n}\n\nfn total(xs: Vec[i64]) -> i64 {\n    xs.iter().sum()\n}\n\nfn main() {\n    let v = [1, 2, 3].to_vec();\n    let u = User { name: \"a\".to_string(), age: 3 };\n    let t = total(v);\n    println(u.greet());\n    println(f\"{u.age + t}\");\n}\n";
        let idx = LineIndex::new(src);
        let at = |needle: &str, nth_from_end: bool| {
            let o = if nth_from_end {
                src.rfind(needle)
            } else {
                src.find(needle)
            };
            idx.position(o.unwrap())
        };
        let same_doc = |pos| match definition_site(src, pos) {
            Some((None, r)) => r,
            other => panic!("expected a definition in the buffer, got {other:?}"),
        };
        // `greet` in `u.greet()` -> `fn greet` on line 3.
        let r = same_doc(at("greet()", true));
        assert_eq!((r.start.line, r.start.character), (3, 7));
        // `age` in `u.age` -> the field on line 0.
        let r = same_doc(at("age + t", true));
        assert_eq!((r.start.line, r.start.character), (0, 28));
        // `name` in `self.name` -> the field on line 0.
        let self_name = src.find("self.name").unwrap() + "self.".len();
        let r = same_doc(idx.position(self_name));
        assert_eq!((r.start.line, r.start.character), (0, 14));
        // `iter` in `xs.iter()` -> a library file.
        match definition_site(src, at("iter()", false)) {
            Some((Some(uri), _)) => {
                let path = file_path(&uri).expect("a file URI");
                let text = std::fs::read_to_string(&path).expect("library copy written");
                assert!(text.contains("fn iter"), "{path:?}");
            }
            other => panic!("expected a library definition, got {other:?}"),
        }
        let show = |pos| match hover(src, pos).map(|h| h.contents) {
            Some(HoverContents::Markup(m)) => m.value,
            other => panic!("expected markup, got {other:?}"),
        };
        // `t` in `let t = total(v);` -> `i64`.
        let let_t = src.find("let t").unwrap() + "let ".len();
        assert!(show(idx.position(let_t)).contains("i64"));
        // `greet` -> its declaration, not the call's `String`.
        let h = show(at("greet()", true));
        assert!(h.contains("fn greet(self) -> String"), "{h}");
    }

    /// design.md § Language server: a diagnostic's `code` is its catalogue
    /// code, or its phase when it has none (tooling sentence map, line
    /// 7519).
    #[test]
    fn diagnostic_code_falls_back_to_the_phase() {
        let raw = |code: Option<&str>| karac::PlaygroundDiagnostic {
            phase: "resolve",
            severity: "error",
            message: "m".to_string(),
            code: code.map(str::to_string),
            help: Vec::new(),
            line: 1,
            column: 1,
            offset: 0,
            length: 2,
            fixes: Vec::new(),
        };
        let out = to_lsp("fn f() {}", vec![raw(None), raw(Some("E0100"))]);
        assert_eq!(
            out[0].0.code,
            Some(NumberOrString::String("resolve".to_string()))
        );
        assert_eq!(
            out[1].0.code,
            Some(NumberOrString::String("E0100".to_string()))
        );
    }
}
