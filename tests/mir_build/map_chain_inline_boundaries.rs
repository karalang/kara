//! Materialized map chains keep the iterator's state and closure semantics,
//! but bound LLVM inlining of the deeply nested adapter instances.
#![cfg(feature = "llvm")]

use std::process::Command;

fn build_and_run(src: &str, tag: &str) -> (String, String) {
    let dir =
        std::env::temp_dir().join(format!("karac-map-boundaries-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.kara");
    let ir = dir.join("main.ll");
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&source, src).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.current_dir(&dir)
        .env("KARAC_MIR_LL", &ir)
        .args(["build", "--release", "-O2"])
        .arg(&source)
        .arg("-o")
        .arg(&exe);
    let built = cmd.output().unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let out = Command::new(&exe).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir = std::fs::read_to_string(ir).unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    (ir, stdout)
}

/// Types are printed in LLVM symbols, but production selection uses their
/// concrete nominal identities. Inspect only the actual function definitions.
fn marked(ir: &str, adapter: &str) -> [usize; 3] {
    let mut result = [0; 3];
    for line in ir
        .lines()
        .filter(|l| l.starts_with("define ") && l.contains(adapter))
    {
        let Some(id) = line
            .rsplit_once(" #")
            .and_then(|(_, rest)| rest.strip_suffix(" {"))
        else {
            continue;
        };
        let prefix = format!("attributes #{id} ");
        if !ir
            .lines()
            .any(|l| l.starts_with(&prefix) && l.split_whitespace().any(|a| a == "noinline"))
        {
            continue;
        }
        if line.contains(".map[") {
            result[0] += 1;
        } else if line.contains(".next.at") || line.contains(".next\"") {
            result[1] += 1;
        } else if line.contains("drop.IterMap") {
            result[2] += 1;
        }
    }
    result
}

#[test]
fn materialized_map_chain_bounds_inlining_and_preserves_iteration() {
    let mut src = String::from(
        "struct IterMap[T] { it: T, }\nfn main() {\n         let user = IterMap { it: 11 }; println(user.it);\n         let v: Vec[i64] = [1, 2, 3]; let offset = 9;\n         let mut chain = v.iter().map(|x| x + offset)",
    );
    for i in 1..257 {
        src.push_str(&format!(".map(|x| x + {})", i % 5));
    }
    src.push_str(";\n");
    for _ in 0..4 {
        src.push_str("match chain.next() { Some(x) => println(x), None => println(0) }\n");
    }
    src.push_str("}\n");
    let (ir, out) = build_and_run(&src, "long");
    assert_eq!(out, "11\n521\n522\n523\n0\n");
    assert_eq!(marked(&ir, "IterMap__lib["), [8, 1, 8]);
    assert_eq!(marked(&ir, "IterMap["), [0, 0, 0]);
}

#[test]
fn short_map_chain_has_no_forced_boundaries() {
    let src = "fn main() { let v: Vec[i64] = [1, 2, 3];\n        let mut chain = v.iter().map(|x| x + 1).map(|x| x + 2).map(|x| x + 3).map(|x| x + 4);\n        match chain.next() { Some(x) => println(x), None => println(0) }\n        match chain.next() { Some(x) => println(x), None => println(0) } }";
    let (ir, oracle) = build_and_run(src, "short");
    assert_eq!(oracle, "11\n12\n");
    assert_eq!(marked(&ir, "IterMap["), [0, 0, 0]);
}

#[test]
fn directly_collected_chain_stays_fused() {
    let mut src =
        String::from("fn main() { let v: Vec[i64] = [1, 2, 3]; let out: Vec[i64] = v.iter()");
    for i in 0..65 {
        src.push_str(&format!(".map(|x| x + {})", i % 5));
    }
    src.push_str(".collect(); println(out[0]); println(out[1]); }");
    let (ir, oracle) = build_and_run(&src, "direct");
    assert_eq!(oracle, "131\n132\n");
    assert_eq!(marked(&ir, "IterMap["), [0, 0, 0]);
}
