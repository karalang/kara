//! B-2026-12-02-11: a pool calls its factory and its health check from
//! every task that acquires from it, so `Pool.new`'s `create_fn` and
//! `with_health_check`'s `check` are `+ CrossTask` (docs/library/pool.md,
//! core semantics §6.3). One that captures a `shared` value is refused with
//! E_NOT_CROSS_TASK at the call, naming the capture and pointing at a
//! `sync` type or a plain capture; check used to accept it, as the pool
//! kept the closure erased where the rule could not see it. A factory that
//! captures plain values, or a `sync` value with a `Mutex` inside, stays
//! accepted and runs.

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-pool-cross-task-{name}-{}-{}",
        args[0].trim_start_matches('_'),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

const HEAD: &str = "import std.pool.{Pool, PoolError};
import std.sync.{Mutex, TaskGroup};
import std.time.{Duration};
shared struct Count { mut n: i64 }
sync struct Gate { m: Mutex[i64] }
struct Conn { id: i64 }
";

#[test]
fn pool_closure_that_captures_a_shared_value_is_e_not_cross_task() {
    // (name, main's body, the position E_NOT_CROSS_TASK points at, the
    // phrases its text holds)
    for (name, body, at, says) in [
        (
            "factory",
            "let c = Count { n: 0 }; let k = c.clone(); let p: Pool[Conn, String] = Pool.new(|| { k.n += 1; Ok(Conn { id: k.n }) }, 4, 4);",
            "7:93",
            [
                "the factory passed to `Pool.new` is called by every task that acquires from the pool",
                "captures `k` (type `Count`)",
                "with `Mutex[T]` or `Atomic[T]`",
                "or capture a plain value the factory needs",
            ],
        ),
        (
            "health_check",
            "let c = Count { n: 0 }; let k = c.clone(); let p: Pool[Conn, String] = Pool.new(|| Ok(Conn { id: 1 }), 4, 4).with_health_check(|x| k.n > x.id);",
            "7:140",
            [
                "the health check passed to `Pool.with_health_check` is called by every task",
                "captures `k` (type `Count`)",
                "with `Mutex[T]` or `Atomic[T]`",
                "or capture a plain value the health check needs",
            ],
        ),
    ] {
        let src = format!("{HEAD}fn main() {{ {body} }}\n");
        let out = karac(&["check"], name, &src);
        let all = text(&out);
        assert!(!out.status.success(), "{name}: check accepted it:\n{all}");
        assert!(
            all.contains("E_NOT_CROSS_TASK") && all.contains(&format!("main.kara:{at}: ")),
            "{name}: want E_NOT_CROSS_TASK at {at}, got:\n{all}"
        );
        for s in says {
            assert!(all.contains(s), "{name}: want {s:?} in:\n{all}");
        }
    }
}

#[test]
fn pool_closure_that_captures_cross_task_values_is_accepted() {
    // (name, main's body, its output)
    for (name, body, want) in [
        (
            "plain_capture",
            "let base = 40; let label = \"db\".to_string(); let p: Pool[Conn, String] = Pool.new(|| Ok(Conn { id: base + label.len() }), 2, 2).with_health_check(|c| c.id > base); match p.acquire(Duration.ms(50)) { Ok(c) => println(c.val.id), Err(_) => println(\"err\") }",
            "42",
        ),
        (
            "sync_capture_across_tasks",
            "let gate = Gate { m: Mutex.new(0) }; let inner = gate.clone(); let p: Pool[Conn, String] = Pool.new(|| { let g = inner.m.lock(); *g.value += 1; Ok(Conn { id: *g.value }) }, 2, 4); let g = TaskGroup.new(); let a = g.spawn(|| match p.acquire(Duration.ms(500)) { Ok(c) => c.val.id, Err(_) => -1 }); println(a.join() > 0); let n = gate.m.lock(); println(*n.value);",
            "true\n1",
        ),
        (
            "named_function",
            "let p: Pool[Conn, String] = Pool.new(connect, 2, 2); match p.acquire(Duration.ms(50)) { Ok(c) => println(c.val.id), Err(_) => println(\"err\") }",
            "7",
        ),
    ] {
        let src =
            format!("{HEAD}fn connect() -> Result[Conn, String] {{ Ok(Conn {{ id: 7 }}) }}\nfn main() {{ {body} }}\n");
        let out = karac(&["check"], name, &src);
        assert!(out.status.success(), "{name}: check refused it:\n{}", text(&out));
        let out = karac(&["__mir-run"], name, &src);
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim_end() == want,
            "{name}: want {want:?}, the run:\n{}",
            text(&out)
        );
    }
}
