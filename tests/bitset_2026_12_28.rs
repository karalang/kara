use std::process::Command;
#[test]
fn bitset_basic() {
    let dir = std::env::temp_dir().join("kara_bitset_test");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.kara");
    std::fs::write(&src, "fn main() { let mut b = BitSet.new(); b.set(0); b.set(65); b.set(130); println(b.contains(65)); println(b.contains(64)); println(b.count()); b.clear(65); println(b.count()); }").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac")).arg("run").arg(&src).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true\nfalse\n3\n2\n");
}
