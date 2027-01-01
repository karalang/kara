//! Reusable assertions for finite, single-file Mend safety regressions.
//!
//! Each case owns a unique temporary directory, calls the real CLI, and
//! checks *ordinary* exit codes (not just `!success()`, which accepts a
//! crash). Refusal must preserve the original bytes and still diagnose the
//! same error. A repair must produce the exact expected bytes before we
//! check or execute the result; an unrelated edit that happens to check
//! clean is not evidence of semantic equivalence.
//!
//! Use an observable stdout oracle for runnable fixtures. The interpreter
//! is always exercised; LLVM-feature tests additionally exercise public
//! `run`, explicit LLVM JIT and native AOT. `None` is only for deliberately
//! check-only fixtures, not a claim of runtime equivalence. Never supply an
//! oracle for an invalid or intentionally nonterminating program.

// Each integration test can import the helper for just one kind of case,
// as with tests/common/mod.rs. Do not warn on the unused entry points.
#![allow(dead_code)]

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const CHILD_TIMEOUT: Duration = Duration::from_secs(120);

struct Scratch {
    dir: PathBuf,
    case: String,
}

impl Scratch {
    fn new(case: &str, source: &str) -> Self {
        let dir = loop {
            let path = std::env::temp_dir().join(format!(
                "karac-mend-safety-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            // Do not reuse a directory left by another process or run.
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{case}: cannot create {}: {e}", path.display()),
            }
        };
        // Establish the guard before any fallible writes.
        let scratch = Self {
            dir,
            case: case.to_owned(),
        };
        fs::write(scratch.dir.join("cell.kara"), source).expect("write source");
        scratch
    }

    fn cli(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
        cmd.args(args);
        self.output(cmd, &args.join(" "))
    }

    fn output(&self, mut cmd: Command, phase: &str) -> Output {
        let stdout_path = self.dir.join("command.stdout");
        let stderr_path = self.dir.join("command.stderr");
        // Separate files avoid a piped-output deadlock and allow polling the
        // child with a timeout on Windows as well as Unix.
        // Like the other E2E helpers, cap default parallel workers during
        // concurrent tests without overriding an explicit CI/user setting.
        if std::env::var_os("KARAC_PAR_WORKERS").is_none() {
            cmd.env("KARAC_PAR_WORKERS", "2");
        }
        let mut child = cmd
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                File::create(&stdout_path).expect("capture stdout"),
            ))
            .stderr(Stdio::from(
                File::create(&stderr_path).expect("capture stderr"),
            ))
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {phase}: cannot spawn: {e}", self.case));
        drop(cmd);
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if start.elapsed() < CHILD_TIMEOUT => {
                    thread::sleep(Duration::from_millis(10));
                }
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let err = fs::read_to_string(&stderr_path).unwrap_or_default();
                    panic!(
                        "{}: {phase}: child did not complete within the {}s watchdog or wait failed ({result:?}):\n{err}",
                        self.case,
                        CHILD_TIMEOUT.as_secs()
                    );
                }
            }
        };
        Output {
            status,
            stdout: fs::read(stdout_path).expect("read stdout"),
            stderr: fs::read(stderr_path).expect("read stderr"),
        }
    }

    #[track_caller]
    fn expect_exit(&self, phase: &str, out: &Output, expected: i32) {
        assert_eq!(
            out.status.code(),
            Some(expected),
            "{}: {phase}: {}\nstdout:\n{}\nstderr:\n{}",
            self.case,
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    #[track_caller]
    fn expect_diagnostics(
        &self,
        phase: &str,
        out: &Output,
        exit: i32,
        level: &str,
        diagnostics: &[(&str, &str)],
    ) {
        self.expect_exit(phase, out, exit);
        assert!(!diagnostics.is_empty(), "pin at least one diagnostic");
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Require an actual diagnostic header on stderr with the named
        // level, code and fragment, not just matching source text.
        for &(code, message) in diagnostics {
            let prefix = format!("{level}[{code}]:");
            assert!(
                stderr
                    .lines()
                    .any(|line| line.starts_with(&prefix) && line.contains(message)),
                "{}: {phase}: missing {level}[{code}] containing {message:?}:\n{stderr}",
                self.case
            );
        }
    }

    #[track_caller]
    fn expect_source(&self, phase: &str, expected: &str) {
        let got = fs::read(self.dir.join("cell.kara")).expect("read source");
        assert!(
            got == expected.as_bytes(),
            "{}: {phase}: changed source bytes\nexpected: {expected:?}\nactual: {:?}",
            self.case,
            String::from_utf8_lossy(&got),
        );
    }

    #[track_caller]
    fn expect_stdout(&self, phase: &str, out: &Output, expected: &str) {
        self.expect_exit(phase, out, 0);
        assert!(
            out.stdout == expected.as_bytes(),
            "{}: {phase}: stdout differs\nexpected: {expected:?}\nactual: {:?}\nstderr: {}",
            self.case,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    #[track_caller]
    fn run_oracle(&self, expected: Option<&str>) {
        let Some(expected) = expected else {
            return;
        };
        self.expect_stdout(
            "interpreter",
            &self.cli(&["__mir-run", "cell.kara"]),
            expected,
        );
        #[cfg(feature = "llvm")]
        {
            for mode in ["run", "__mir-llvm-run"] {
                self.expect_stdout(mode, &self.cli(&[mode, "cell.kara"]), expected);
            }
            let executable = self
                .dir
                .join(format!("cell{}", std::env::consts::EXE_SUFFIX));
            let mut build = Command::new(env!("CARGO_BIN_EXE_karac"));
            build.args(["build", "cell.kara", "-o"]).arg(&executable);
            self.expect_exit("native build", &self.output(build, "native build"), 0);
            self.expect_stdout(
                "native AOT",
                &self.output(Command::new(executable), "native AOT"),
                expected,
            );
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Run on assertion failure too; do not panic during unwinding.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// An initially rejected program has a specific, byte-exact repair. The
/// corrected program must check successfully before any oracle is run.
#[track_caller]
pub fn assert_repair(
    case: &str,
    original: &str,
    diagnostics: &[(&str, &str)],
    repaired: &str,
    stdout: Option<&str>,
) {
    assert_ne!(original, repaired, "{case}: a repair must change bytes");
    let scratch = Scratch::new(case, original);
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_diagnostics("original check", &check, 1, "error", diagnostics);
    scratch.expect_source("original check", original);
    let fix = scratch.cli(&["fix", "cell.kara"]);
    scratch.expect_exit("fix", &fix, 0);
    scratch.expect_source("fix", repaired);
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_exit("repaired check", &check, 0);
    scratch.expect_source("repaired check", repaired);
    scratch.run_oracle(stdout);
    scratch.expect_source("oracle", repaired);
}

/// An ambiguous or invalid program must not be edited by Mend. Never run
/// the invalid source, even if an incorrect future repair claims success.
#[track_caller]
pub fn assert_refusal(case: &str, original: &str, diagnostics: &[(&str, &str)]) {
    assert_refusal_without(case, original, diagnostics, &[]);
}

/// A refusal (as [`assert_refusal`]) that must additionally not emit any of
/// the `forbidden` diagnostic fragments on check or fix — e.g. an
/// ill-typed pattern must not also draw an irrefutable-pattern warning.
#[track_caller]
pub fn assert_refusal_without(
    case: &str,
    original: &str,
    diagnostics: &[(&str, &str)],
    forbidden: &[&str],
) {
    let scratch = Scratch::new(case, original);
    let expect_absent = |phase: &str, out: &Output| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        for fragment in forbidden {
            assert!(
                !stderr.contains(fragment),
                "{case}: {phase}: forbidden diagnostic {fragment:?} present:\n{stderr}"
            );
        }
    };
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_diagnostics("original check", &check, 1, "error", diagnostics);
    expect_absent("original check", &check);
    scratch.expect_source("original check", original);
    let fix = scratch.cli(&["fix", "cell.kara"]);
    scratch.expect_exit("refused fix", &fix, 1);
    expect_absent("refused fix", &fix);
    scratch.expect_source("refused fix", original);
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_diagnostics("post-refusal check", &check, 1, "error", diagnostics);
    expect_absent("post-refusal check", &check);
    scratch.expect_source("post-refusal check", original);
}

/// A valid control must stay valid and byte-identical under Mend. An oracle
/// here guards genuine methods, ownership, or other unaffected behavior.
#[track_caller]
pub fn assert_unchanged(case: &str, source: &str, stdout: Option<&str>) {
    let scratch = Scratch::new(case, source);
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_exit("original check", &check, 0);
    scratch.expect_source("original check", source);
    let fix = scratch.cli(&["fix", "cell.kara"]);
    scratch.expect_exit("fix on valid source", &fix, 0);
    scratch.expect_source("fix on valid source", source);
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_exit("post-fix check", &check, 0);
    scratch.expect_source("post-fix check", source);
    scratch.run_oracle(stdout);
    scratch.expect_source("oracle", source);
}

/// A valid program must continue to emit a specific warning and check
/// successfully. Do not run `fix`: the warning may legitimately offer a
/// repair, while this control pins the warning's continued presence.
#[track_caller]
pub fn assert_check_warning(
    case: &str,
    source: &str,
    diagnostics: &[(&str, &str)],
    stdout: Option<&str>,
) {
    let scratch = Scratch::new(case, source);
    let check = scratch.cli(&["check", "cell.kara"]);
    scratch.expect_diagnostics("warning check", &check, 0, "warning", diagnostics);
    scratch.expect_source("warning check", source);
    scratch.run_oracle(stdout);
    scratch.expect_source("oracle", source);
}

#[cfg(test)]
mod tests {
    use super::Scratch;

    #[test]
    fn temp_paths_are_unique_and_cleaned_on_unwind() {
        let first = Scratch::new("same-name", "");
        let mut second_path = None;
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let second = Scratch::new("same-name", "");
            second_path = Some(second.dir.clone());
            assert_ne!(first.dir, second.dir);
            panic!("simulate an assertion failure");
        }));
        assert!(failure.is_err());
        let second_path = second_path.expect("second directory was created");
        assert_ne!(first.dir, second_path);
        assert!(!second_path.exists());
        assert!(first.dir.exists());
        let first_path = first.dir.clone();
        drop(first);
        assert!(!first_path.exists());
    }
}
