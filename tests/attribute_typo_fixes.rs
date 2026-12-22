//! Diagnostics: an attribute name within did-you-mean distance of a
//! recognised one is a typo of it, so `E_UNKNOWN_ATTRIBUTE` names the
//! candidate and carries a machine-applicable rename of that path
//! segment alone (the arguments stay as written), as the `serde` key
//! check already did. A far name keeps the diagnostic-hint advice and
//! no edit, since renaming or deleting it would guess the intent. The
//! same determined-edit rule covers a `karac::` member typo, a derive
//! argument the help says to drop, and a `#[default]` where it does
//! nothing.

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
    /// The first check's JSON diagnostics.
    diags: Vec<serde_json::Value>,
    /// The text `karac fix` leaves.
    text: String,
    /// Whether that text checks with no diagnostic at all.
    clean: bool,
    /// The fixed check's output, for failure messages.
    after: String,
    /// What the fixed text prints under the MIR interpreter.
    out: String,
}

fn mend(name: &str, src: &str) -> Mended {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("karac-attr-typo-{name}-{}", std::process::id()));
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
fn a_mistyped_attribute_name_is_renamed_and_its_arguments_kept() {
    let m = mend(
        "deriv",
        "#[deriv(Clone)]\nstruct P { x: i64 }\n\nfn main() {\n    let p = P { x: 7 };\n    println(p.clone().x);\n}\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E_UNKNOWN_ATTRIBUTE");
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("unknown attribute `deriv` — did you mean `#[derive]`?"),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.diags[0]["replacement"]["text"], "derive");
    assert_mended(
        &m,
        "#[derive(Clone)]\nstruct P { x: i64 }\n\nfn main() {\n    let p = P { x: 7 };\n    println(p.clone().x);\n}\n",
        "7\n",
    );
}

#[test]
fn a_spaced_mistyped_attribute_renames_only_the_name() {
    let m = mend(
        "spaced",
        "#[ mustuse ]\nfn get() -> i64 { 7 }\n\nfn main() { println(get()); }\n",
    );
    assert_mended(
        &m,
        "#[ must_use ]\nfn get() -> i64 { 7 }\n\nfn main() { println(get()); }\n",
        "7\n",
    );
}

#[test]
fn a_far_unknown_attribute_keeps_the_hint_advice_and_no_edit() {
    let m = mend("far", "#[frobnicate]\nfn main() { println(1); }\n");
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("write `#[diagnostic::frobnicate]`"),
        "{:?}",
        m.diags[0]
    );
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    // Nothing to apply: the text is untouched.
    assert_eq!(m.text, "#[frobnicate]\nfn main() { println(1); }\n");
}

#[test]
fn a_mistyped_karac_member_is_renamed() {
    let m = mend(
        "karacns",
        "struct P { #[karac::prot] x: i64 }\n\nfn main() { println(P { x: 3 }.x); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("did you mean `#[karac::proto]`?"),
        "{:?}",
        m.diags[0]
    );
    assert_mended(
        &m,
        "struct P { #[karac::proto] x: i64 }\n\nfn main() { println(P { x: 3 }.x); }\n",
        "3\n",
    );
}

#[test]
fn a_derive_argument_the_help_drops_is_stripped_by_the_fix() {
    let m = mend(
        "derivearg",
        "#[derive(PartialEq, Eq(all_fields), Display(snake_case))]\nstruct P { x: i64 }\n\nfn main() { println(P { x: 1 } == P { x: 1 }); }\n",
    );
    assert_eq!(m.diags.len(), 2, "{:?}", m.diags);
    assert_mended(
        &m,
        "#[derive(PartialEq, Eq, Display)]\nstruct P { x: i64 }\n\nfn main() { println(P { x: 1 } == P { x: 1 }); }\n",
        "true\n",
    );
}

#[test]
fn a_default_marker_where_it_does_nothing_is_deleted_by_the_fix() {
    let m = mend(
        "defpos",
        "#[default]\nstruct P { x: i64 }\n\nfn main() { println(P { x: 5 }.x); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E_DEFAULT_ATTRIBUTE_INVALID_POSITION");
    assert_mended(
        &m,
        "\nstruct P { x: i64 }\n\nfn main() { println(P { x: 5 }.x); }\n",
        "5\n",
    );
}
