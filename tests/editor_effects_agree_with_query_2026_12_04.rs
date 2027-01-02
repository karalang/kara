//! Hover and inlay hints show a function's effects as `karac query effects`
//! lists them since B-2026-12-04-5 split `declared_effects` from
//! `inferred_effects`:
//!
//! - inlay hint: a private function without a clause shows its inferred
//!   set, which is query's `inferred_effects`;
//! - hover on a function with a clause: the clause (query's
//!   `declared_effects`), and below it the body's set (query's
//!   `inferred_effects`) when the clause declares more than the body does;
//! - hover on a function without a clause: its inferred set alone.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const SRC: &str = "effect resource R0;
pub fn wide() with reads(R0) suspends { }
pub fn exact() with reads(R0) suspends { wide(); }
fn quiet() { wide(); }
fn main() { quiet(); exact(); }
";

static NEXT: AtomicUsize = AtomicUsize::new(0);

// Each query owns its file. Otherwise another parallel test may truncate
// e.kara while the child is reading it and silently query an empty program.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "karac-editor-effects-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create {}: {e}", path.display()),
            }
        }
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `karac query effects` for one function: (inferred, declared) JSON text.
fn query(function: &str) -> (String, String) {
    let dir = ScratchDir::new();
    fs::write(dir.0.join("e.kara"), SRC).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["query", "effects", "e.kara"])
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let all = String::from_utf8(out.stdout).unwrap();
    let at = all
        .find(&format!("{{\"function\":\"{function}\""))
        .unwrap_or_else(|| panic!("{function} in {all}"));
    let e = &all[at..];
    let inf = &e[e.find("\"inferred_effects\":").unwrap() + 19..];
    let inf = &inf[..inf.find("],\"declared_effects\"").unwrap() + 1];
    let dec = &e[e.find("\"declared_effects\":").unwrap() + 19..];
    let dec = &dec[..dec.find("{\"function\"").unwrap_or(dec.len())];
    (inf.to_string(), dec.to_string())
}

fn hover_on(needle: &str) -> karac::HoverInfo {
    let at = SRC.find(needle).unwrap() + 1;
    karac::hover_at(SRC, at).unwrap_or_else(|| panic!("hover on {needle}"))
}

#[test]
fn hover_on_a_clause_wider_than_its_body_shows_both() {
    let (inf, dec) = query("wide");
    assert_eq!(inf, "[]");
    assert!(
        dec.contains("\"suspends\"") && dec.contains("\"reads\""),
        "{dec}"
    );
    let h = hover_on("wide() with");
    let sig = h.effect_signature_grouped.unwrap();
    assert!(
        sig.contains("reads(R0)") && sig.contains("suspends"),
        "{sig}"
    );
    assert_eq!(h.body_effects_grouped.as_deref(), Some("(pure)"));
}

#[test]
fn hover_on_a_clause_the_body_fills_shows_the_clause_alone() {
    let (inf, _) = query("exact");
    assert!(
        inf.contains("\"reads\"") && inf.contains("\"suspends\""),
        "{inf}"
    );
    let h = hover_on("exact() with");
    let sig = h.effect_signature_grouped.unwrap();
    assert!(
        sig.contains("reads(R0)") && sig.contains("suspends"),
        "{sig}"
    );
    assert_eq!(h.body_effects_grouped, None);
}

#[test]
fn a_private_function_shows_its_inferred_set_in_hover_and_hint() {
    let (inf, dec) = query("quiet");
    // A call is charged the callee's clause.
    assert!(
        inf.contains("\"reads\"") && inf.contains("\"suspends\""),
        "{inf}"
    );
    assert!(!dec.contains("\"verb\""), "no clause: {dec}");
    let h = hover_on("quiet() {");
    let sig = h.effect_signature_grouped.unwrap();
    assert!(
        sig.contains("reads(R0)") && sig.contains("suspends"),
        "{sig}"
    );
    assert_eq!(h.body_effects_grouped, None);
    let mut c = karac::DocumentChecker::new();
    c.full(SRC);
    let hints: Vec<&str> = c
        .inlay_hints()
        .iter()
        .filter(|h| h.label.starts_with("with "))
        .map(|h| h.label.as_str())
        .collect();
    assert!(!hints.is_empty(), "no effect hint at all");
    let quiet_end = SRC.find("fn quiet()").unwrap() + "fn quiet()".len();
    let quiet = c
        .inlay_hints()
        .iter()
        .find(|h| h.offset == quiet_end)
        .expect("a hint after quiet's signature");
    assert!(
        quiet.label.contains("reads(R0)") && quiet.label.contains("suspends"),
        "{}",
        quiet.label
    );
}
