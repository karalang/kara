//! Diagnostics: a supertrait bound naming no known trait was silently
//! accepted (`trait Loud: Greter` checked clean and the constraint
//! vanished). It now errors like the other bound sites, and a close
//! name carries a machine-applicable rename fix. A far name errors
//! with no edit, and a correct supertrait stays clean.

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
        std::env::temp_dir().join(format!("karac-super-typo-{name}-{}", std::process::id()));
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
fn a_mistyped_supertrait_is_renamed() {
    let src = "trait Greeter { fn greet(ref self) -> i64; }\n\
               trait Loud: Greter { fn shout(ref self) -> i64; }\n\
               fn main() { println(1); }\n";
    let m = mend("rename", src);
    assert_eq!(m.diags.len(), 1, "diags: {:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("did you mean 'Greeter'?"),
        "diags: {:?}",
        m.diags
    );
    assert_eq!(
        m.text,
        "trait Greeter { fn greet(ref self) -> i64; }\n\
         trait Loud: Greeter { fn shout(ref self) -> i64; }\n\
         fn main() { println(1); }\n"
    );
    assert!(m.clean, "after: {}", m.after);
    assert_eq!(m.out, "1\n");
}

#[test]
fn a_far_supertrait_errors_without_an_edit() {
    let src = "trait Loud: Zqxwv { fn shout(ref self) -> i64; }\n\
               fn main() { println(1); }\n";
    let m = mend("far", src);
    assert_eq!(m.diags.len(), 1, "diags: {:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown trait 'Zqxwv' in supertrait bound"),
        "diags: {:?}",
        m.diags
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_correct_supertrait_stays_clean() {
    let src = "trait Greeter { fn greet(ref self) -> i64; }\n\
               trait Loud: Greeter { fn shout(ref self) -> i64; }\n\
               fn main() { println(1); }\n";
    let m = mend("clean", src);
    assert!(m.diags.is_empty(), "diags: {:?}", m.diags);
    assert_eq!(m.text, src);
    assert_eq!(m.out, "1\n");
}

#[test]
fn an_unknown_marker_supertrait_errors() {
    let src = "marker trait Loud: Zqxwv;\nfn main() { println(1); }\n";
    let m = mend("marker-far", src);
    assert_eq!(m.diags.len(), 1, "diags: {:?}", m.diags);
    assert!(
        m.diags[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown trait 'Zqxwv' in supertrait bound"),
        "diags: {:?}",
        m.diags
    );
    assert_eq!(m.text, src);
}

#[test]
fn a_correct_forward_declared_marker_supertrait_stays_clean() {
    let src = "marker trait Loud: Greeter;\n\
               trait Greeter { fn greet(ref self) -> i64; }\n\
               fn main() { println(1); }\n";
    let m = mend("marker-clean", src);
    assert!(m.diags.is_empty(), "diags: {:?}", m.diags);
    assert_eq!(m.text, src);
}

#[test]
fn a_qualified_supertrait_typo_errors_without_replacing_the_path() {
    let src = "trait Greeter { fn greet(ref self) -> i64; }\n\
               trait Loud: foo.Greter { fn shout(ref self) -> i64; }\n\
               fn main() { println(1); }\n";
    let m = mend("qualified", src);
    assert!(!m.diags.is_empty(), "diags: {:?}", m.diags);
    assert_eq!(m.text, src);
}
