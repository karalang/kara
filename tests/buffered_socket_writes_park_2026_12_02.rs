//! B-2026-12-02-238: a `BufWriter` over a `TcpStream` parks its task while the
//! connection's send buffer is full, as the stream's own `write` does
//! (core-semantics §11.8). It held the worker: with one worker, a client
//! that wrote more than the socket holds to a server task that had not
//! read yet waited for a read that could never run.
//!
//! Each program accepts in a server task that sleeps a second before it
//! reads, spawns a ticker that prints three times 100 ms apart, and writes
//! 8 MiB (more than loopback buffers, about 4 MB) through the buffer: the
//! write can finish only once the server reads, so the ticks come first.
#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

fn run(name: &str, mut cmd: Command) -> Output {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if start.elapsed() > DEADLINE {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("{name} hung\n{}", String::from_utf8_lossy(&out.stdout));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn scratch(name: &str, src: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-buffered-socket-writes-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    (dir, file)
}

fn karac(file: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_karac"));
    c.env("KARAC_MIR_COROUTINES", "1").args(args).arg(file);
    c
}

const HEAD: &str = r#"
import std.io.{BufWriter};
import std.net.{TcpListener, TcpStream};
import std.sync.{TaskGroup};
fn ticks() {
    let mut i = 0;
    while i < 3 {
        sleep_ms(100);
        println(f"tick {i}");
        i += 1;
    }
}
fn count(conn: own TcpStream) -> i64 {
    sleep_ms(1000);
    let mut buf: Array[u8, 65536] = [0u8; 65536];
    let mut n = 0;
    loop {
        let k = conn.read(mut buf).unwrap();
        if k == 0 {
            break;
        }
        n += k;
    }
    n
}
fn main() {
    let l = TcpListener.bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let group = TaskGroup.new();
    let server = group.spawn(|| count(l.accept().unwrap()));
    let t = group.spawn(|| ticks());
    let w = BufWriter.new(TcpStream.connect(addr).unwrap());
    let chunk: Vec[u8] = Vec.filled(65536, 7u8);
"#;

const TAIL: &str = r#"    drop(w);
    println("wrote");
    t.join();
    println(f"done {server.join()}");
}
"#;

/// Each call and the body that makes it: `write_all` of chunks as long as
/// the buffer and more (straight to the socket, resumed where a full
/// socket stopped it) and then a short write and the `flush` that sends
/// it; `write` of chunks shorter than the buffer, which go out as the
/// buffer fills. Both send 8 MiB and 4 bytes.
fn calls() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "write_all_and_flush",
            r#"    let mut i = 0;
    while i < 128 {
        w.write_all(chunk.as_slice()).unwrap();
        i += 1;
    }
    w.write_all("tail".bytes()).unwrap();
    w.flush().unwrap();
"#,
        ),
        (
            "write",
            r#"    let total = 8388612;
    let mut sent = 0;
    while sent < total {
        let want = if total - sent < 5000 { total - sent } else { 5000 };
        sent += w.write(chunk[0..want]).unwrap();
    }
    w.flush().unwrap();
"#,
        ),
    ]
}

const WANT: &str = "tick 0\ntick 1\ntick 2\nwrote\ndone 8388612\n";

/// The interpreter: each write that finds the socket full parks.
#[test]
fn a_buffered_socket_write_parks_its_task_interpreted() {
    let mut wrong = Vec::new();
    for (name, body) in calls() {
        let (dir, file) = scratch(&format!("interp-{name}"), &format!("{HEAD}{body}{TAIL}"));
        let out = run(name, karac(&file, &["__mir-run"]));
        let _ = std::fs::remove_dir_all(&dir);
        let got = String::from_utf8_lossy(&out.stdout).to_string();
        if !out.status.success() || got != WANT {
            wrong.push(format!(
                "{name}: {got:?} {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The compiled build with one worker, where a write that held the worker
/// never let the server read.
#[test]
fn a_buffered_socket_write_parks_its_task_compiled() {
    let mut wrong = Vec::new();
    for (name, body) in calls() {
        let (dir, file) = scratch(&format!("built-{name}"), &format!("{HEAD}{body}{TAIL}"));
        let exe = dir.join("main");
        let built = karac(&file, &["build", "--mir"])
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&built.stderr).to_string();
        assert!(
            built.status.success() || err.contains("Linker failed"),
            "{name} does not build: {err}"
        );
        if common::link_or_skip(if built.status.success() {
            Ok(())
        } else {
            Err(err)
        })
        .is_none()
        {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let mut cmd = Command::new(&exe);
        cmd.env("KARAC_THREADS", "1");
        let out = run(name, cmd);
        let _ = std::fs::remove_dir_all(&dir);
        let got = String::from_utf8_lossy(&out.stdout).to_string();
        if !out.status.success() || got != WANT {
            wrong.push(format!(
                "{name}: {got:?} {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Outside any task the buffer writes as it did: every byte arrives, the
/// last of them when the drop flushes and closes the connection.
#[test]
fn a_buffered_socket_write_outside_a_task_carries_every_byte() {
    let src = r#"
import std.io.{BufWriter};
import std.net.{TcpListener, TcpStream};
fn main() {
    let l = TcpListener.bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let c = TcpStream.connect(addr).unwrap();
    let conn = l.accept().unwrap();
    let w = BufWriter.new(c);
    let line = "0123456789abcdef".bytes();
    let mut i = 0;
    while i < 1000 {
        w.write_all(line).unwrap();
        i += 1;
    }
    drop(w);
    let mut buf: Array[u8, 4096] = [0u8; 4096];
    let mut n = 0;
    loop {
        let k = conn.read(mut buf).unwrap();
        if k == 0 {
            break;
        }
        n += k;
    }
    println(f"{n}");
}
"#;
    let (dir, file) = scratch("plain", src);
    let out = run("plain", karac(&file, &["__mir-run"]));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "16000\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let exe = dir.join("main");
    let built = karac(&file, &["build", "--mir"])
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&built.stderr).to_string();
    if common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(err)
    })
    .is_some()
    {
        let out = run("plain-built", Command::new(&exe));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "16000\n");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
