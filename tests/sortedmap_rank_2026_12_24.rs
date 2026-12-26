//! B-2026-12-24-13: `SortedMap.rank(key)` counts keys below `key`.

use std::process::{Command, Stdio};

const PROGRAM: &str = r#"#[derive(Clone, PartialEq, Eq)]
struct Desc { k: i64 }
impl PartialOrd for Desc {
    fn partial_cmp(ref self, other: ref Desc) -> Option[Ordering] {
        Some(self.cmp(other))
    }
}
impl Ord for Desc {
    fn cmp(ref self, other: ref Desc) -> Ordering { other.k.cmp(self.k) }
}
fn main() {
    let mut m: SortedMap[i64, i64] = SortedMap.new();
    m[10] = 1;
    m[20] = 2;
    m[30] = 3;
    println(f"{m.rank(0)} {m.rank(10)} {m.rank(15)} {m.rank(30)} {m.rank(99)}");
    let e: SortedMap[i64, i64] = SortedMap.new();
    println(e.rank(5));

    let mut many: SortedMap[i64, i64] = SortedMap.new();
    for i in 0..131 {
        let k = (i * 37 % 131) * 2;
        many[k] = i;
    }
    println(f"{many.rank(-1)} {many.rank(0)} {many.rank(1)} {many.rank(100)} {many.rank(101)} {many.rank(260)} {many.rank(261)}");
    many[2] = 999;
    many.remove(4);
    many.remove(200);
    println(f"{many.rank(100)} {many.rank(201)} {many.rank(261)} {many.len()}");

    let mut desc: SortedMap[Desc, i64] = SortedMap.new();
    desc[Desc { k: 10 }] = 1;
    desc[Desc { k: 30 }] = 3;
    desc[Desc { k: 20 }] = 2;
    let a = desc.rank(Desc { k: 99 });
    let b = desc.rank(Desc { k: 30 });
    let c = desc.rank(Desc { k: 25 });
    let d = desc.rank(Desc { k: 10 });
    let e = desc.rank(Desc { k: 0 });
    println(f"{a} {b} {c} {d} {e}");
}
"#;
const EXPECTED: &str = "0 0 1 2 3\n0\n0 0 1 50 51 130 131\n49 99 129 129\n0 0 1 2 3\n";

#[test]
fn sortedmap_rank_counts_below() {
    let dir = std::env::temp_dir().join(format!("karac-sortedmap-rank-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp directory");
    let path = dir.join("main.kara");
    std::fs::write(&path, PROGRAM).expect("write");
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run", "run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg(b)
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .expect("karac");
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).as_ref()
            ),
            (Some(0), EXPECTED),
            "{b}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(feature = "llvm")]
    {
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&dir)
            .args(["build", "main.kara"])
            .output()
            .expect("build");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let executable = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
        let out = Command::new(executable)
            .output()
            .expect("native executable");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
