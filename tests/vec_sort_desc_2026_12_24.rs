//! B-2026-12-24-5: stable descending sort on Vec, Array, and mutable Slice.
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM: &str = r#"#[derive(Clone, PartialEq, Eq)]
struct Keyed { k: i64, id: i64 }
impl PartialOrd for Keyed { fn partial_cmp(ref self, other: ref Keyed) -> Option[Ordering] { Some(self.cmp(other)) } }
impl Ord for Keyed { fn cmp(ref self, other: ref Keyed) -> Ordering { self.k.cmp(other.k) } }
fn main() {
    let mut v = [Keyed { k: 2, id: 0 }, Keyed { k: 3, id: 1 }, Keyed { k: 2, id: 2 }, Keyed { k: 3, id: 3 }];
    v.sort_desc();
    println(f"{v[0].id} {v[1].id} {v[2].id} {v[3].id}");
    let mut e: Vec[i64] = [];
    e.sort_desc();
    println(e.len());
    let mut one = [7];
    one.sort_desc();
    println(one);
    let mut s = ["b".to_string(), "a".to_string(), "b".to_string()];
    s.sort_desc();
    println(f"{s[0]} {s[1]} {s[2]}");
    let mut ints = [3, 1, 2, 3, -1];
    ints.sort_desc();
    println(ints);
    let mut big: Vec[i64] = [];
    let mut i = 0;
    while i < 1000 { big.push(i % 97 - 48); i = i + 1; }
    big.sort_desc();
    println(f"{big[0]} {big[999]} {big.len()}");
    let mut ordered = true;
    let mut sum = 0;
    let mut j = 0;
    while j < big.len() {
        sum = sum + big[j];
        if j > 0 and big[j - 1] < big[j] { ordered = false; }
        j = j + 1;
    }
    println(f"{ordered} {sum}");
    let mut ascending: Vec[i64] = Vec.from_fn(1000, |i| i);
    ascending.sort_desc();
    let mut exact = true;
    let mut pos = 0;
    while pos < ascending.len() {
        if ascending[pos] != 999 - pos { exact = false; }
        pos = pos + 1;
    }
    println(exact);
    let mut arr: Array[i64, 4] = [1, 4, 2, 4];
    arr.sort_desc();
    println(arr);
    let mut holder: Vec[i64] = [5, 9, 5, -2];
    { let sl: mut Slice[i64] = holder.as_slice_mut(); sl.sort_desc(); }
    println(holder);
    let mut from_value = [4, 6, 1, 3];
    let desc: Fn(mut Slice[i64]) with () = Slice.sort_desc;
    desc(mut from_value[..]);
    println(from_value);
    let mut from_vec_value: Vec[i64] = [2, 9, 5];
    let desc_vec: Fn(mut ref Vec[i64]) with () = Vec.sort_desc;
    desc_vec(mut from_vec_value);
    println(from_vec_value);
}
"#;
const EXPECTED: &str = "1 3 0 2\n0\n[7]\nb b a\n[3, 3, 2, 1, -1]\n48 -48 1000\ntrue -1005\ntrue\n[4, 4, 2, 1]\n[9, 5, 5, -2]\n[6, 4, 3, 1]\n[9, 5, 2]\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-sort-desc-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, src).expect("write");
    file
}

fn karac(cmd: &str, file: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(file)
        .output()
        .expect("karac")
}

fn check_output(out: std::process::Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED, "{lane}");
}

#[test]
fn vec_sort_desc_interp() {
    let file = program("interp", PROGRAM);
    check_output(karac("__mir-run", &file), "interp");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn vec_sort_desc_rejects_immutable_or_non_ord() {
    for (i, (src, code)) in [
        ("fn main() { let a: Array[i64, 3] = [1, 2, 3]; a.sort_desc(); }", "E0510"),
        ("fn main() { let v = [1, 2, 3]; v.sort_desc(); }", "E0510"),
        ("fn main() { let v = [1, 2, 3]; let s: Slice[i64] = v.as_slice(); s.sort_desc(); }", "E0200"),
        ("struct X { v: i64 } fn main() { let mut v = [X { v: 2 }, X { v: 1 }]; v.sort_desc(); }", "E0232"),
    ].iter().enumerate() {
        let file = program(&format!("negative-{i}"), src);
        let out = karac("check", &file);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(msg.contains(code) && msg.contains("sort_desc"), "{src}: {msg}");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[cfg(feature = "llvm")]
#[test]
fn vec_sort_desc_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(karac(lane, &file), lane);
    }
    let dir = file.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .expect("karac build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    check_output(Command::new(exe).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}
