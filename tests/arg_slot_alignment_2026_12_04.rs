//! A value whose layout is 16-aligned (it holds an `i128`) is passed to a
//! call through a temporary in the caller's entry block, and the callee is
//! told its parameter is aligned as the layout says: an `align 16`
//! parameter attribute and an `llvm.assume` align bundle, which survive
//! inlining. The temporaries were `alloca [64 x i8], align 8` whatever the
//! type, so an inlined copy of the value with 16-byte vector moves faulted
//! whenever the slot landed at 8 mod 16 (B-2026-12-04-55; apps/cli
//! mini_simpleeval on the release lane). Every slot is now aligned as its
//! type's layout says. `V` below is the program's only 64-byte type, so
//! every `[64 x i8]` alloca in the IR as karac emits it (`KARAC_MIR_LL`)
//! holds a `V` and must say `align 16`; the release build must also run.
#![cfg(feature = "llvm")]

use std::process::Command;

const PROGRAM: &str = r#"enum V {
    Nil,
    Int(i128),
    Range(i128, i128, i128),
    Name(String),
}

struct Dct {
    ks: Vec[V],
    vs: Vec[V],
}

fn same(a: ref V, b: ref V) -> bool {
    match a {
        V.Nil => match b { V.Nil => true, _ => false },
        V.Int(x) => match b { V.Int(y) => x == y, _ => false },
        V.Range(x, _, _) => match b { V.Range(y, _, _) => x == y, _ => false },
        V.Name(s) => match b { V.Name(t) => s == t, _ => false },
    }
}

fn find(d: ref Dct, k: ref V) -> Option[i64] {
    let mut i = 0;
    while i < d.ks.len() {
        if same(d.ks[i], k) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn set(d: mut ref Dct, k: own V, v: own V) {
    match find(d, k) {
        Some(i) => d.vs[i] = v,
        None => {
            d.ks.push(k);
            d.vs.push(v);
        }
    }
}

fn weight(v: ref V) -> i128 {
    match v {
        V.Nil => 0,
        V.Int(x) => x,
        V.Range(a, b, c) => a + b + c,
        V.Name(s) => s.len(),
    }
}

fn main() {
    let mut d = Dct { ks: Vec.new(), vs: Vec.new() };
    for i in 0..40 {
        let n = i as i128;
        set(mut d, V.Int(n % 7), V.Range(n, n * 2, n * 3));
        set(mut d, V.Name(f"k{i % 5}"), V.Int(n * 1000000000000000000000));
        set(mut d, V.Range(n % 3, 0, 0), V.Nil);
    }
    let mut total: i128 = 0;
    for v in d.vs.iter() {
        total += weight(v);
    }
    println(f"{d.ks.len()} {total}");
}
"#;

#[test]
fn every_slot_holding_a_16_aligned_value_is_16_aligned() {
    let dir = std::env::temp_dir().join(format!("karac-argalign-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("p.kara");
    std::fs::write(&src, PROGRAM).unwrap();
    let ll = dir.join("p.ll");
    let exe = dir.join("p");
    let built = Command::new(env!("CARGO_BIN_EXE_karac"))
        .env_remove("KARAC_OPT_LEVEL")
        .env("KARAC_MIR_LL", &ll)
        .args(["build", "--release"])
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let ir = std::fs::read_to_string(&ll).unwrap();
    let slots: Vec<&str> = ir
        .lines()
        .filter(|l| l.contains("= alloca [64 x i8]"))
        .collect();
    // The argument temporaries of `set(mut d, V.Int(..), V.Range(..))`,
    // and `V` locals: a filter that matches nothing is no evidence.
    assert!(
        slots.iter().filter(|l| l.contains("%arg")).count() >= 2,
        "no argument slot for a V in the IR:\n{}",
        slots.join("\n")
    );
    let under: Vec<&&str> = slots
        .iter()
        .filter(|l| !l.trim_end().ends_with("align 16"))
        .collect();
    assert!(
        under.is_empty(),
        "slots holding a 16-aligned V are not 16-aligned:\n{}",
        under
            .iter()
            .map(|l| l.trim())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let ran = Command::new(&exe).output().unwrap();
    assert!(ran.status.success(), "the release build died: {ran:?}");
    let interp = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&src)
        .output()
        .unwrap();
    assert!(interp.status.success(), "{interp:?}");
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&interp.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The program the fault was found in, on the release lane it was found
/// on (`karac build --release`, at one worker and at eight), in its own
/// directory because the app writes files where it runs.
#[test]
fn mini_simpleeval_runs_on_the_release_lane() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let entry = root.join("corpus/apps/cli/mini_simpleeval");
    let want = std::fs::read_to_string(entry.join("expected.out")).unwrap();
    let dir = std::env::temp_dir().join(format!("karac-argalign-app-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(entry.join("source.kara"), dir.join("source.kara")).unwrap();
    let built = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(&dir)
        .env_remove("KARAC_OPT_LEVEL")
        .env("KARAC_HASH_SEED", "1")
        .args(["build", "--release", "source.kara", "-o", "app"])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for threads in ["1", "8"] {
        let ran = Command::new(dir.join("app"))
            .current_dir(&dir)
            .env("KARAC_HASH_SEED", "1")
            .env("KARAC_THREADS", threads)
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "KARAC_THREADS={threads}: {:?}",
            ran.status
        );
        assert!(
            String::from_utf8_lossy(&ran.stdout) == want,
            "KARAC_THREADS={threads}: the output differs from expected.out"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
