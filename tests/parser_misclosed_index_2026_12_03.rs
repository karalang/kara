//! B-2026-12-03-79: an index whose `[` is closed by the wrong bracket, or
//! never closed, made the `v[a:b]` mend's bracket scan run for ever, so
//! `karac check`, `fmt` and `fix` never returned. Each now reports the
//! bracket and stops.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs `karac <sub> <file>` and returns its exit code and stderr, or
/// panics when it has not finished within the limit.
fn karac(sub: &str, file: &std::path::Path) -> (Option<i32>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(sub)
        .arg(file)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut err = String::new();
            use std::io::Read;
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            return (status.code(), err);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("karac {sub} {} did not return", file.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-misclosed-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_misclosed_or_unclosed_index_is_reported_by_check_fmt_and_fix() {
    let dir = scratch("index");
    let forms = [
        "v[)",
        "f[)",
        "1[}",
        "2[}",
        "E[}",
        "()[}",
        "s[{",
        "s[[",
        "fn main() { let a = v[1); }",
    ];
    for (i, src) in forms.iter().enumerate() {
        for sub in ["check", "fmt", "fix"] {
            let file = dir.join(format!("f{i}.kara"));
            std::fs::write(&file, src).unwrap();
            let (code, err) = karac(sub, &file);
            assert_eq!(code, Some(1), "{sub} {src:?}: {err}");
            assert!(err.contains("error[E0002]"), "{sub} {src:?}: {err}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
