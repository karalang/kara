//! B-2026-12-24-6 (partial): BitSet union/intersection/shifted_left.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let mut a = BitSet.new();
    a.set(0);
    a.set(63);
    a.set(64);
    a.set(130);
    let mut b = BitSet.new();
    b.set(63);
    b.set(65);
    b.set(200);
    let u = a.union(b);
    println(u.count());
    println(u.contains(0));
    println(u.contains(65));
    println(u.contains(200));
    println(u.contains(66));
    let x = a.intersection(b);
    println(x.count());
    println(x.contains(63));
    println(x.contains(64));
    let s = a.shifted_left(1);
    println(s.count());
    println(s.contains(1));
    println(s.contains(64));
    println(s.contains(65));
    println(s.contains(131));
    println(s.contains(0));
    let t = a.shifted_left(64);
    println(t.count());
    println(t.contains(64));
    println(t.contains(127));
    println(t.contains(194));
    let z = a.shifted_left(0);
    println(z.count());
    println(z.contains(130));
    let e = BitSet.new();
    println(e.union(a).count());
    println(e.intersection(a).count());
    println(e.shifted_left(5).count());
    println(a.count());
    let mut c = BitSet.new();
    c.set(63);
    let cs = c.shifted_left(1);
    println(cs.contains(64));
    println(cs.contains(63));
    println(c.contains(63));
    println(c.count());
    let mut d = BitSet.new();
    d.set(63);
    d.set(65);
    let ds = d.shifted_left(65);
    println(ds.count());
    println(ds.contains(128));
    println(ds.contains(130));
    println(ds.contains(65));
    println(b.count());
    println(b.contains(200));
    println(b.contains(0));
    let mut cleared = BitSet.new();
    cleared.set(5);
    cleared.clear(5);
    println(cleared.shifted_left(1000000000).count());
    println(e.shifted_left(9223372036854775807).count());
    let mut trail = BitSet.new();
    trail.set(200);
    trail.clear(200);
    trail.set(3);
    let ts = trail.shifted_left(1);
    println(ts.count());
    println(ts.contains(4));
    let mut one = BitSet.new();
    one.set(0);
    let big = one.shifted_left(67108864);
    println(big.count());
    println(big.contains(67108864));
}
"#;
const WANT: &str = "6\ntrue\ntrue\ntrue\nfalse\n1\ntrue\nfalse\n4\ntrue\ntrue\ntrue\ntrue\nfalse\n4\ntrue\ntrue\ntrue\n4\ntrue\n4\n0\n0\n4\ntrue\nfalse\ntrue\n1\n2\ntrue\ntrue\nfalse\n3\ntrue\nfalse\n0\n0\n1\ntrue\n1\ntrue\n";
const PANIC: &str = "BitSet shift must be nonnegative";
const OVERFLOW: &str = "BitSet shift overflow";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-bitset-ops-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, src).expect("write");
    file
}

fn run(mode: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args([mode])
        .arg(file)
        .output()
        .expect("karac")
}

fn check(out: Output, lane: &str, panic: Option<&str>) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Some(panic) = panic {
        assert!(!out.status.success(), "{lane}: accepted bad shift");
        assert!(stderr.contains(panic), "{lane}: {stderr}");
        assert!(out.stdout.is_empty(), "{lane}: reached after shift");
    } else {
        assert!(out.status.success(), "{lane}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
    }
}

fn cases() -> [(&'static str, String, Option<&'static str>); 4] {
    [
        ("ops", PROGRAM.to_owned(), None),
        (
            "negative",
            "fn main() { let mut b = BitSet.new(); b.set(0); let s = b.shifted_left(-1); println(s.count()); }"
                .into(),
            Some(PANIC),
        ),
        (
            "negative-empty",
            "fn main() { let b = BitSet.new(); let s = b.shifted_left(-1); println(s.count()); }"
                .into(),
            Some(PANIC),
        ),
        (
            "overflow-max",
            "fn main() { let mut b = BitSet.new(); b.set(1); let s = b.shifted_left(9223372036854775807); println(s.count()); }"
                .into(),
            Some(OVERFLOW),
        ),
    ]
}

#[test]
fn bitset_ops_interpreter() {
    for (tag, src, panic) in cases() {
        let file = program(&format!("interp-{tag}"), &src);
        check(run("__mir-run", &file), tag, panic);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[cfg(feature = "llvm")]
#[test]
fn bitset_ops_jit_and_aot() {
    for (tag, src, panic) in cases() {
        let file = program(&format!("native-{tag}"), &src);
        for mode in ["run", "__mir-llvm-run"] {
            check(run(mode, &file), mode, panic);
        }
        let dir = file.parent().unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(dir)
            .args(["build", "main.kara"])
            .output()
            .expect("karac build");
        assert!(
            out.status.success(),
            "{tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
        check(Command::new(exe).output().expect("AOT exe"), tag, panic);
        let _ = std::fs::remove_dir_all(dir);
    }
}
