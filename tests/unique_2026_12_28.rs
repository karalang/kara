use std::process::Command;
#[test]
fn vec_unique() {
    let dir = std::env::temp_dir().join("kara_unique_test");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.kara");
    std::fs::write(&src, "fn main() { let v = [3, 1, 3, 2, 1]; let u = v.unique(); println(u.len()); println(u[0]); println(u[1]); println(u[2]); }").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac")).arg("run").arg(&src).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "3\n3\n1\n2\n");
}
