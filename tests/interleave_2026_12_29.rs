use std::process::Command;
#[test]
fn interleave() {
    let dir = std::env::temp_dir().join("kara_interleave_test");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.kara");
    std::fs::write(&src, "fn main() { let a = [1, 3, 5]; let b = [2, 4]; let c = a.interleave_eager(b); println(c.len()); println(c[0]); println(c[4]); }").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac")).arg("run").arg(&src).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "5\n1\n5\n");
}
