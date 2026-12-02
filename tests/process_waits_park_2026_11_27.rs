//! B-2026-11-27-75: every process call that waits parks its task, as a
//! socket's waits do (core-semantics §11.8, `suspends`). `Child.wait`,
//! `Command.status` and the reads of a child's output pipes parked already;
//! `Command.output`, `Child.wait_with_output` and `ChildStdin.write` /
//! `write_all` held the worker, so with one worker no other task ran until
//! the child was done. Each program here spawns a ticker that prints three
//! times 100 ms apart and then makes one call on a child that sleeps a
//! second first: a call that parks lets the ticks out before it returns.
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
        "karac-process-waits-park-{name}-{}",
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

/// Each call, the lines its program ends with after the three ticks, and
/// the body that makes it.
const CALLS: &[(&str, &str, &str)] = &[
    (
        "wait",
        "done true",
        r#"    let child = Command.new("sleep").arg("1").spawn().unwrap();
    println(f"done {child.wait().unwrap().success()}");
"#,
    ),
    (
        "status",
        "done true",
        r#"    println(f"done {Command.new("sleep").arg("1").status().unwrap().success()}");
"#,
    ),
    (
        "output",
        "done hi\n|err|true",
        r#"    let out = Command.new("sh").arg("-c").arg("sleep 1; echo hi; echo err >&2").output().unwrap();
    let so = String.from_utf8(out.stdout).unwrap();
    let se = String.from_utf8(out.stderr).unwrap();
    println(f"done {so}|{se.trim()}|{out.status.success()}");
"#,
    ),
    (
        "wait_with_output",
        "done hi\n|false",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; echo hi; exit 3").stdout(Stdio.piped()).spawn().unwrap();
    let out = child.wait_with_output().unwrap();
    println(f"done {String.from_utf8(out.stdout).unwrap()}|{out.status.success()}");
"#,
    ),
    (
        "read",
        "done 3",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; echo hi").stdout(Stdio.piped()).spawn().unwrap();
    let mut b: Array[u8, 16] = [0u8; 16];
    let n = child.stdout().unwrap().read(mut b).unwrap();
    child.wait().unwrap();
    println(f"done {n}");
"#,
    ),
    (
        "read_to_end",
        "done 3",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; echo hi >&2").stderr(Stdio.piped()).spawn().unwrap();
    let mut v: Vec[u8] = Vec.new();
    let n = child.stderr().unwrap().read_to_end(mut v).unwrap();
    child.wait().unwrap();
    println(f"done {n}");
"#,
    ),
    (
        "read_to_string",
        "done hi",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; echo hi").stdout(Stdio.piped()).spawn().unwrap();
    let mut s = String.new();
    child.stdout().unwrap().read_to_string(mut s).unwrap();
    child.wait().unwrap();
    println(f"done {s.trim()}");
"#,
    ),
    (
        "read_exact",
        "done 104",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; echo hi").stdout(Stdio.piped()).spawn().unwrap();
    let mut b: Array[u8, 3] = [0u8; 3];
    child.stdout().unwrap().read_exact(mut b).unwrap();
    child.wait().unwrap();
    println(f"done {b[0]}");
"#,
    ),
    // 1 MiB is more than a pipe holds, so the writes find it full while
    // the child sleeps.
    (
        "write",
        "done 1048576",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; cat > /dev/null").stdin(Stdio.piped()).spawn().unwrap();
    let inp = child.stdin().unwrap();
    let big: Vec[u8] = Vec.filled(1048576, 7u8);
    let mut sent = 0;
    while sent < big.len() {
        sent += inp.write(big[sent..]).unwrap();
    }
    inp.close().unwrap();
    child.wait().unwrap();
    println(f"done {sent}");
"#,
    ),
    (
        "write_all",
        "done 1048576",
        r#"    let child = Command.new("sh").arg("-c").arg("sleep 1; wc -c").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap();
    let inp = child.stdin().unwrap();
    let big: Vec[u8] = Vec.filled(1048576, 7u8);
    inp.write_all(big.as_slice()).unwrap();
    inp.close().unwrap();
    let mut s = String.new();
    child.stdout().unwrap().read_to_string(mut s).unwrap();
    child.wait().unwrap();
    println(f"done {s.trim()}");
"#,
    ),
];

fn expected(tail: &str) -> String {
    format!("tick 0\ntick 1\ntick 2\n{tail}\n")
}

/// The interpreter: each call parks, so the ticks come first.
#[test]
fn every_process_wait_parks_its_task_interpreted() {
    let mut wrong = Vec::new();
    for (name, tail, body) in CALLS {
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
fn every_process_wait_parks_its_task_compiled() {
    let mut wrong = Vec::new();
    for (name, tail, body) in CALLS {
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

/// Outside a task the waits still complete in place, with what they
/// collected: `output` and `wait_with_output` read both pipes together, so
/// a child that fills stderr while stdout is read does not deadlock.
#[test]
fn process_waits_outside_a_task_still_collect_both_pipes() {
    let src = r#"
import std.process.{Command, Stdio};
fn main() {
    let out = Command.new("sh").arg("-c").arg("head -c 200000 /dev/zero >&2; echo hi").output().unwrap();
    println(f"{out.stdout.len()} {out.stderr.len()} {out.status.success()}");
    let child = Command.new("sh").arg("-c").arg("head -c 200000 /dev/zero; echo e >&2").stdout(Stdio.piped()).stderr(Stdio.piped()).spawn().unwrap();
    let w = child.wait_with_output().unwrap();
    println(f"{w.stdout.len()} {w.stderr.len()}");
    let c = Command.new("cat").stdin(Stdio.piped()).stdout(Stdio.null()).spawn().unwrap();
    c.stdin().unwrap().write_all([1u8, 2u8].as_slice()).unwrap();
    println(f"{c.wait().unwrap().success()}");
}
"#;
    let want = "3 200000 true\n200000 2\ntrue\n";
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
