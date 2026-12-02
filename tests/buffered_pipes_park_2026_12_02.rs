//! B-2026-11-27-76: a `BufReader` over a child's stdout or stderr and a
//! `BufWriter` over its stdin park their task while the pipe is empty or
//! full, as the pipe's own reads and writes do (core-semantics §11.8,
//! B-2026-11-27-75). They held the worker: with one worker no other task
//! ran until the child had written or read. Each program spawns a ticker
//! that prints three times 100 ms apart and then makes one buffered call on
//! a child that sleeps a second first: a call that parks lets the ticks
//! out before it returns.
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
        "karac-buffered-pipes-park-{name}-{}",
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
import std.io.{BufReader, BufWriter};
import std.process.{Command, Stdio};
import std.sync.{TaskGroup};
fn ticks() {
    let mut i = 0;
    while i < 3 {
        sleep_ms(100);
        println(f"tick {i}");
        i += 1;
    }
}
fn main() {
    let group = TaskGroup.new();
    let t = group.spawn(|| ticks());
"#;

const TAIL: &str = "    t.join();\n}\n";

/// A child that sleeps, then writes two lines to stdout.
const TWO_LINES: &str = r#"Command.new("sh").arg("-c").arg("sleep 1; printf 'ab\ncd\n'").stdout(Stdio.piped()).spawn().unwrap()"#;

/// Each call, the line its program ends with after the three ticks, and
/// the body that makes it.
fn calls() -> Vec<(&'static str, &'static str, String)> {
    vec![
        (
            "lines",
            "done ab,cd",
            format!(
                r#"    let child = {TWO_LINES};
    let mut got = Vec.new();
    for line in BufReader.new(child.stdout().unwrap()).lines() {{
        got.push(line.unwrap());
    }}
    child.wait().unwrap();
    println(f"done {{got[0]}},{{got[1]}}");
"#
            ),
        ),
        (
            "lines_of_stderr",
            "done 2",
            r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; printf 'x\ny\n' >&2").stderr(Stdio.piped()).spawn().unwrap();
    let mut n = 0;
    for line in BufReader.new(child.stderr().unwrap()).lines() {
        line.unwrap();
        n += 1;
    }
    child.wait().unwrap();
    println(f"done {n}");
"#
            .to_string(),
        ),
        (
            "read_line",
            "done ab|",
            format!(
                r#"    let child = {TWO_LINES};
    let r = BufReader.new(child.stdout().unwrap());
    let mut s = String.new();
    r.read_line(mut s).unwrap();
    child.wait().unwrap();
    println(f"done {{s.trim()}}|");
"#
            ),
        ),
        (
            "read_to_string",
            "done 6",
            format!(
                r#"    let child = {TWO_LINES};
    let r = BufReader.new(child.stdout().unwrap());
    let mut s = String.new();
    r.read_to_string(mut s).unwrap();
    child.wait().unwrap();
    println(f"done {{s.len()}}");
"#
            ),
        ),
        (
            "read",
            "done 97",
            format!(
                r#"    let child = {TWO_LINES};
    let r = BufReader.new(child.stdout().unwrap());
    let mut b: Array[u8, 4] = [0u8; 4];
    let n = r.read(mut b).unwrap();
    child.wait().unwrap();
    println(f"done {{b[0]}}");
"#
            ),
        ),
        (
            "fill_buf",
            "done true",
            format!(
                r#"    let child = {TWO_LINES};
    let mut r = BufReader.new(child.stdout().unwrap());
    let n = r.fill_buf().unwrap().len();
    child.wait().unwrap();
    println(f"done {{n > 0}}");
"#
            ),
        ),
        // 1 MiB is more than a pipe holds, so the buffer's writes find it
        // full while the child sleeps; `wc -c` counts what arrived.
        (
            "write_all",
            "done 1048576",
            r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; wc -c").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap();
    let w = BufWriter.new(child.stdin().unwrap());
    let big: Vec[u8] = Vec.filled(1048576, 7u8);
    w.write_all(big.as_slice()).unwrap();
    w.flush().unwrap();
    drop(w);
    let mut s = String.new();
    child.stdout().unwrap().read_to_string(mut s).unwrap();
    child.wait().unwrap();
    println(f"done {s.trim()}");
"#
            .to_string(),
        ),
        (
            "write",
            "done 1048576",
            r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; wc -c").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap();
    let w = BufWriter.new(child.stdin().unwrap());
    let chunk: Vec[u8] = Vec.filled(5000, 7u8);
    let mut sent = 0;
    while sent < 1048576 {
        let want = if 1048576 - sent < 5000 { 1048576 - sent } else { 5000 };
        sent += w.write(chunk[0..want]).unwrap();
    }
    w.flush().unwrap();
    drop(w);
    let mut s = String.new();
    child.stdout().unwrap().read_to_string(mut s).unwrap();
    child.wait().unwrap();
    println(f"done {s.trim()}");
"#
            .to_string(),
        ),
    ]
}

fn expected(tail: &str) -> String {
    format!("tick 0\ntick 1\ntick 2\n{tail}\n")
}

/// The interpreter: each buffered call parks, so the ticks come first.
#[test]
fn every_buffered_pipe_wait_parks_its_task_interpreted() {
    let mut wrong = Vec::new();
    for (name, tail, body) in calls() {
        let (dir, file) = scratch(&format!("interp-{name}"), &format!("{HEAD}{body}{TAIL}"));
        let out = run(name, karac(&file, &["__mir-run"]));
        let _ = std::fs::remove_dir_all(&dir);
        let got = String::from_utf8_lossy(&out.stdout).to_string();
        if !out.status.success() || got != expected(tail) {
            wrong.push(format!(
                "{name}: {got:?} {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The compiled build with one worker: a call that held the worker printed
/// `done` before the first tick.
#[test]
fn every_buffered_pipe_wait_parks_its_task_compiled() {
    let mut wrong = Vec::new();
    for (name, tail, body) in calls() {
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
        if !out.status.success() || got != expected(tail) {
            wrong.push(format!(
                "{name}: {got:?} {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A write that fits in the buffer writes nothing to the pipe, so it
/// returns at once even while the pipe is full: only the flush waits for
/// the child to read. The pipe is filled first by a raw write of 64 KiB,
/// what a Linux pipe holds, into a child that sleeps before it reads.
#[test]
fn a_buffered_write_that_fits_does_not_wait_for_a_full_pipe() {
    let src = format!(
        r#"{HEAD}    let child = Command.new("sh").arg("-c").arg("sleep 1; cat > /dev/null").stdin(Stdio.piped()).spawn().unwrap();
    let inp = child.stdin().unwrap();
    let fill: Vec[u8] = Vec.filled(65536, 7u8);
    inp.write_all(fill.as_slice()).unwrap();
    let w = BufWriter.new(inp);
    w.write_all("tail".bytes()).unwrap();
    println("buffered");
    w.flush().unwrap();
    drop(w);
    child.wait().unwrap();
    println("done");
{TAIL}"#
    );
    let want = "buffered\ntick 0\ntick 1\ntick 2\ndone\n";
    let (dir, file) = scratch("fits", &src);
    let out = run("fits", karac(&file, &["__mir-run"]));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        want,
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
        let mut cmd = Command::new(&exe);
        cmd.env("KARAC_THREADS", "1");
        let out = run("fits-built", cmd);
        assert_eq!(String::from_utf8_lossy(&out.stdout), want);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Outside a task the buffers read and write in place as before, every
/// byte through: a line-by-line copy of 2000 lines through `cat`.
#[test]
fn buffered_pipes_outside_a_task_still_carry_every_byte() {
    let src = r#"
import std.io.{BufReader, BufWriter};
import std.process.{Command, Stdio};
fn main() {
    let child = Command.new("sh").arg("-c").arg("cat > /dev/null; seq 1 2000").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap();
    let w = BufWriter.with_capacity(child.stdin().unwrap(), 64);
    let mut i = 0;
    while i < 2000 {
        w.write_all(f"line {i}\n".bytes()).unwrap();
        i += 1;
    }
    w.flush().unwrap();
    drop(w);
    let mut sum = 0;
    let mut n = 0;
    for line in BufReader.new(child.stdout().unwrap()).lines() {
        sum += i64.parse(line.unwrap()).unwrap();
        n += 1;
    }
    child.wait().unwrap();
    println(f"{n} {sum}");
}
"#;
    let want = "2000 2001000\n";
    let (dir, file) = scratch("outside", src);
    let out = run("outside", karac(&file, &["__mir-run"]));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        want,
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
        let out = run("outside-built", Command::new(&exe));
        assert_eq!(String::from_utf8_lossy(&out.stdout), want);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
