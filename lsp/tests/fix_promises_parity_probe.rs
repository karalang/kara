//! The editor's quick fixes against `karac fix` over the fix_promises
//! cells (conformance/fix_promises): every quick fix offered, applied round
//! after round, must give the text `karac fix` writes. Ignored: it runs the
//! `karac` at `KARAC` (default target/release/karac).
//! `cargo test -p kara-lsp --test fix_promises_parity_probe -- --ignored --nocapture`
//! The one difference at 2026-12-03 is B-2026-12-03-97.

#![allow(clippy::mutable_key_type)]
use kara_lsp::analysis;
use lsp_types::{CodeActionOrCommand, Position, Range, TextEdit};
use std::str::FromStr;

fn apply(text: &str, edits: &[TextEdit]) -> Option<String> {
    let index = analysis::LineIndex::new(text);
    let mut spans: Vec<(usize, usize, String)> = edits
        .iter()
        .map(|e| {
            (
                index.offset(e.range.start),
                index.offset(e.range.end),
                e.new_text.clone(),
            )
        })
        .collect();
    spans.sort_by_key(|a| std::cmp::Reverse(a.0));
    for w in spans.windows(2) {
        if w[1].1 > w[0].0 {
            return None;
        }
    }
    let mut out = text.to_string();
    for (a, b, t) in spans {
        out.replace_range(a..b, &t);
    }
    Some(out)
}

#[test]
#[ignore]
fn fix_promises_quick_fixes_write_what_karac_fix_writes() {
    let root = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conformance/fix_promises"
    ));
    let karac = std::env::var("KARAC").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../target/release/karac").to_string()
    });
    let mut cells: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .flat_map(|d| {
            std::fs::read_dir(d.path())
                .unwrap()
                .flatten()
                .map(|e| e.path())
        })
        .filter(|p| p.extension().is_some_and(|e| e == "kara"))
        .collect();
    cells.sort();
    let (mut same, mut diff) = (0, 0);
    for cell in cells {
        let mut src = std::fs::read_to_string(&cell).unwrap();
        let flags: Vec<String> = src
            .lines()
            .take_while(|l| l.starts_with("//"))
            .filter_map(|l| l.strip_prefix("// flags:"))
            .flat_map(|f| {
                f.split_whitespace()
                    .filter(|w| *w != "-W")
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect();
        if !flags.is_empty() {
            let attrs: String = flags.iter().map(|f| format!("#![warn({f})]\n")).collect();
            src = format!("{attrs}{src}");
        }
        let dir = std::env::temp_dir().join(format!(
            "kara-fixdiff-{}-{}",
            std::process::id(),
            cell.file_stem().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("main.kara");
        std::fs::write(&p, &src).unwrap();
        let o = std::process::Command::new(&karac)
            .arg("fix")
            .arg(&p)
            .output()
            .unwrap();
        let cli = std::fs::read_to_string(&p).unwrap();
        // The editor: apply every offered quick fix, round after round.
        let uri = lsp_types::Uri::from_str(&format!("file://{}", p.display())).unwrap();
        let mut text = src.clone();
        let mut rounds = 0;
        let mut note = String::new();
        loop {
            let acts = analysis::code_actions(
                &text,
                &uri,
                Range::new(Position::new(0, 0), Position::new(99999, 0)),
            );
            let mut edits = Vec::new();
            for a in acts {
                let CodeActionOrCommand::CodeAction(a) = a else {
                    continue;
                };
                if a.kind != Some(lsp_types::CodeActionKind::QUICKFIX) {
                    continue;
                }
                for (_, e) in a.edit.unwrap().changes.unwrap() {
                    edits.extend(e);
                }
            }
            if edits.is_empty() || rounds == 6 {
                break;
            }
            match apply(&text, &edits) {
                Some(t) => {
                    if t == text {
                        break;
                    }
                    text = t;
                }
                None => {
                    note = "OVERLAP".into();
                    break;
                }
            }
            rounds += 1;
        }
        let rel = cell.strip_prefix(root).unwrap().display().to_string();
        if text == cli {
            same += 1;
            eprintln!("SAME {rel} rounds={rounds}");
        } else {
            diff += 1;
            eprintln!(
                "DIFF {rel} rounds={rounds} {note} cli_ok={}\n--- cli\n{cli}\n--- lsp\n{text}",
                o.status.success()
            );
        }
    }
    eprintln!("TOTAL same={same} diff={diff}");
    assert!(same > 0, "no cell ran");
}
