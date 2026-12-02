//! B-2026-11-27-100: `env.temp_dir()` and `process.id()`
//! (time-random-env.md § Env, io.md § Processes), on the interpreter, the
//! JIT, a built program and `wasm_wasi`.
//! - `env.temp_dir()` is `TMPDIR` when it is set and not empty, otherwise
//!   `/tmp` (on Unix and on `wasm_wasi`), with `reads(Env)`; a fake `Env`
//!   answers it, and one that leaves it out panics naming it.
//! - `process.id()` is the process's id, with no effect, spelled on the
//!   module or imported by name; on `wasm_wasi`, which has no process ids,
//!   it panics.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, src: &str) -> Scratch {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("karac-tmpdir-pid-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.kara"), src).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `TMPDIR` for a run: unset, or set to the value.
type TmpDir<'a> = Option<&'a str>;

fn karac(dir: &Path, args: &[&str], tmpdir: TmpDir) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.args(args).current_dir(dir).env_remove("TMPDIR");
    if let Some(t) = tmpdir {
        cmd.env("TMPDIR", t);
    }
    cmd.output().unwrap()
}

fn modes() -> Vec<&'static str> {
    let mut m = vec!["__mir-run"];
    if cfg!(feature = "llvm") {
        m.push("__mir-llvm-run");
    }
    m
}

/// A compiled mode on a checkout without the runtime archive.
fn skipped(mode: &str, out: &Output) -> bool {
    mode != "__mir-run" && String::from_utf8_lossy(&out.stderr).contains("runtime archive")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const TEMP_DIR: &str = "fn main() {
    println(env.temp_dir());
}
";

#[test]
fn temp_dir_is_tmpdir_when_set_and_not_empty_else_slash_tmp() {
    let s = Scratch::new("temp", TEMP_DIR);
    // karac keeps its own intermediate files under `TMPDIR`, so the value
    // names a directory that exists.
    let t = s.0.join("t");
    std::fs::create_dir_all(&t).unwrap();
    let t = t.to_str().unwrap();
    let set = format!("{t}\n");
    for mode in modes() {
        for (tmpdir, want) in [
            (Some(t), set.as_str()),
            (None, "/tmp\n"),
            (Some(""), "/tmp\n"),
        ] {
            let out = karac(&s.0, &[mode, "main.kara"], tmpdir);
            if skipped(mode, &out) {
                break;
            }
            assert_eq!(
                text(&out.stdout),
                want,
                "{mode} with TMPDIR={tmpdir:?}: {}",
                text(&out.stderr)
            );
        }
    }
}

const PROCESS_ID: &str = "import std.process.{id};

fn main() {
    let a = process.id();
    let b = id();
    println(f\"{a} {a == b} {a > 0}\");
}
";

#[test]
fn process_id_is_positive_and_both_spellings_agree() {
    let s = Scratch::new("pid", PROCESS_ID);
    for mode in modes() {
        let out = karac(&s.0, &[mode, "main.kara"], None);
        if skipped(mode, &out) {
            continue;
        }
        let got = text(&out.stdout);
        assert!(
            got.ends_with(" true true\n"),
            "{mode}: {got:?} {}",
            text(&out.stderr)
        );
    }
}

/// The interpreter runs in karac's own process, so its id is the child's.
#[test]
fn process_id_under_the_interpreter_is_the_process_running_it() {
    let s = Scratch::new("pid-interp", PROCESS_ID);
    let child = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["__mir-run", "main.kara"])
        .current_dir(&s.0)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    assert_eq!(text(&out.stdout), format!("{pid} true true\n"));
}

const FAKES: &str = "import std.env.{EnvProvider};

struct FakeEnv {}

