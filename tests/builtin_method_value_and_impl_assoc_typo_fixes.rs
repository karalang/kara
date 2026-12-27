//! Round seven: a built-in type's method named as a value within
//! did-you-mean distance of a native method (`i64.abss`) is that
//! method mistyped, so the diagnostic names it and `karac fix`
//! renames it, instead of reporting a missing constant. An impl
//! associated type close to one the trait declares names the
//! candidate (no rename fix: the binding has no name span), unless
//! the impl already binds that name.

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
        std::env::temp_dir().join(format!("karac-builtin-typo-{name}-{}", std::process::id()));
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

#[test]
fn a_mistyped_builtin_method_value_is_renamed_by_the_fix() {
    let m = mend(
        "builtinval",
        "fn main() { let g = i64.abss; println(g(-7)); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("did you mean `i64.abs`?"),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.diags[0]["replacement"]["text"], "abs");
    assert_eq!(m.text, "fn main() { let g = i64.abs; println(g(-7)); }\n");
    assert!(m.clean, "the fixed text does not check clean:\n{}", m.after);
    assert_eq!(m.out, "7\n");
}

#[test]
fn a_far_primitive_member_keeps_the_constants_list_and_no_edit() {
    let src = "fn main() { println(i64.ZZZZ); }\n";
    let m = mend("farprimitive", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("its constants are MAX, MIN, BITS"),
        "{:?}",
        m.diags[0]
    );
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_mistyped_impl_assoc_type_names_the_candidate() {
    let src = "struct Counter { n: i64 }\n\nimpl Iterator for Counter {\n    type Itm = i64;\n    fn next(mut ref self) -> Option[i64] { None }\n}\n\nfn main() { println(1); }\n";
    let m = mend("implassoc", src);
    let extra = m
        .diags
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|s| s.contains("defines associated type 'Itm'"))
        })
        .expect("defines associated type");
    assert!(
        extra["message"]
            .as_str()
            .unwrap()
            .contains("did you mean 'Item'?"),
        "{extra:?}"
    );
    assert_eq!(m.text, src);
}

#[test]
fn an_impl_assoc_candidate_already_bound_is_not_offered() {
    let src = "struct Counter { n: i64 }\n\nimpl Iterator for Counter {\n    type Item = i64;\n    type Itm = i64;\n    fn next(mut ref self) -> Option[i64] { None }\n}\n\nfn main() { println(1); }\n";
    let m = mend("implassocduplicate", src);
    let extra = m
        .diags
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|s| s.contains("defines associated type 'Itm'"))
        })
        .expect("defines associated type");
    assert!(
        !extra["message"].as_str().unwrap().contains("did you mean"),
        "{extra:?}"
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_near_unavailable_method_value_gets_no_machine_rename() {
    let src = "fn main() { let g = i64.hashh; println(1); }\n";
    let m = mend("unavailablevalue", src);
    assert_eq!(m.text, src);
}

#[test]
fn generated_family_mends_and_raw_spelling_does_not() {
    let src = "fn main() { let g = i64.checkd_add; println(g(1, 2)); }\n";
    let m = mend("genfamily", src);
    assert!(m.text.contains("i64.checked_add"), "{}", m.text);
    assert!(m.clean, "{}", m.after);
    let src = "fn main() { let g = i64.r#checkd_add; println(1); }\n";
    assert_eq!(mend("rawvalue", src).text, src);
}
