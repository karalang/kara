//! B-2026-12-25-5: bare Python names name the Kara spelling.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn program(src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-pyname-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    file
}

fn karac(cmd: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(file)
        .current_dir(file.parent().unwrap())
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

#[test]
fn bare_python_names_hint() {
    for (src, hint) in [
        (
            "fn main() { let c = Counter([1, 2]); }\n",
            "entry(x).or_insert",
        ),
        ("fn main() { println(hex(255)); }\n", "{n:x}"),
        ("fn main() { let s = reduce([1, 2]); }\n", "fold(init, f)"),
        (
            "fn main() { let m = itertools; }\n",
            "v.combinations_eager(k)",
        ),
        ("fn main() { let m = math; }\n", "x.hypot(y)"),
        (
            "fn main() { let m = statistics; }\n",
            "average the middle two for even length",
        ),
        ("fn main() { let m = chain; }\n", "a.iter().chain(b.iter())"),
        (
            "fn main() { let m = os; }\n",
            "commonprefix` is a text prefix scan",
        ),
        (
            "fn main() { let m = defaultdict; }\n",
            "eagerly evaluated default",
        ),
        ("fn main() { let m = deque; }\n", "VecDeque.new()"),
        (
            "fn main() { let m = OrderedDict; }\n",
            "keep insertion order separately",
        ),
        ("fn main() { let m = namedtuple; }\n", "struct"),
    ] {
        let file = program(src);
        let out = karac("check", &file);
        let text = messages(&out);
        assert!(!out.status.success(), "{src}: {text}");
        assert!(
            text.contains("E0100") && text.contains(hint),
            "{src}: {text}"
        );
        let fix = karac("fix", &file);
        assert!(!fix.status.success(), "{src}: {}", messages(&fix));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

fn runs(src: &str, want: &str) {
    let file = program(src);
    let check = karac("check", &file);
    assert!(check.status.success(), "{}", messages(&check));
    let run = karac("__mir-run", &file);
    assert!(run.status.success(), "{}", messages(&run));
    assert_eq!(String::from_utf8_lossy(&run.stdout), want);
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn hints_use_working_kara_and_leave_defined_names_alone() {
    runs(
        r#"fn main() {
        let xs = [1, 2, 1];
        let mut m = Map.new();
        for x in xs { *m.entry(x).or_insert(0) += 1; }
        println(m[1]);
        let n = 255;
        println(f"{n:x}");
        let xs2 = [1, 2, 3];
        let init = 0;
        let f: Fn(i64, i64) -> i64 = |a, b| a + b;
        println(xs2.iter().fold(init, f));
    }"#,
        "2\nff\n6\n",
    );
    runs(
        r#"struct Counter { n: i64 }
    fn hex(x: i64) -> i64 { x + 1 }
    fn reduce(x: i64) -> i64 { x + 2 }
    fn main() {
        let c = Counter { n: 7 };
        println(c.n);
        println(hex(1));
        println(reduce(2));
    }"#,
        "7\n2\n4\n",
    );
    runs(
        r#"import std.path;
    fn main() {
        let a = [1, 2, 3];
        let b = [4, 5];
        println(a.combinations_eager(2).len());
        println(path.join("a", "b"));
        println((3.0).hypot(4.0));
        println(a.iter().product());
        println(a.iter().chain(b.iter()).count());
        let mat = [[1, 2], [3, 4]];
        let flat: Vec[i64] = mat.iter().flat_map(|v| v.iter()).collect();
        println(flat.len());
        println(f64.INFINITY > 1.0);
    }"#,
        "3\na/b\n5.0\n6\n5\n4\ntrue\n",
    );
    runs(
        r#"struct OrderedDict { n: i64 }
    fn defaultdict(x: i64) -> i64 { x + 1 }
    fn deque(x: i64) -> i64 { x + 2 }
    fn namedtuple(x: i64) -> i64 { x + 3 }
    fn main() {
        let d = OrderedDict { n: 7 };
        println(d.n);
        println(defaultdict(1));
        println(deque(1));
        println(namedtuple(1));
    }"#,
        "7\n2\n3\n4\n",
    );
    runs(
        r#"fn main() {
        let mut m: Map[i64, i64] = Map.new();
        let mut order: Vec[i64] = [];
        for k in [3, 1, 3] {
            if not m.contains_key(k) { order.push(k); }
            *m.entry(k).or_insert(0) += 1;
        }
        println(order);
        println(m[3]);
        let mut q: VecDeque[i64] = VecDeque.new();
        q.push_back(9);
        println(q.pop_front());
    }"#,
        "[3, 1]\n2\nSome(9)\n",
    );
    let file = program("fn main() { let n = int(\"3\"); }\n");
    let check = karac("check", &file);
    let text = messages(&check);
    assert!(!check.status.success(), "{text}");
    assert!(
        text.contains("s.parse()") && !text.contains("f64.INFINITY"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
    let file = program("fn main() { let value = 7; println(valu); }\n");
    let check = karac("check", &file);
    assert!(!check.status.success());
    assert!(
        messages(&check).contains("did you mean 'value'?"),
        "{}",
        messages(&check)
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