impl EnvProvider for FakeEnv {
    fn temp_dir(ref self) -> String { \"/fake/tmp\" }
}

struct ArgsOnly {}

impl EnvProvider for ArgsOnly {
    fn args(ref self) -> Vec[String] { [\"prog\"] }
}

fn scratch(name: Str) -> String with reads(Env) {
    f\"{env.temp_dir()}/{name}\"
}

fn main() {
    println(with_provider[Env](FakeEnv {}, || scratch(\"db\")));
    println(with_provider[Env](ArgsOnly {}, || env.temp_dir()));
}
";

#[test]
fn temp_dir_goes_through_a_fake_env_and_panics_when_it_has_none() {
    let s = Scratch::new("fake", FAKES);
    for mode in modes() {
        let out = karac(&s.0, &[mode, "main.kara"], Some(s.0.to_str().unwrap()));
        if skipped(mode, &out) {
            continue;
        }
        assert_eq!(text(&out.stdout), "/fake/tmp/db\n", "{mode}");
        assert_eq!(out.status.code(), Some(101), "{mode}");
        assert!(
            text(&out.stderr)
                .contains("Env.temp_dir called on a provider that does not implement it"),
            "{mode}: {}",
            text(&out.stderr)
        );
    }
}

#[test]
fn temp_dir_reads_env_and_process_id_has_no_effect() {
    let s = Scratch::new(
        "effects",
        "pub fn scratch() -> String {
    env.temp_dir()
}

pub fn pid() -> i64 {
    process.id()
}

fn main() {
    println(scratch());
    println(f\"{pid()}\");
}
",
    );
    let out = karac(&s.0, &["check", "main.kara"], None);
    let err = text(&out.stdout) + &text(&out.stderr);
    assert!(
        err.contains("public function 'scratch' performs effects [reads(Env)]"),
        "{err}"
    );
    assert!(!err.contains("'pid'"), "{err}");
}

#[cfg(feature = "llvm")]
mod compiled {
    use super::*;

    /// A built program run directly: its id is the child's, and it reads
    /// `TMPDIR` as the runs do.
    #[test]
    fn a_built_program_reports_its_own_id_and_tmpdir() {
        let s = Scratch::new(
            "built",
            "fn main() {\n    println(f\"{process.id()} {env.temp_dir()}\");\n}\n",
        );
        let build = karac(&s.0, &["build", "main.kara"], None);
        if text(&build.stderr).contains("runtime archive") {
            eprintln!("skipping: no runtime archive");
            return;
        }
        assert!(build.status.success(), "{}", text(&build.stderr));
        for tmpdir in [None, Some("/built/tmp")] {
            let mut cmd = Command::new(s.0.join("main"));
            cmd.env_remove("TMPDIR")
                .stdout(std::process::Stdio::piped());
            if let Some(t) = tmpdir {
                cmd.env("TMPDIR", t);
            }
            let child = cmd.spawn().unwrap();
            let pid = child.id();
            let out = child.wait_with_output().unwrap();
            assert_eq!(
                text(&out.stdout),
                format!("{pid} {}\n", tmpdir.unwrap_or("/tmp"))
            );
        }
    }

    /// A preview1 runner that hands the module `TMPDIR` when the test sets
    /// it, and nothing else of the environment.
    const RUNNER: &str = "\
import { readFile } from 'node:fs/promises';
import { WASI } from 'node:wasi';
const env = process.env.TMPDIR === undefined ? {} : { TMPDIR: process.env.TMPDIR };
const wasi = new WASI({ version: 'preview1', args: [process.argv[2]], env, returnOnExit: true });
const mod = await WebAssembly.compile(await readFile(process.argv[2]));
const inst = await WebAssembly.instantiate(mod, wasi.getImportObject());
process.exitCode = wasi.start(inst);
";

    /// `main.kara` built for `wasm_wasi` as `main.wasm`, or `None` when
    /// this host cannot run wasm.
    fn wasm(tag: &str, src: &str) -> Option<Scratch> {
        let archive =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/libkarac_runtime_wasm.a");
        if !archive.exists() {
            eprintln!("skipping {tag}: {} is missing", archive.display());
            return None;
        }
        if !Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("skipping {tag}: node is not installed");
            return None;
        }
        let s = Scratch::new(tag, src);
        std::fs::write(s.0.join("run.mjs"), RUNNER).unwrap();
        let out = karac(
            &s.0,
            &[
                "build",
                "--target=wasm_wasi",
                "main.kara",
                "-o",
                "main.wasm",
            ],
            None,
        );
        assert!(out.status.success(), "{tag}: {}", text(&out.stderr));
        Some(s)
    }

    fn node(s: &Scratch, tmpdir: TmpDir) -> Output {
        let mut cmd = Command::new("node");
        cmd.args([
            "--no-warnings",
            "--no-turbo-fast-api-calls",
            "run.mjs",
            "main.wasm",
        ])
        .current_dir(&s.0)
        .env_remove("TMPDIR");
        if let Some(t) = tmpdir {
            cmd.env("TMPDIR", t);
        }
        cmd.output().unwrap()
    }

    #[test]
    fn wasm_temp_dir_is_the_hosts_tmpdir_or_slash_tmp() {
        let Some(s) = wasm("wasm-temp", TEMP_DIR) else {
            return;
        };
        for (tmpdir, want) in [(Some("/w/tmp"), "/w/tmp\n"), (None, "/tmp\n")] {
            let out = node(&s, tmpdir);
            assert_eq!(text(&out.stdout), want, "{}", text(&out.stderr));
        }
    }

    #[test]
    fn wasm_process_id_panics() {
        let Some(s) = wasm(
            "wasm-pid",
            "fn main() {\n    println(\"before\");\n    println(f\"{process.id()}\");\n}\n",
        ) else {
            return;
        };
        let out = node(&s, None);
        assert_eq!(text(&out.stdout), "before\n");
        assert_eq!(out.status.code(), Some(101));
        assert!(
            text(&out.stderr).contains("process.id: wasm_wasi has no process ids"),
            "{}",
            text(&out.stderr)
        );
    }
}
