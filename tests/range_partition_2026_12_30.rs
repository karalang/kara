use std::process::Command;
#[test]
fn range_partition() {
    let dir = std::env::temp_dir().join("kara_range_partition_test");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, "fn main() { let r = 0..10; println(r.partition_point(|x| x < 4)); }").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac")).arg("run").arg(&f).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4\n");
}
