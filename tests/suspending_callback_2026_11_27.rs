//! B-2026-11-27-61: a closure or function that suspends (it takes a `Mutex`
//! lock, sends or receives on a channel, joins a task) handed to a library
//! native that calls it synchronously is refused by `karac check` with
//! E0426, at the closure, as the build has always refused it
//! (docs/library/concurrency.md, Function values that suspend). The family
//! is the coroutine transform's own rule (`passed_to_natives`): every native
//! that is handed a function value that suspends, but a task's spawn. Each
//! member is pinned here, and so are the library methods written in Kāra,
//! which run a suspending function and stay accepted.

use std::path::PathBuf;
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str, src: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "karac-suspending-callback-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.kara"), src).unwrap();
        Scratch(dir)
    }

    fn karac(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&self.0)
            .args(args)
            .arg("main.kara")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A program whose `main` runs `body` (one line) after making a lock `m`, a
/// vector `v` and a channel `(tx, rx)` holding eight values.
fn program(body: &str) -> String {
    format!(
        "import std.sync.{{Mutex, OnceCell, OnceLock, TaskGroup, Sender, Receiver}};
fn wait_cmp(a: i64, b: i64) -> Ordering with suspends {{ a.cmp(b) }}
fn main() {{
    let m: Mutex[i64] = Mutex.new(0);
    let mut v: Vec[i64] = [5, 3, 9, 1, 7];
    let (tx, rx): (Sender[i64], Receiver[i64]) = channel(16);
    for i in 0..8 {{ let _ = tx.send(i); }}
    {body}
    println(v.len());
}}
"
    )
}

#[test]
fn suspending_closure_passed_to_a_synchronous_native_is_e0426() {
    // (name, line 8 of the program, the column of the call E0426 points at
    // (MIR keeps a closure's position as its call's), the method the message
    // names)
    for (name, body, col, method) in [
        (
            "sort_by",
            "v.sort_by(|a, b| { let _g = m.lock(); a.cmp(b) });",
            5,
            "Vec.sort_by",
        ),
        (
            "sort_by_recv",
            "v.sort_by(|a, b| { let _ = rx.recv(); a.cmp(b) });",
            5,
            "Vec.sort_by",
        ),
        (
            "sort_by_key",
            "v.sort_by_key(|a| { let _g = m.lock(); a });",
            5,
            "Vec.sort_by_key",
        ),
        (
            "retain",
            "v.retain(|a| { let _g = m.lock(); a > 2 });",
            5,
            "Vec.retain",
        ),
        (
            "sorted_by",
            "let w = v.sorted_by(|a, b| { let _ = tx.send(1); a.cmp(b) });",
            13,
            "Vec.sorted_by",
        ),
        (
            "sorted_by_key",
            "let w = v.sorted_by_key(|a| { let _g = m.lock(); a });",
            13,
            "Vec.sorted_by_key",
        ),
        (
            "from_fn",
            "let w: Vec[i64] = Vec.from_fn(3, |i| { let _g = m.lock(); i });",
            23,
            "Vec.from_fn",
        ),
        (
            "once_cell",
            "let c: OnceCell[i64] = OnceCell.new(); let _ = c.get_or_init(|| { let _g = m.lock(); 4 });",
            52,
            "OnceCell.get_or_init",
        ),
        (
            "once_lock",
            "let c: OnceLock[i64] = OnceLock.new(); let _ = c.get_or_init(|| { let _g = m.lock(); 4 });",
            52,
            "OnceLock.get_or_init",
        ),
        (
            "map_or_insert_with",
            "let mut mp: Map[i64, i64] = Map.new(); let _ = mp.entry(1).or_insert_with(|| { let _g = m.lock(); 5 });",
            52,
            "Map.entry(k).or_insert_with",
        ),
        (
            "sorted_map_or_insert_with",
            "let mut mp: SortedMap[i64, i64] = SortedMap.new(); let _ = mp.entry(1).or_insert_with(|| { let _ = rx.recv(); 5 });",
            64,
            "SortedMap.entry(k).or_insert_with",
        ),
        (
            "and_modify",
            "let mut mp: Map[i64, i64] = Map.new(); mp.entry(1).and_modify(|x| { let _g = m.lock(); *x += 1; }).or_insert(0);",
            44,
            "Entry.and_modify",
        ),
        (
            "join",
            "v.sort_by(|a, b| { let g = TaskGroup.new(); let h = g.spawn(|| 1); let _ = h.join(); a.cmp(b) });",
            5,
            "Vec.sort_by",
        ),
    ] {
        let s = Scratch::new(name, &program(body));
        let (ok, out) = s.karac(&["check"]);
        assert!(!ok, "{name}: check accepted a suspending callback:\n{out}");
        let at = format!("main.kara:8:{col}: ");
        assert!(
            out.contains("E0426") && out.contains(&at) && out.contains(&format!("`{method}`")),
            "{name}: want E0426 at 8:{col} naming `{method}`, got:\n{out}"
        );
        assert!(
            out.contains("calls it synchronously, where it cannot wait")
                && !out.contains("main.c0"),
            "{name}: the message:\n{out}"
        );
        // The build refuses the same program, as it did before check could.
        let (ok, out) = s.karac(&["__mir-run"]);
        assert!(
            !ok && out.contains("which calls it where it cannot wait"),
            "{name}: the run:\n{out}"
        );
    }
}

