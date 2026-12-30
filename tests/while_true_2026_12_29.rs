use std::process::Command;
fn check(src: &str) -> bool {
    let dir = std::env::temp_dir().join("kara_while_true_test");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    Command::new(env!("CARGO_BIN_EXE_karac")).arg("check").arg(&f).output().unwrap().status.success()
}
#[test]
fn while_true_diverging() {
    assert!(check("fn f() -> i64 { while true { return 1; } } fn main() { println(f()); }"));
    assert!(!check("fn f() -> i64 { while true { break; } } fn main() { println(f()); }"));
    assert!(check("fn f() -> i64 { loop { return 1; } } fn main() { println(f()); }"));
}

#[test]
fn while_true_nested_and_labeled() {
    assert!(check("fn f() -> i64 { while true { while true { break; } return 2; } } fn main() { println(f()); }"));
    assert!(!check("fn f() -> i64 { 'outer: while true { break 'outer; } } fn main() { println(f()); }"));
    assert!(check("fn main() { let mut i = 0; while i < 3 { i = i + 1; } println(i); }"));
}
