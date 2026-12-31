//! Python insertion spelling on PriorityQueue: a targeted, safe mend.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-pq-append-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, source).unwrap();
    path
}

fn karac(mode: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(file)
        .output()
        .unwrap()
}

fn messages(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn require_success(out: &Output) {
    assert!(out.status.success(), "{}", messages(out));
}

const PROGRAM: &str = r#"fn main() {
    let mut lo: PriorityQueue[i64] = PriorityQueue.new();
    for x in [3, 1, 2].iter() { lo.append(*x); }
    let mut hi: PriorityQueue[i64] = PriorityQueue.max_first();
    hi.append(1);
    hi.append(3);
    println(lo.pop().unwrap());
    println(hi.pop().unwrap());
}
"#;
const WANT: &str = "1\n3\n";

fn mend(tag: &str) -> PathBuf {
    let path = fixture(tag, PROGRAM);
    let out = karac("check", &path);
    assert!(!out.status.success(), "unexpectedly accepted append");
    let msg = messages(&out);
    assert!(msg.contains("E0236") && msg.contains("`push(x)`"), "{msg}");
    require_success(&karac("fix", &path));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        PROGRAM.replace(".append(", ".push(")
    );
    require_success(&karac("check", &path));
    path
}

fn assert_output(out: Output) {
    require_success(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT);
}

#[test]
fn priority_queue_append_mends_to_push() {
    let path = mend("interp");
    assert_output(karac("__mir-run", &path));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn priority_queue_mend_runs_compiled() {
    let path = mend("compiled");
    for lane in ["run", "__mir-llvm-run"] {
        assert_output(karac(lane, &path));
    }
    let dir = path.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .unwrap();
    require_success(&out);
    assert_output(Command::new(exe).output().unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn priority_queue_append_does_not_edit_ambiguous_calls_or_trivia() {
    for (tag, call) in [
        ("none", "q.append()"),
        ("two", "q.append(1, 2)"),
        ("label", "q.append(x: 1)"),
        ("comment", "q.append(/* retain */1)"),
        ("spaced", "q.append( 1)"),
        ("paren", "(q).append(1)"),
        ("receiver_space", "q .append(1)"),
    ] {
        let src = format!(
            "fn main() {{ let mut q: PriorityQueue[i64] = PriorityQueue.new(); {call}; }}\n"
        );
        let path = fixture(tag, &src);
        let out = karac("check", &path);
        assert!(!out.status.success());
        assert!(messages(&out).contains("`push(x)`"), "{}", messages(&out));
        assert!(!karac("fix", &path).status.success());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

#[test]
fn defined_append_method_is_unchanged() {
    let src = r#"struct Bag { n: i64 }
impl Bag { fn append(mut ref self, x: i64) { self.n += x; } }
trait AddItem { fn append(mut ref self, x: i64); }
impl AddItem for PriorityQueue[i64] { fn append(mut ref self, x: i64) { self.push(x + 1); } }
fn main() {
    let mut b = Bag { n: 1 };
    b.append(2);
    let mut q: PriorityQueue[i64] = PriorityQueue.new();
    q.append(6);
    println(b.n);
    println(q.pop().unwrap());
}
"#;
    let path = fixture("defined", src);
    require_success(&karac("check", &path));
    require_success(&karac("fix", &path));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
    let out = karac("__mir-run", &path);
    require_success(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "3\n7\n");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn user_type_shadowing_priority_queue_gets_no_heap_hint() {
    let src = r#"struct PriorityQueue { n: i64 }
impl PriorityQueue { fn push(mut ref self, x: i64, y: i64) { self.n += x + y; } }
fn main() { let mut q = PriorityQueue { n: 1 }; q.append(2); }
"#;
    let path = fixture("shadow", src);
    let out = karac("check", &path);
    assert!(!out.status.success());
    assert!(messages(&out).contains("E0236"));
    assert!(!messages(&out).contains("`push(x)`"), "{}", messages(&out));
    assert!(!karac("fix", &path).status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn generic_user_priority_queue_with_one_argument_push_is_not_renamed() {
    let src = r#"#[allow(prelude_shadow)]
struct PriorityQueue[T] { n: T }
impl[T] PriorityQueue[T] { fn push(mut ref self, x: own T) { self.n = x; } }
fn main() { let mut q = PriorityQueue[i64] { n: 1 }; q.append(2); }
"#;
    let path = fixture("generic-shadow", src);
    let out = karac("check", &path);
    assert!(!out.status.success());
    let msg = messages(&out);
    assert!(msg.contains("E0236"), "{msg}");
    assert!(!msg.contains("`push(x)`"), "{msg}");
    assert!(!karac("fix", &path).status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
