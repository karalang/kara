//! Round four of the determined-edit rule: a pattern variant, an
//! argument label, or a trait-impl method within did-you-mean
//! distance of the name the context declares is that name mistyped,
//! so the diagnostic names the candidate and `karac fix` renames it
//! (the trait method names it only: `Function` has no name span to
//! anchor a rename). A label that exactly names another parameter is
//! a reordering attempt and keeps the bare error, as does a trait
//! method whose candidate the impl already holds.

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
        std::env::temp_dir().join(format!("karac-name-typo-{name}-{}", std::process::id()));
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
fn a_mistyped_pattern_variant_names_the_candidate() {
    let m = mend(
        "patvariant",
        "enum E { Alpha, Beta }\n\nfn main() { let e = E.Alpha; match e { Alpa => println(1), Beta => println(2) } }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E0273");
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("did you mean `Alpha`?"),
        "{:?}",
        m.diags[0]
    );
    assert!(
        m.text.contains("Alpa =>"),
        "pattern rename is help-only: {}",
        m.text
    );
}

#[test]
fn a_far_pattern_variant_keeps_the_bare_error_and_no_edit() {
    let src = "enum E { Alpha, Beta }\n\nfn main() { let e = E.Alpha; match e { Zebra => println(1), Beta => println(2) } }\n";
    let m = mend("farpatvariant", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_mistyped_argument_label_is_renamed_by_the_fix() {
    let m = mend(
        "label",
        "fn connect(port: i64) -> i64 { port }\n\nfn main() { println(connect(prot: 7)); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E0215");
    assert_eq!(m.diags[0]["replacement"]["text"], "port");
    assert_mended(
        &m,
        "fn connect(port: i64) -> i64 { port }\n\nfn main() { println(connect(port: 7)); }\n",
        "7\n",
    );
}

#[test]
fn a_reordered_label_is_not_renamed() {
    let src = "fn connect(port: i64, host: i64) -> i64 { port + host }\n\nfn main() { println(connect(host: 1, port: 2)); }\n";
    let m = mend("reorder", src);
    assert!(!m.diags.is_empty(), "{:?}", m.diags);
    assert!(
        m.diags
            .iter()
            .all(|d| d.get("replacement").is_none_or(|r| r.is_null())),
        "{:?}",
        m.diags
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_mistyped_trait_impl_method_names_the_candidate() {
    // No rename fix: `Function` carries no name span to anchor it.
    let src = "trait Greeter { fn greet(self) -> i64; }\n\nstruct P { x: i64 }\n\nimpl Greeter for P { fn gret(self) -> i64 { self.x } }\n\nfn main() { println(P { x: 7 }.greet()); }\n";
    let m = mend("traitmethod", src);
    let extra = m
        .diags
        .iter()
        .find(|d| d["code"] == "E0204")
        .expect("not a member");
    assert!(
        extra["message"]
            .as_str()
            .unwrap()
            .contains("did you mean 'greet'?"),
        "{extra:?}"
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_trait_candidate_already_held_is_not_offered() {
    let src = "trait Greeter { fn greet(self) -> i64; }\n\nstruct P { x: i64 }\n\nimpl Greeter for P {\n    fn greet(self) -> i64 { self.x }\n    fn gret(self) -> i64 { self.x }\n}\n\nfn main() { println(P { x: 7 }.greet()); }\n";
    let m = mend("traitduplicate", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("move it to an inherent `impl P`"),
        "{:?}",
        m.diags[0]
    );
    // And that move is the fix the diagnostic already carried.
    assert_mended(
        &m,
        "trait Greeter { fn greet(self) -> i64; }\n\nstruct P { x: i64 }\n\nimpl Greeter for P {\n    fn greet(self) -> i64 { self.x }\n}\n\nimpl P {\n    fn gret(self) -> i64 { self.x }\n}\n\nfn main() { println(P { x: 7 }.greet()); }\n",
        "7\n",
    );
}

#[test]
fn payload_and_covered_variants_get_no_machine_rename() {
    let src = "enum E { Alpha(i64), Beta }\n\nfn main() { let e = E.Alpha(7); match e { Alpa => println(1), Beta => println(2) } }\n";
    let m = mend("payloadpattern", src);
    assert_eq!(m.text, src);
    let src = "enum E { Alpha, Beta }\n\nfn main() { let e = E.Beta; match e { Alpha => println(1), Alpa => println(2), Beta => println(3) } }\n";
    let m = mend("coveredpattern", src);
    assert_eq!(m.text, src);
}

#[test]
fn later_arm_and_competing_pattern_typos_get_no_rename() {
    let src = "enum E { Alpha, Beta }\n\nfn main() { let e = E.Beta; match e { Alpa => println(1), Alpha => println(2), Beta => println(3) } }\n";
    assert_eq!(mend("laterarm", src).text, src);
    let src = "enum E { Alpha, Beta }\n\nfn main() { let e = E.Beta; match e { Alpa => println(1), Alph => println(2), Beta => println(3) } }\n";
    assert_eq!(mend("twotypos", src).text, src);
}

#[test]
fn a_raw_argument_label_gets_no_machine_rename() {
    let src = "fn f(value: i64) -> i64 { value }\n\nfn main() { println(f(r#valu: 7)); }\n";
    assert_eq!(mend("rawlabel", src).text, src);
}
