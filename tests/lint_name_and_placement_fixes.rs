//! Diagnostics, round two of the determined-edit rule: a lint name
//! within did-you-mean distance of a registered one is a typo of it,
//! so the unknown-lint warning names the candidate and `karac fix`
//! renames it (a far name keeps the registry advice and no edit, as an
//! `#[allow(removed_lint)]` from older code must keep building), and
//! the CLI flag warning names the candidate too. An attribute that
//! does nothing where it is written — `#[panic_handler]` on a type,
//! `#[deprecated]` on an `impl` block — is deleted by the fix, as on a
//! field; `#[panic_handler(...)]` loses its arguments. A module-level
//! `#![derive]` carries the move as a hint but no edit: which item it
//! belongs on is the author's call.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn karac(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

struct Mended {
    diags: Vec<serde_json::Value>,
    text: String,
    clean: bool,
    after: String,
    out: String,
}

fn mend(name: &str, src: &str) -> Mended {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("karac-lint-typo-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    let (_, first, _) = karac(&dir, &["check", "--output=json", "cell.kara"]);
    let json: serde_json::Value = serde_json::from_str(&first).expect("one JSON document");
    let diags = json["diagnostics"].as_array().unwrap().clone();
    karac(&dir, &["fix", "cell.kara"]);
    let text = std::fs::read_to_string(&file).unwrap();
    let (_, after, after_err) = karac(&dir, &["check", "--output=json", "cell.kara"]);
    let clean = serde_json::from_str::<serde_json::Value>(&after)
        .ok()
        .and_then(|j| j["diagnostics"].as_array().map(|d| d.is_empty()))
        .unwrap_or(false);
    let (_, out, _) = karac(&dir, &["__mir-run", "cell.kara"]);
    let _ = std::fs::remove_dir_all(&dir);
    Mended {
        diags,
        text,
        clean,
        after: format!("{after}{after_err}"),
        out,
    }
}

fn assert_mended(m: &Mended, fixed: &str, out: &str) {
    assert_eq!(m.text, fixed);
    assert!(m.clean, "the fixed text does not check clean:\n{}", m.after);
    assert_eq!(m.out, out);
}

#[test]
fn a_mistyped_lint_name_is_renamed_by_the_fix() {
    let m = mend("lint", "#[allow(deprecatd)]\nfn main() { println(1); }\n");
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "W0244");
    assert!(
        m.diags[0]["message"].as_str().unwrap().contains(
            "unknown lint name `deprecatd` in lint-level attribute; did you mean `deprecated`?"
        ),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.diags[0]["replacement"]["text"], "deprecated");
    assert_mended(
        &m,
        "#[allow(deprecated)]\nfn main() { println(1); }\n",
        "1\n",
    );
}

#[test]
fn a_far_lint_name_keeps_the_registry_advice_and_no_edit() {
    let m = mend(
        "farlint",
        "#[allow(nope_lint)]\nfn main() { println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("check the lint registry"),
        "{:?}",
        m.diags[0]
    );
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.text, "#[allow(nope_lint)]\nfn main() { println(1); }\n");
}

#[test]
fn a_mistyped_cli_lint_flag_names_the_candidate() {
    let dir: PathBuf = std::env::temp_dir().join(format!("karac-lint-flag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cell.kara"), "fn main() { println(1); }\n").unwrap();
    let (_, _, err) = karac(&dir, &["check", "-A", "deprecatd", "cell.kara"]);
    assert!(
        err.contains("`-A deprecatd` names no lint the compiler knows; did you mean `deprecated`?"),
        "{err}"
    );
    let (_, _, err) = karac(&dir, &["check", "-A", "frobnicate", "cell.kara"]);
    assert!(err.contains("names no lint the compiler knows;"), "{err}");
    assert!(!err.contains("did you mean"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn panic_handler_arguments_are_stripped_by_the_fix() {
    let m = mend(
        "panicargs",
        "#[panic_handler(always)]\nfn handler(info: PanicInfo) {}\n\nfn main() { println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E_PANIC_HANDLER");
    assert_mended(
        &m,
        "#[panic_handler]\nfn handler(info: PanicInfo) {}\n\nfn main() { println(1); }\n",
        "1\n",
    );
}

#[test]
fn a_panic_handler_marker_on_a_type_is_deleted_by_the_fix() {
    let m = mend(
        "panicstruct",
        "#[panic_handler]\nstruct P { x: i64 }\n\nfn main() { println(P { x: 5 }.x); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E_PANIC_HANDLER");
    assert_mended(
        &m,
        "\nstruct P { x: i64 }\n\nfn main() { println(P { x: 5 }.x); }\n",
        "5\n",
    );
}

#[test]
fn a_deprecated_marker_on_an_impl_block_is_deleted_by_the_fix() {
    let m = mend(
        "depimpl",
        "struct P { x: i64 }\n\n#[deprecated]\nimpl P {\n    fn get(self) -> i64 { self.x }\n}\n\nfn main() { println(P { x: 7 }.get()); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E_DEPRECATED_ON_IMPL");
    assert_mended(
        &m,
        "struct P { x: i64 }\n\n\nimpl P {\n    fn get(self) -> i64 { self.x }\n}\n\nfn main() { println(P { x: 7 }.get()); }\n",
        "7\n",
    );
}

#[test]
fn a_module_level_derive_carries_the_move_as_a_hint_and_no_edit() {
    let m = mend(
        "inner",
        "#![derive(Clone)]\nstruct P { x: i64 }\n\nfn main() { println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    let hints = m.diags[0]["hints"].as_array().expect("hints");
    assert!(
        hints.iter().any(|h| h["description"]
            .as_str()
            .unwrap_or("")
            .contains("write `#[derive]` on the struct or enum it applies to")),
        "{:?}",
        m.diags[0]
    );
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(
        m.text,
        "#![derive(Clone)]\nstruct P { x: i64 }\n\nfn main() { println(1); }\n"
    );
}
