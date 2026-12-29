use std::process::Command;
#[test]
fn cartesian() {
    let dir = std::env::temp_dir().join("kara_cartesian_test");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.kara");
    std::fs::write(&src, "fn main() { let a = [1, 2]; let b = [10, 20, 30]; let p = a.cartesian_product_eager(b); println(p.len()); println(p[0].0); println(p[5].1); }").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac")).arg("run").arg(&src).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "6\n1\n30\n");
}
