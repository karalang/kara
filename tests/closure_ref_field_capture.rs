//! A closure that initializes a `ref` field from a bare captured binding
//! (`|| H { log: l }` for `struct H { log: ref Vec[i64] }`) captured `l`
//! by move, so a later use of `l` was E0500 and MIR's move check failed,
//! though outside a closure the same literal borrows `l`
//! (B-2026-12-04-61). A borrow-typed aggregate element — a `ref` field, a
//! `ref` tuple element — is a lend in capture inference, as it is in the
//! ownership walk. An owned field still moves its value in.

#[test]
fn a_ref_field_initialized_in_a_closure_borrows_its_capture() {
    let src = "struct H { log: ref Vec[i64] }\nfn g(p: (ref Vec[i64], i64)) -> i64 { let (x, y) = p; x.len() + y }\nfn main() {\n    let l: Vec[i64] = [1, 2];\n    let f = || { let h = H { log: l }; h.log.len() };\n    let t = || g((l, 1));\n    println(f\"{f()} {t()} {l.len()}\");\n}\n";
    let out = karac::mir::lower::run_source(src)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, "2 3 2\n");
}

#[test]
fn an_owned_field_initialized_in_a_closure_still_moves_its_capture() {
    let src = "struct H { log: Vec[i64] }\nfn main() {\n    let l: Vec[i64] = [1, 2];\n    let f = || { let h = H { log: l }; h.log.len() };\n    println(f\"{f()} {l.len()}\");\n}\n";
    let path = std::env::temp_dir().join(format!(
        "karac-closure-owned-field-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["check", path.to_str().unwrap()])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("karac");
    let _ = std::fs::remove_file(&path);
    let diag =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{diag}");
    assert!(diag.contains("moved into a closure"), "{diag}");
}
