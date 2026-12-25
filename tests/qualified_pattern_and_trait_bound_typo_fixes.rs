//! Round five of the determined-edit rule: a qualified pattern
//! variant or a trait bound within did-you-mean distance of a name
//! the context declares is that name mistyped, so the diagnostic
//! names the candidate and `karac fix` renames it. A far name keeps
//! the bare error and no edit.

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
        std::env::temp_dir().join(format!("karac-bound-typo-{name}-{}", std::process::id()));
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
fn a_mistyped_qualified_pattern_variant_names_the_candidate() {
    let m = mend(
        "qualpat",
        "enum E { Alpha, Beta }\n\nfn main() { let e = E.Alpha; match e { E.Alpa => println(1), E.Beta => println(2) } }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E0273");
    assert!(m.diags[0]["message"]
        .as_str()
        .unwrap()
        .contains("did you mean `Alpha`?"));
    assert!(
        m.text.contains("E.Alpa"),
        "pattern rename is help-only: {}",
        m.text
    );
}

#[test]
fn a_far_qualified_pattern_variant_keeps_the_bare_error() {
    let src = "enum E { Alpha, Beta }\n\nfn main() { let e = E.Alpha; match e { E.Zebra => println(1), E.Beta => println(2) } }\n";
    let m = mend("farqualpat", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_mistyped_inline_trait_bound_is_renamed_by_the_fix() {
    let m = mend(
        "inlinebound",
        "fn dup[T: Clon](x: own T) -> T { x }\n\nfn main() { println(dup(7)); }\n",
    );
    let unknown = m
        .diags
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|s| s.contains("unknown trait"))
        })
        .expect("unknown trait");
    assert_eq!(unknown["replacement"]["text"], "Clone");
    assert_mended(
        &m,
        "fn dup[T: Clone](x: own T) -> T { x }\n\nfn main() { println(dup(7)); }\n",
        "7\n",
    );
}

#[test]
fn a_mistyped_where_clause_trait_bound_is_renamed_by_the_fix() {
    let m = mend(
        "wherebound",
        "fn dup[T](x: own T) -> T where T: Clon { x }\n\nfn main() { println(dup(7)); }\n",
    );
    let unknown = m
        .diags
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|s| s.contains("unknown trait"))
        })
        .expect("unknown trait");
    assert_eq!(unknown["replacement"]["text"], "Clone");
    assert_mended(
        &m,
        "fn dup[T](x: own T) -> T where T: Clone { x }\n\nfn main() { println(dup(7)); }\n",
        "7\n",
    );
}

#[test]
fn a_mistyped_user_trait_bound_is_renamed_by_the_fix() {
    let m = mend(
        "userbound",
        "trait Greeter { fn greet(self) -> i64; }\n\nfn show[T: Greter](x: T) -> i64 { x.greet() }\n\nstruct P { x: i64 }\n\nimpl Greeter for P { fn greet(self) -> i64 { self.x } }\n\nfn main() { println(show(P { x: 7 })); }\n",
    );
    let unknown = m
        .diags
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|s| s.contains("unknown trait"))
        })
        .expect("unknown trait");
    assert_eq!(unknown["replacement"]["text"], "Greeter");
    assert_mended(
        &m,
        "trait Greeter { fn greet(self) -> i64; }\n\nfn show[T: Greeter](x: T) -> i64 { x.greet() }\n\nstruct P { x: i64 }\n\nimpl Greeter for P { fn greet(self) -> i64 { self.x } }\n\nfn main() { println(show(P { x: 7 })); }\n",
        "7\n",
    );
}

#[test]
fn a_far_trait_bound_keeps_the_bare_error_and_no_edit() {
    let src = "fn dup[T: Zebra](x: own T) -> T { x }\n\nfn main() { println(dup(7)); }\n";
    let m = mend("farbound", src);
    let unknown = m
        .diags
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|s| s.contains("unknown trait"))
        })
        .expect("unknown trait");
    assert!(
        unknown.get("replacement").is_none_or(|r| r.is_null()),
        "{unknown:?}"
    );
    assert_eq!(m.text, src);
}

#[test]
fn qualified_payload_and_covered_variants_get_no_machine_rename() {
    let src = "enum E { Alpha(i64), Beta }\n\nfn main() { let e = E.Alpha(7); match e { E.Alpa => println(1), E.Beta => println(2) } }\n";
    let m = mend("qpayload", src);
    assert_eq!(m.text, src);
    let src = "enum E { Alpha, Beta }\n\nfn main() { let e = E.Beta; match e { E.Alpha => println(1), E.Alpa => println(2), E.Beta => println(3) } }\n";
    let m = mend("qcovered", src);
    assert!(!m.text.contains("E.Alpha => println(2)"), "{}", m.text);
}

#[test]
fn raw_trait_bounds_get_no_machine_rename() {
    let src = "fn dup[T: r#Clon](x: T) -> i64 { 1 }\n\nfn main() { println(1); }\n";
    assert_eq!(mend("rawinlinebound", src).text, src);
    let src = "fn dup[T](x: T) -> i64 where T: r#Clon { 1 }\n\nfn main() { println(1); }\n";
    assert_eq!(mend("rawwherebound", src).text, src);
}
