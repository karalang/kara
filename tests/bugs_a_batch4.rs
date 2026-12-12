//! Batch 4 ledger fixes: B-2026-12-02-202 (a literal inserted into a
//! `Set` and summed back names its binding), B-2026-12-04-3 (a closure
//! returning a bare literal defaults at the body's end), and
//! B-2026-12-02-204 (fold seed settled before its tail, already fixed
//! on main and pinned here).
use std::process::Command;

fn run(src: &str, cmd: &str) -> (bool, String) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("kara-b4-{}-{cmd}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&path)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn checks_and_runs(src: &str, expected: &str) {
    let (ok, text) = run(src, "check");
    assert!(ok, "check failed: {text}");
    let (ok, text) = run(src, "__mir-run");
    assert!(ok, "run failed: {text}");
    assert_eq!(text.trim(), expected);
}

#[test]
fn a_set_inserted_literal_summed_back_names_its_binding() {
    let (ok, text) = run(
        "fn solve(n: i32, k: i32) -> i32 {\n    let mut set = Set.new();\n    let mut i = 1;\n    while set.len() < n {\n        if not set.contains(k - i) { set.insert(i); }\n        i += 1;\n    }\n    set.iter().sum()\n}\nfn main() { println(solve(3, 5)); }\n",
        "check",
    );
    assert!(!ok && text.contains("declare it `i: i32`"), "{text}");
}

#[test]
fn a_closure_returning_a_bare_literal_defaults_at_the_bodys_end() {
    checks_and_runs(
        "fn main() { let f = || 3; let r: i32 = f(); println(f\"{r}\"); }\n",
        "3",
    );
    checks_and_runs("fn main() { let f = || 3; println(f()); }\n", "3");
}

#[test]
fn a_fold_seed_settled_before_its_tail_reads_the_item() {
    checks_and_runs(
        "fn main() { let a = [1, 2, 3]; let t = a.iter().fold((0, 0), |(p, q), x| { let r: i64 = p; (x, r + q) }); println(f\"{t.0} {t.1}\"); }\n",
        "3 3",
    );
}
