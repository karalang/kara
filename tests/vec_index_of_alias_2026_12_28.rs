//! B-2026-12-25-11 (partial): index_of alias for first matching sequence value.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"struct Key { k: i64, tag: String }
impl PartialEq for Key { fn eq(ref self, other: ref Key) -> bool { self.k == other.k } }
fn main() {
    let v: Vec[i64] = [10, 20, 20, 30];
    println(f"{v.index_of(20)} {v.index_of(99)} {v.index_of(10)}");
    let a: Array[i64, 3] = [5, 6, 6];
    let s: Slice[i64] = v[1..3];
    println(f"{a.index_of(6)} {s.index_of(20)} {v[0..0].index_of(10)}");
    let empty: Vec[i64] = [];
    println(f"{empty.index_of(0)} {v.iter().position(|x| x == 20)}");
    let w: Vec[String] = ["a".to_string(), "b".to_string()];
    println(f"{w.index_of("b")} {w.index_of("z")}");
    let keys = [Key { k: 1, tag: "first" }, Key { k: 2, tag: "other" }, Key { k: 1, tag: "third" }];
    let needle = Key { k: 1, tag: "needle" };
    let sl: Slice[Key] = keys.as_slice();
    println(f"{keys.index_of(needle)} {sl.index_of(needle)} {sl[1..].index_of(needle)}");
    println(needle.tag);
    println(keys[0].tag);
}
"#;
const WANT: &str = "Some(1) None Some(0)\nSome(1) Some(0) None\nNone Some(1)\nSome(1) None\nSome(0) Some(0) Some(1)\nneedle\nfirst\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-vec-index-alias-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, src).expect("write");
    path
}

fn run(mode: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(file)
        .output()
        .expect("karac")
}

fn check_output(out: Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[test]
fn index_of_first_match() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn index_of_rejects_elements_without_partial_eq() {
    let file = program(
        "negative",
        "struct NoEq { n: i64 } fn main() { let v = [NoEq { n: 1 }]; println(v.index_of(NoEq { n: 1 })); }",
    );
    let out = run("check", &file);
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "accepted an element without PartialEq"
    );
    assert!(
        msg.contains("E0236") && msg.contains("PartialEq") && msg.contains("index_of"),
        "{msg}"
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn index_of_compiled_matches_interpreter() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    let dir = file.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .expect("karac build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    check_output(Command::new(exe).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn index_of_rejects_bad_arity_and_type() {
    for (tag, src) in [
        (
            "missing",
            "fn main() { let v = [1, 2]; println(v.index_of()); }",
        ),
        (
            "extra",
            "fn main() { let v = [1, 2]; println(v.index_of(1, 2)); }",
        ),
        (
            "mismatch",
            r#"fn main() { let v = [1, 2]; println(v.index_of("x")); }"#,
        ),
    ] {
        let file = program(tag, src);
        let out = run("check", &file);
        assert!(!out.status.success(), "{tag}: accepted invalid index_of");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("E0516"),
            "{tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[test]
fn index_of_charges_element_eq_effects() {
    for loud in [false, true] {
        let body = if loud { "eprintln(\"loud\");" } else { "" };
        for (tag, call) in [
            ("vec", "let e = xs.index_of(b);"),
            ("slice", "let s = xs.as_slice(); let e = s.index_of(b);"),
        ] {
            let src = format!(
                r#"struct Big {{ v: i64 }}
impl PartialEq for Big {{
    fn eq(self, other: Big) -> bool {{ {body} self.v == other.v }}
}}
fn main() {{
    let a = Big {{ v: 1 }};
    let b = Big {{ v: 2 }};
    let xs = [a];
    {call}
}}
"#
            );
            let file = program(&format!("{tag}-effect-{loud}"), &src);
            let out = Command::new(env!("CARGO_BIN_EXE_karac"))
                .args(["check", "--output=json"])
                .arg(&file)
                .output()
                .expect("check");
            assert!(
                out.status.success(),
                "{tag}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let value: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("JSON diagnostics");
            let effects = value["program_effects"]
                .as_array()
                .expect("program effects");
            assert_eq!(
                effects.iter().any(|e| e.as_str() == Some("writes(Stderr)")),
                loud,
                "{tag}: {effects:?}"
            );
            let _ = std::fs::remove_dir_all(file.parent().unwrap());
        }
    }
}
