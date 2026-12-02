//! B-2026-12-02-3: `Pool.new`'s factory may suspend (it takes a lock, opens
//! a connection), and `acquire` suspends the calling task while it does
//! (docs/library/pool.md). `acquire` is Kāra over builtins, so the factory
//! is an ordinary call in it; check used to accept these and the run then
//! stopped ("no body for main.c0" in the interpreter, "a suspending function
//! value was called where it cannot wait" compiled). The new value's count
//! is held in a slot whose drop gives it back, so a factory that fails, or a
//! task cancelled while its factory waits, frees its place; the cancelled
//! case runs under ASan too.

mod common;

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-pool-factory-{name}-{}-{}",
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

/// `karac check` accepts `src`, and the interpreter (and, with the backend,
/// the compiled program and its ASan build) prints `want`.
fn accepted_and_prints(name: &str, src: &str, want: &str) {
    let check = karac(&["check"], name, src);
    assert!(
        check.status.success(),
        "{name}: check: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run", "__mir-llvm-asan"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let out = karac(&[cmd], name, src);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        // Only a failed link may skip: a refusal, a runtime error or a
        // sanitizer report fails (B-2026-11-21-8).
        if *cmd != "__mir-run"
            && common::link_or_skip(if out.status.success() {
                Ok(())
            } else {
                Err(err.clone())
            })
            .is_none()
        {
            continue;
        }
        assert!(out.status.success(), "{name}: {cmd}: {err}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            want,
            "{name}: {cmd}\n{src}"
        );
    }
}

#[test]
fn pool_factory_that_waits_lock() {
    // a factory that takes a lock.
    accepted_and_prints(
        "lock",
        r#"import std.pool.{Pool, PoolError};
import std.sync.{Mutex};
import std.time.{Duration};
struct Conn { id: i64 }
enum E { Refused }
fn main() {
    let m: Mutex[i64] = Mutex.new(0);
    let p: Pool[Conn, E] = Pool.new(|| { let g = m.lock(); *g.value += 1; Ok(Conn { id: *g.value }) }, 2, 2);
    let a = p.acquire(Duration.ms(50));
    println(a.is_ok());
}
"#,
        "true\n",
    );
}

#[test]
fn pool_factory_that_waits_connect() {
    // a factory that opens a connection, the ordinary connection pool.
    accepted_and_prints(
        "connect",
        r#"import std.pool.{Pool, PoolError};
import std.net.{TcpListener, TcpStream, NetError};
import std.time.{Duration};
fn main() {
    let l = TcpListener.bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let p: Pool[TcpStream, NetError] = Pool.new(|| TcpStream.connect(addr.as_str()), 2, 2);
    let a = p.acquire(Duration.ms(500));
    println(a.is_ok());
}
"#,
        "true\n",
    );
}

#[test]
fn pool_factory_that_waits_failed() {
    // a factory that fails after a wait counts nothing: the pool of one makes a second value.
    accepted_and_prints(
        "failed",
        r#"import std.pool.{Pool, PoolError};
import std.sync.{Mutex};
import std.time.{Duration};
struct Conn { id: i64 }
fn main() {
    let m: Mutex[i64] = Mutex.new(0);
    let p: Pool[Conn, String] = Pool.new(|| {
        let g = m.lock();
        *g.value += 1;
        if *g.value == 1 { Err("refused".to_string()) } else { Ok(Conn { id: *g.value }) }
    }, 1, 2);
    match p.acquire(Duration.ms(50)) {
        Err(PoolError.CreateFailed(e)) => println(f"first: {e}"),
        _ => println("first: other"),
    }
    match p.acquire(Duration.ms(50)) {
        Ok(c) => println(f"second: {c.val.id}"),
        Err(PoolError.Timeout) => println("second: timeout, the failed attempt kept its count"),
        Err(_) => println("second: other"),
    }
}
"#,
        "first: refused\nsecond: 2\n",
    );
}

#[test]
fn pool_factory_that_waits_two_tasks() {
    // two tasks acquire through a factory that takes a lock.
    accepted_and_prints(
        "two_tasks",
        r#"import std.pool.{Pool, PoolError};
import std.sync.{Mutex, TaskGroup};
import std.time.{Duration};
struct Conn { id: i64 }
fn main() {
    let m: Mutex[i64] = Mutex.new(0);
    let p: Pool[Conn, String] = Pool.new(|| {
        let g = m.lock();
        *g.value += 1;
        Ok(Conn { id: *g.value })
    }, 2, 4);
    let g = TaskGroup.new();
    let a = g.spawn(|| match p.acquire(Duration.ms(500)) { Ok(c) => c.val.id, Err(_) => -1 });
    let b = g.spawn(|| match p.acquire(Duration.ms(500)) { Ok(c) => c.val.id, Err(_) => -1 });
    let (x, y) = (a.join(), b.join());
    println(f"{x > 0 and y > 0}");
    let c = p.acquire(Duration.ms(50));
    match c {
        Ok(c) => println(f"reused {c.val.id <= 2}"),
        Err(_) => println("err"),
    }
}
"#,
        "true\nreused true\n",
    );
}

#[test]
fn pool_factory_that_waits_cancelled() {
    // a task cancelled while the factory waits gives its count back, so the pool of one lends again.
    accepted_and_prints(
        "cancelled",
        r#"import std.pool.{Pool, PoolError};
import std.sync.{Mutex, TaskGroup, Sender, Receiver};
import std.time.{Duration};
struct Conn { id: i64 }
impl Drop for Conn { fn drop(mut ref self) { println(f"close {self.id}"); } }
sync struct Gate { m: Mutex[i64] }
fn main() {
    let gate = Gate { m: Mutex.new(0) };
    let inner = gate.clone();
    let (tx, rx): (Sender[i64], Receiver[i64]) = channel(4);
    let p: Pool[Conn, String] = Pool.new(|| {
        let _ = tx.send(1);
        let g = inner.m.lock();
        *g.value += 1;
        Ok(Conn { id: *g.value })
    }, 1, 2);
    {
        let held = gate.m.lock();
        let g = TaskGroup.new();
        let h = g.spawn(|| match p.acquire(Duration.ms(500)) {
            Ok(c) => c.val.id,
            Err(_) => -1,
        });
        let _ = rx.recv();
        g.cancel();
        match h.try_join() {
            Ok(v) => println(f"ran {v}"),
            Err(_) => println("cancelled in the factory"),
        }
    }
    match p.acquire(Duration.ms(50)) {
        Ok(c) => println(f"got {c.val.id}"),
        Err(PoolError.Timeout) => println("timeout: the count leaked"),
        Err(_) => println("other"),
    }
}
"#,
        "cancelled in the factory\ngot 1\nclose 1\n",
    );
}
