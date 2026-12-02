//! B-2026-12-02-234: a Rust closure whose tail is a local bound by a tuple
//! pattern (`let (mut ans, mut cnt) = (1, 1); .. ans + 1`) lost its `-> i32`
//! to the delete-only fix, so the locals defaulted to `i64` and every call
//! site narrowing to `i32` was refused (E0200). The fix now sees a local
//! bound by a bare numeral inside a tuple pattern, and an arithmetic tail
//! over such a local, and moves the type onto the binding as an `Fn`.

use std::process::Command;

fn fixed(src: &str) -> String {
    let result = karac::parse(src);
    let mut edits: Vec<_> = result.fix_edits.values().cloned().collect();
    edits.extend(result.fix_diffs.values().flatten().cloned());
    edits.sort_by_key(|e| std::cmp::Reverse(e.offset));
    let mut out = src.to_string();
    for e in edits {
        out.replace_range(e.offset..e.offset + e.length, &e.replacement);
    }
    out
}

#[test]
fn a_tuple_let_literal_tail_moves_the_closure_return_type() {
    let src = "fn main() {\n\
               \x20   let f = |v: mut ref Vec[i32]| -> i32 {\n\
               \x20       v.sort();\n\
               \x20       let (mut ans, mut cnt) = (1, 1);\n\
               \x20       for i in 1..v.len() {\n\
               \x20           if v[i] == v[i - 1] + 1 { cnt += 1; ans = ans.max(cnt); } else { cnt = 1; }\n\
               \x20       }\n\
               \x20       ans + 1\n\
               \x20   };\n\
               \x20   let mut a: Vec[i32] = [4, 2, 3, 7].to_vec();\n\
               \x20   let x: i32 = f(mut a);\n\
               \x20   println(x * x);\n}\n";
    let want = "let f: Fn(mut ref Vec[i32]) -> i32 = |v: mut ref Vec[i32]| {";
    let out = fixed(src);
    assert!(out.contains(want), "missing {want:?} in:\n{out}");
    // The whole `karac fix` run then types the literals from the moved
    // return type, and the program runs.
    let dir = std::env::temp_dir().join(format!("karac-tuple-let-fix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, src).unwrap();
    let karac = || Command::new(env!("CARGO_BIN_EXE_karac"));
    karac().arg("fix").arg(&path).output().unwrap();
    let out = std::fs::read_to_string(&path).unwrap();
    assert!(out.contains(want), "missing {want:?} in:\n{out}");
    let run = karac().arg("__mir-run").arg(&path).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "16\n", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tail_over_a_typed_or_computed_local_keeps_the_delete() {
    for (src, want) in [
        (
            "let f = |n: i64| -> i64 { let (a, b): (i64, i64) = (1, 2); a + n };",
            "let f = |n: i64| { let (a, b): (i64, i64) = (1, 2); a + n };",
        ),
        (
            "let f = |n: i64| -> i64 { let (a, b) = (n, n); a + b };",
            "let f = |n: i64| { let (a, b) = (n, n); a + b };",
        ),
    ] {
        let src = format!("fn main() {{\n{src}\n}}\n");
        let out = fixed(&src);
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
}
