//! Kata 1773 (B-2026-12-04-53): a Rust port's `rule_key.as_ref()` on a `String`,
//! Rust's `AsRef<str>` borrow, was refused "no method 'as_ref' on type
//! 'String'" with no fix. Kāra's borrowed view of a string is `.as_str()`
//! (library/strings.md), so the refusal now names it and `karac fix` writes
//! it. `Option.as_ref()` is untouched.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn temp(tag: &str, src: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("karac-k1773-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path
}

const PORT: &str = "fn field(rule_key: String) -> i64 {\n    match rule_key.as_ref() {\n        \"type\" => 0,\n        \
                    \"color\" => 1,\n        _ => 2,\n    }\n}\n\nfn main() {\n    \
                    println(f\"{field(\"type\")} {field(\"color\")} {field(\"name\")}\");\n}\n";

#[test]
fn a_strings_as_ref_names_as_str() {
    let path = temp("check", PORT);
    let out = karac(&["check", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    let diag = text(&out);
    assert!(!out.status.success(), "{diag}");
    assert!(
        diag.contains("no method 'as_ref' on type 'String'") && diag.contains("`.as_str()`"),
        "{diag}"
    );
}

#[test]
fn karac_fix_writes_as_str_for_a_strings_as_ref() {
    let path = temp("fix", PORT);
    let file = path.to_str().unwrap();
    let fix = karac(&["fix", file]);
    let fixed = std::fs::read_to_string(&path).unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(
        fixed.contains("match rule_key.as_str() {"),
        "{}\n{fixed}",
        text(&fix)
    );
    assert!(check.status.success(), "{}", text(&check));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "0 1 2\n");
}

#[test]
fn an_options_as_ref_is_untouched() {
    let src = "fn main() {\n    let o: Option[String] = Some(\"kata\".to_string());\n    \
               let n = o.as_ref().map(|s| s.len()).unwrap_or(0);\n    println(f\"{n}\");\n}\n";
    let path = temp("option", src);
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(check.status.success(), "{}", text(&check));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "4\n");
}
