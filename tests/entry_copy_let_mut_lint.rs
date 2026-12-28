//! B-2026-12-24-8: `let mut v = m.entry(k).or_insert(0)` warns.

use std::process::Command;

fn run_cmd(src: &str, cmd: &str) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!("karac-entrycopy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn run(src: &str) -> (bool, String) {
    run_cmd(src, "check")
}

#[test]
fn let_mut_or_insert_warns_and_controls_do_not() {
    for method in ["or_insert(0)", "or_insert_with(|| 0)"] {
        let src = format!(
            "fn main() {{ let mut m = Map.new(); let mut v = m.entry(1).{method}; v += 1; println(m.get(1) ?? 0); }}\n"
        );
        let (ok, out) = run(&src);
        assert!(ok, "{out}");
        assert_eq!(
            out.matches("warning[entry_copy_let_mut]").count(),
            1,
            "{out}"
        );
        let (ok, out) = run_cmd(&src, "__mir-run");
        assert!(ok && out.trim() == "0", "{out}");
    }
    let (ok, out) = run_cmd(
        "fn main() { let mut m = Map.new(); let v = m.entry(1).or_insert(0); *v += 1; println(m.get(1) ?? 0); }\n",
        "__mir-run",
    );
    assert!(ok && out.trim() == "1", "{out}");
    let (ok, out) = run_cmd(
        "fn main() { let mut m = Map.new(); let mut v: mut ref i64 = m.entry(1).or_insert(0); v += 1; println(m.get(1) ?? 0); }\n",
        "__mir-run",
    );
    assert!(ok && out.trim() == "1", "{out}");
    for src in [
        "fn main() { let mut m = Map.new(); let v = m.entry(1).or_insert(0); *v += 1; println(m.get(1) ?? 0); }\n",
        "fn main() { let mut m = Map.new(); let mut v: mut ref i64 = m.entry(1).or_insert(0); v += 1; println(m.get(1) ?? 0); }\n",
        "#[allow(entry_copy_let_mut)] fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); v += 1; println(m.get(1) ?? 0); }\n",
    ] {
        let (ok, out) = run(src);
        assert!(ok && !out.contains("warning[entry_copy_let_mut]"), "{out}");
    }
    // User-defined or_insert returning an owned value: no warning.
    let (ok, out) = run(
        "struct S { n: i64 } impl S { fn or_insert(self, x: i64) -> i64 { self.n + x } } fn main() { let s = S { n: 1 }; let mut v = s.or_insert(0); v += 1; println(v); }\n",
    );
    assert!(ok && !out.contains("warning[entry_copy_let_mut]"), "{out}");
    // User-defined mut-ref or_insert: no map claim.
    let (ok, out) = run(
        "struct Slot { n: i64 } impl Slot { fn or_insert(mut ref self, ignored: i64) -> mut ref i64 { mut ref self.n } } fn main() { let mut s = Slot { n: 5 }; let mut v = s.or_insert(0); v += 1; println(v); println(s.n); }\n",
    );
    assert!(ok && !out.contains("warning[entry_copy_let_mut]"), "{out}");
    // User-defined enum that shadows the prelude Entry, even at the same
    // generic arity, is not a map entry. Its own method returns a field.
    let src = "enum Entry[K, V] { Value(K, V, i64), Spare(K, V, i64) }
impl[K, V] Entry[K, V] {
    fn or_insert(mut ref self, ignored: i64) -> mut ref i64 {
        match self {
            Entry.Value(k, v, n) => mut ref n,
            Entry.Spare(k, v, n) => mut ref n,
        }
    }
}
fn main() {
    let mut s: Entry[i64, i64] = Entry.Value(0, 5, 9);
    let mut v = s.or_insert(0);
    v += 1;
    println(v);
}
";
    let (ok, out) = run(src);
    assert!(ok && !out.contains("warning[entry_copy_let_mut]"), "{out}");
    let (ok, out) = run_cmd(src, "__mir-run");
    assert!(ok && out.trim() == "10", "{out}");
    // Non-Copy entry value: binding keeps the reference, no warning.
    let (ok, out) = run(
        "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert([0]); v.push(1); println(m.get(1).map(|x| x.len()) ?? 0); }\n",
    );
    assert!(ok && !out.contains("warning[entry_copy_let_mut]"), "{out}");
}
