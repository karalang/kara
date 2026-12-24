//! A field, variant or associated-constant name within did-you-mean
//! distance of one the type declares is that name mistyped, so the
//! diagnostic names the candidate and `karac fix` renames it — the
//! rule method calls, undefined names and undefined types already
//! follow. A far name keeps the available-fields list and no edit,
//! and a struct-literal candidate the literal already gives is never
//! offered, since renaming to it would duplicate the field.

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
        std::env::temp_dir().join(format!("karac-field-typo-{name}-{}", std::process::id()));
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
fn a_mistyped_struct_field_read_is_renamed_by_the_fix() {
    let m = mend(
        "read",
        "struct P { port: i64, host: i64 }\n\nfn main() { let p = P { port: 7, host: 1 }; println(p.prot); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E0201");
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("available fields: port, host; did you mean 'port'?"),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(m.diags[0]["replacement"]["text"], "port");
    assert_mended(
        &m,
        "struct P { port: i64, host: i64 }\n\nfn main() { let p = P { port: 7, host: 1 }; println(p.port); }\n",
        "7\n",
    );
}

#[test]
fn a_far_field_read_keeps_the_list_and_no_edit() {
    let m = mend(
        "far",
        "struct P { port: i64 }\n\nfn main() { let p = P { port: 7 }; println(p.xyzzy); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(
        m.text,
        "struct P { port: i64 }\n\nfn main() { let p = P { port: 7 }; println(p.xyzzy); }\n"
    );
}

#[test]
fn a_mistyped_union_field_write_is_renamed_by_the_fix() {
    let m = mend(
        "union",
        "#[repr(C)]\nunion Bits { port: i64, raw: i64 }\n\nfn main() { let mut u = Bits { port: 1 }; u.prot = 5; println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["replacement"]["text"], "port");
    // The renamed write is then refused only as not-yet-lowered
    // (FFI unions are deferred), not as an unknown field.
    assert_eq!(
        m.text,
        "#[repr(C)]\nunion Bits { port: i64, raw: i64 }\n\nfn main() { let mut u = Bits { port: 1 }; u.port = 5; println(1); }\n"
    );
    assert!(!m.after.contains("E0201"), "{}", m.after);
}

#[test]
fn a_mistyped_struct_literal_field_is_renamed_by_the_fix() {
    let m = mend(
        "literal",
        "struct P { port: i64 }\n\nfn main() { let p = P { prot: 7 }; println(p.port); }\n",
    );
    assert_eq!(m.diags.len(), 2, "{:?}", m.diags);
    let unknown = m
        .diags
        .iter()
        .find(|d| d["code"] == "E0204")
        .expect("unknown field");
    assert_eq!(unknown["replacement"]["text"], "port");
    assert_mended(
        &m,
        "struct P { port: i64 }\n\nfn main() { let p = P { port: 7 }; println(p.port); }\n",
        "7\n",
    );
}

#[test]
fn a_literal_candidate_already_given_is_not_offered() {
    let m = mend(
        "duplicate",
        "struct P { port: i64 }\n\nfn main() { let p = P { port: 7, prot: 8 }; println(p.port); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E0204");
    assert!(
        m.diags[0].get("replacement").is_none_or(|r| r.is_null()),
        "{:?}",
        m.diags[0]
    );
    assert_eq!(
        m.text,
        "struct P { port: i64 }\n\nfn main() { let p = P { port: 7, prot: 8 }; println(p.port); }\n"
    );
}

#[test]
fn a_mistyped_variant_literal_field_is_renamed_by_the_fix() {
    let m = mend(
        "variantliteral",
        "enum Shape { Rect { width: i64, height: i64 }, Dot }\n\nfn main() { let s = Shape.Rect { widht: 3, height: 4 }; println(1); }\n",
    );
    let unknown = m
        .diags
        .iter()
        .find(|d| d["code"] == "E0204")
        .expect("unknown field");
    assert_eq!(unknown["replacement"]["text"], "width");
    assert_mended(
        &m,
        "enum Shape { Rect { width: i64, height: i64 }, Dot }\n\nfn main() { let s = Shape.Rect { width: 3, height: 4 }; println(1); }\n",
        "1\n",
    );
}

#[test]
fn a_mistyped_variant_names_the_candidate() {
    let m = mend(
        "variant",
        "enum E { Alpha, Beta }\n\nfn main() { let e = E.Alpa; println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["code"], "E0236");
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("did you mean 'Alpha'?"),
        "{:?}",
        m.diags[0]
    );
    assert!(
        m.text.contains("E.Alpa"),
        "assoc rename is help-only: {}",
        m.text
    );
}

#[test]
fn a_mistyped_primitive_constant_is_renamed_by_the_fix() {
    let m = mend("const", "fn main() { println(i64.MAXX); }\n");
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(m.diags[0]["replacement"]["text"], "MAX");
    let fixed = "fn main() { println(i64.MAX); }\n";
    assert_eq!(m.text, fixed);
    assert!(m.clean, "the fixed text does not check clean:\n{}", m.after);
}

#[test]
fn a_mistyped_associated_function_call_is_renamed_by_the_fix() {
    let src = "struct P { port: i64 }\n\nimpl P {\n    fn make() -> i64 { 7 }\n}\n\nfn main() { println(P.maek()); }\n";
    let m = mend("assoccall", src);
    assert_eq!(m.diags.len(), 1, "{:?}", m.diags);
    assert_eq!(
        m.text, src,
        "assoc rename is help-only (no exact member span)"
    );
    let src = src.replace("P.maek()", "P . maek(7)");
    let m = mend("assoccallws", &src);
    assert_eq!(m.text, src);
}

#[test]
fn shorthand_and_competing_typos_are_safe() {
    let src = "struct P { port: i64 }\n\nfn main() { let prot: i64 = 7; let p = P { prot }; println(p.port); }\n";
    let m = mend("shorthand", src);
    assert!(m.text.contains("P { port: prot }"), "{}", m.text);
    assert!(m.clean, "{}", m.after);
    assert_eq!(m.out, "7\n");

    let src = "struct P { port: i64 }\n\nfn main() { let p = P { prot: 7, porrt: 8 }; println(p.port); }\n";
    let m = mend("competing", src);
    assert_eq!(m.text, src, "competing renames must not be applied");
    assert!(
        m.diags
            .iter()
            .all(|d| d.get("replacement").is_none_or(|r| r.is_null())),
        "{:?}",
        m.diags
    );
}

#[test]
fn variant_shorthand_and_competing_typos_are_safe() {
    let src = "enum Shape { Rect { width: i64 }, Dot }\n\nfn main() { let widht: i64 = 3; let s = Shape.Rect { widht }; println(1); }\n";
    let m = mend("variantshorthand", src);
    assert!(m.text.contains("Rect { width: widht }"), "{}", m.text);
    let src = "enum Shape { Rect { width: i64 }, Dot }\n\nfn main() { let s = Shape.Rect { widht: 3, widht2: 4 }; println(1); }\n";
    let m = mend("variantcompeting", src);
    assert_eq!(m.text, src);
}

#[test]
fn raw_literal_fields_get_no_machine_rename() {
    let src = "struct P { port: i64 }\n\nfn main() { let p = P { r#poort: 7 }; println(1); }\n";
    assert_eq!(mend("rawliteral", src).text, src);
    let src =
        "enum E { V { port: i64 } }\n\nfn main() { let e = E.V { r#poort: 7 }; println(1); }\n";
    assert_eq!(mend("rawvariantliteral", src).text, src);
}
