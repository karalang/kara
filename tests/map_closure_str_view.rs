//! B-2026-12-02-206: map closure returning Str view of captured String.
use std::process::{Command, Stdio};
fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}
#[test]
fn map_closure_str_view_runs_and_escape_refused() {
    let dir = std::env::temp_dir().join(format!("karac-m206-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, "fn main() { let s = \"abcdef\".to_string(); let m = (0..3).map(|i| s[i..i + 2]).min(); println(m.unwrap()); }\n").unwrap();
    let out = karac(&["run", path.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ab\n");
    std::fs::write(&path, "fn make() -> Vec[Str] { let s = \"abcdef\".to_string(); (0..3).map(|i| s[i..i + 2]).collect() }\nfn main() { println(make()[0]); }\n").unwrap();
    let out = karac(&["check", path.to_str().unwrap()]);
    assert!(!out.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}