#[test]
fn suspending_function_item_passed_to_sort_by_is_named() {
    let s = Scratch::new(
        "fn_item",
        &program("v.sort_by(|a, b| wait_cmp(a, b)); let _ = v.sorted_by(wait_cmp);"),
    );
    let (ok, out) = s.karac(&["check", "--output=json"]);
    assert!(!ok, "check accepted it:\n{out}");
    assert!(
        out.contains("\"E0426\"") && out.contains("`wait_cmp` suspends"),
        "want E0426 naming `wait_cmp`:\n{out}"
    );
}

#[test]
fn library_methods_written_in_kara_run_a_suspending_closure() {
    // Option.map / unwrap_or_else, Result.map, the iterator adapters,
    // VecDeque.retain and String.retain are library source, which become
    // coroutines themselves, and a task's spawn runs its closure as a task.
    let body = "let o: Option[i64] = Some(1);
    let a = o.map(|x| { let _g = m.lock(); x + 1 }).unwrap_or_else(|| { let _g = m.lock(); 0 });
    let r: Result[i64, i64] = Ok(2);
    let b = r.map(|x| { let _ = rx.recv(); x }).unwrap_or(0);
    let c = v.iter().filter(|x| { let _g = m.lock(); *x > 2 }).map(|x| { let _ = rx.recv(); *x }).count();
    let d = v.iter().any(|x| { let _g = m.lock(); *x == 9 });
    let mut q: VecDeque[i64] = VecDeque.new();
    q.push_back(1);
    q.push_back(-1);
    q.retain(|x| { let _ = rx.recv(); x > 0 });
    let mut s = f\"ab{1}\";
    s.retain(|ch| { let _g = m.lock(); ch != 'b' });
    let g = TaskGroup.new();
    let h = g.spawn(|| { let gd = m.lock(); *gd.value + 40 });
    println(f\"{a} {b} {c} {d} {q.len()} {s} {h.join()}\");";
    let s = Scratch::new("kara_bodied", &program(body));
    let (ok, out) = s.karac(&["check"]);
    assert!(ok, "check refused library source that may suspend:\n{out}");
    let (ok, out) = s.karac(&["__mir-run"]);
    assert!(ok && out.contains("2 2 4 true 1 a1 40"), "the run:\n{out}");
}

#[test]
fn suspending_closure_handed_to_with_provider_is_accepted() {
    // `with_provider[R](p, f)` is a body-less call in check's MIR, but a
    // build specialises it into a direct call of `f`'s copy before the
    // coroutine transform, so `f` may suspend (here, a `par` in it).
    let s = Scratch::new(
        "with_provider",
        "pub trait Reader { fn get(ref self) -> i64; }
pub struct Data { x: i64 }
impl Reader for Data { fn get(ref self) -> i64 { self.x } }
pub effect resource D: Reader;
fn main() {
    let p = Data { x: 100 };
    with_provider[D](p, || {
        let (a, b) = par { D.get(), D.get() };
        println(a + b);
    });
}
",
    );
    let (ok, out) = s.karac(&["check"]);
    assert!(
        ok,
        "check refused a suspending closure in with_provider:\n{out}"
    );
    let (ok, out) = s.karac(&["__mir-run"]);
    assert!(ok && out.contains("200"), "the run:\n{out}");
}
