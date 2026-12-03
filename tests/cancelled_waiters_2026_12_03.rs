//! Memory-safety sweep 10 (cancellation safety, core-semantics §11.9): a
//! task torn down at a wait gives back what it held or was queued for, so
//! the next task in line gets it. Each case runs on the interpreter and,
//! with the backend, compiled and under ASan.

mod common;

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-cancel-waiter-{name}-{}-{}",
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

/// A task cancelled while it waits in `acquire` no longer counts toward
/// `max_waiters`: the next caller waits its timeout rather than being turned
/// away `Busy`. Compiled, the count was left one too high (B-2026-12-03-14).
#[test]
fn pool_cancelled_waiter_leaves_the_waiter_count() {
    accepted_and_prints(
        "pool_cancelled_waiter_leaves_the_waiter_count",
        r#"import std.sync.{TaskGroup};
import std.time.{Duration, sleep};
import std.pool.{Pool, PoolError};
fn victim(p: ref Pool[i64, String]) -> i64 {
    let _ = p.acquire(Duration.ms(5000));
    1
}
fn show(r: ref Result[PooledConnection[i64], PoolError[String]]) {
    match r {
        Ok(_) => println("acquired"),
        Err(PoolError.Timeout) => println("timeout"),
        Err(PoolError.Busy) => println("busy"),
        Err(_) => println("other"),
    }
}
fn main() {
    let p: Pool[i64, String] = Pool.new(|| Ok(7), 1, 1);
    let held = p.acquire(Duration.ms(100)).unwrap();
    let vg = TaskGroup.new();
    let vh = vg.spawn(|| victim(p));
    sleep(Duration.ms(50));
    println("cancel");
    vg.cancel();
    println(f"victim {vh.try_join().is_err()}");
    let r = p.acquire(Duration.ms(100));
    show(r);
    println("end");
}
"#,
        "cancel\nvictim true\ntimeout\nend\n",
    );
}

/// A value held by a task torn down at a wait goes back to the pool and
/// wakes the task waiting for it.
#[test]
fn pool_slot_freed_by_a_teardown_wakes_a_waiter() {
    accepted_and_prints(
        "pool_slot_freed_by_a_teardown_wakes_a_waiter",
        r#"import std.sync.{TaskGroup};
import std.time.{Duration, sleep};
import std.pool.{Pool, PoolError};
fn victim(p: ref Pool[i64, String]) -> i64 {
    let c = p.acquire(Duration.ms(1000)).unwrap();
    sleep(Duration.ms(5000));
    1
}
fn peer(p: ref Pool[i64, String]) -> i64 {
    match p.acquire(Duration.ms(3000)) {
        Ok(_) => println("peer acquired"),
        Err(PoolError.Timeout) => println("peer timeout"),
        Err(PoolError.Busy) => println("peer busy"),
        Err(_) => println("peer other"),
    }
    2
}
fn main() {
    let p: Pool[i64, String] = Pool.new(|| Ok(7), 1, 4);
    let vg = TaskGroup.new();
    let pg = TaskGroup.new();
    let vh = vg.spawn(|| victim(p));
    sleep(Duration.ms(50));
    let ph = pg.spawn(|| peer(p));
    sleep(Duration.ms(50));
    println("cancel");
    vg.cancel();
    println(f"victim {vh.try_join().is_err()}");
    println(f"peer {ph.join()}");
    println("end");
}
"#,
        "cancel\nvictim true\npeer acquired\npeer 2\nend\n",
    );
}

/// A `MutexGuard` held by a task torn down at a wait unlocks, and the task
/// waiting on the lock gets it.
#[test]
fn mutex_guard_freed_by_a_teardown_wakes_a_waiter() {
    accepted_and_prints(
        "mutex_guard_freed_by_a_teardown_wakes_a_waiter",
        r#"import std.sync.{TaskGroup, Mutex};
import std.time.{Duration, sleep};
fn victim(m: ref Mutex[i64]) -> i64 {
    let g = m.lock();
    sleep(Duration.ms(5000));
    1
}
fn peer(m: ref Mutex[i64]) -> i64 {
    let g = m.lock();
    println("peer locked");
    2
}
fn main() {
    let m = Mutex.new(0);
    let vg = TaskGroup.new();
    let pg = TaskGroup.new();
    let vh = vg.spawn(|| victim(m));
    sleep(Duration.ms(50));
    let ph = pg.spawn(|| peer(m));
    sleep(Duration.ms(50));
    println("cancel");
    vg.cancel();
    println(f"victim {vh.try_join().is_err()}");
    println(f"peer {ph.join()}");
    println("end");
}
"#,
        "cancel\nvictim true\npeer locked\npeer 2\nend\n",
    );
}

/// A task cancelled while it waits in `Semaphore.acquire` takes no later
/// `release`'s permit.
#[test]
fn semaphore_cancelled_waiter_takes_no_permit() {
    accepted_and_prints(
        "semaphore_cancelled_waiter_takes_no_permit",
        r#"import std.sync.{TaskGroup, Semaphore, SemaphoreError};
import std.time.{Duration, sleep};
fn victim(s: ref Semaphore) -> i64 {
    let _ = s.acquire(5000);
    println("UNREACHABLE");
    1
}
fn main() {
    let s = Semaphore.new(0);
    let vg = TaskGroup.new();
    let vh = vg.spawn(|| victim(s));
    sleep(Duration.ms(50));
    println("cancel");
    vg.cancel();
    println(f"victim {vh.try_join().is_err()}");
    s.release();
    println(f"main got {s.acquire(200).is_ok()}");
    println("end");
}
"#,
        "cancel\nvictim true\nmain got true\nend\n",
    );
}

/// A task cancelled while it waits in `recv` takes no later message.
#[test]
fn channel_cancelled_receiver_takes_no_message() {
    accepted_and_prints(
        "channel_cancelled_receiver_takes_no_message",
        r#"import std.sync.{Receiver, Sender, TaskGroup};
import std.time.{Duration, sleep};
fn victim(rx: ref Receiver[i64]) -> i64 {
    let _ = rx.recv();
    println("UNREACHABLE");
    1
}
fn main() {
    let (tx, rx): (Sender[i64], Receiver[i64]) = channel(1);
    let vg = TaskGroup.new();
    let vh = vg.spawn(|| victim(rx));
    sleep(Duration.ms(50));
    println("cancel");
    vg.cancel();
    println(f"victim {vh.try_join().is_err()}");
    let _ = tx.send(5);
    println(f"main got {rx.try_recv()}");
    println("end");
}
"#,
        "cancel\nvictim true\nmain got Some(5)\nend\n",
    );
}
