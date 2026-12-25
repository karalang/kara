//! Round six of the determined-edit rule: a where-clause type
//! parameter or an associated-type binding within did-you-mean
//! distance of a name the context declares is that name mistyped,
//! so the diagnostic names the candidate and `karac fix` renames
//! it. A far name keeps the bare error and no edit.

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
        std::env::temp_dir().join(format!("karac-where-typo-{name}-{}", std::process::id()));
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
fn a_mistyped_where_parameter_names_the_candidate() {
    let m = mend(
        "whereparam",
        "fn dup[Value](x: own Value) -> Value where Valu: Clone { x }\n\nfn main() { println(dup(7)); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(m.diags[0]["message"]
        .as_str()
        .unwrap()
        .contains("did you mean 'Value'?"));
    assert!(m.text.contains("where Valu:"), "help-only: {}", m.text);
}

#[test]
fn a_far_where_parameter_keeps_the_bare_error_and_no_edit() {
    let src = "fn dup[Value](x: own Value) -> Value where Zebra: Clone { x }\n\nfn main() { println(dup(7)); }\n";
    let m = mend("farwhereparam", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_mistyped_assoc_binding_names_the_candidate() {
    let m = mend(
        "assocbind",
        "fn first[I: Iterator[Itm = i64]](it: I) -> i64 { 1 }\n\nfn main() { println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E_UNKNOWN_ASSOC_TYPE_BINDING");
    assert!(m.diags[0]["message"]
        .as_str()
        .unwrap()
        .contains("did you mean `Item`?"));
    assert!(m.text.contains("Itm = i64"), "help-only: {}", m.text);
}

#[test]
fn a_far_assoc_binding_keeps_the_bare_error_and_no_edit() {
    let src =
        "fn first[I: Iterator[Zebra = i64]](it: I) -> i64 { 1 }\n\nfn main() { println(1); }\n";
    let m = mend("farassocbind", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.text, src);
}

#[test]
fn bound_or_competing_assoc_typos_get_no_machine_rename() {
    let src = "fn first[I: Iterator[Item = i64, Itm = bool]](it: I) -> i64 { 1 }\n\nfn main() { println(1); }\n";
    let m = mend("assocbound", src);
    assert_eq!(m.text, src);
    let src = "fn first[I: Iterator[Itm = i64, Ite = bool]](it: I) -> i64 { 1 }\n\nfn main() { println(1); }\n";
    let m = mend("assoccompeting", src);
    assert_eq!(m.text, src);
}

#[test]
fn repeated_and_explicit_where_assoc_typos_get_no_rename() {
    let src = "fn first[I: Iterator[Itm = i64, Itm = bool]](it: I) -> i64 { 1 }\n\nfn main() { println(1); }\n";
    assert_eq!(mend("assocrepeat", src).text, src);
    let src = "fn first[I: Iterator[Itm = bool]](it: I) -> i64 where I.Item = i64 { 1 }\n\nfn main() { println(1); }\n";
    assert_eq!(mend("assocexplicit", src).text, src);
}

#[test]
fn raw_where_and_assoc_typos_get_no_machine_rename() {
    let src = "fn dup[Value](x: own Value) -> Value where r#Valu: Clone { x }\n\nfn main() { println(dup(7)); }\n";
    assert_eq!(mend("rawwhereparam", src).text, src);
    let src =
        "fn first[I: Iterator[r#Itm = i64]](it: I) -> i64 { 1 }\n\nfn main() { println(1); }\n";
    assert_eq!(mend("rawassocbind", src).text, src);
}
