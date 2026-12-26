//! B-2026-12-24-5: `sort_desc()` on integers, interp + JIT + AOT.
use std::path::PathBuf;
use std::process::Command;
const PROGRAM: &str = "#[derive(Clone, PartialEq, Eq)]
struct Keyed { k: i64, id: i64 }
impl PartialOrd for Keyed { fn partial_cmp(ref self, other: ref Keyed) -> Option[Ordering] { Some(self.cmp(other)) } }
impl Ord for Keyed { fn cmp(ref self, other: ref Keyed) -> Ordering { self.k.cmp(other.k) } }
fn main() {
    let mut v = [Keyed { k: 2, id: 0 }, Keyed { k: 3, id: 1 }, Keyed { k: 2, id: 2 }, Keyed { k: 3, id: 3 }];
    v.sort_desc();
    println(f\"{v[0].id} {v[1].id} {v[2].id} {v[3].id}\");
    let mut e: Vec[i64] = [];
    e.sort_desc();
    println(e.len());
    let mut s = [\"b\".to_string(), \"a\".to_string(), \"b\".to_string()];
    s.sort_desc();
    println(s[0]);
    let mut ints = [3, 1, 2, 3, -1];
    ints.sort_desc();
    println(ints);
    let mut big: Vec[i64] = [];
    let mut i = 0;
    while i < 1000 { big.push(i % 97 - 48); i = i + 1; }
    big.sort_desc();
    println(f\"{big[0]} {big[999]} {big.len()}\");
    let mut arr: Array[i64, 4] = [1, 4, 2, 4];
    arr.sort_desc();
    println(arr);
    let mut holder: Vec[i64] = [5, 9, 5, -2];
    { let sl: mut Slice[i64] = holder.as_slice_mut(); sl.sort_desc(); }
    println(holder);
}
";
const EXPECTED: &str = "1 3 0 2
0
b
[3, 3, 2, 1, -1]
48 -48 1000
[4, 4, 2, 1]
[9, 5, 5, -2]
";
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-bit-length-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).unwrap();
    file
}
fn karac(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}
#[test]
fn vec_sort_desc_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn vec_sort_desc_jit_and_aot() {
    let file = program();
    let f = file.to_str().unwrap();
    let (ok, out) = karac(&["run", f]);
    assert!(ok, "{out}");
    assert_eq!(out, EXPECTED);
    let dir = file.parent().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara"])
        .output()
        .expect("karac build");
    let (ok, out) = (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(ok, "{out}");
    let out = Command::new(dir.join("main")).output().expect("aot exe");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
}
