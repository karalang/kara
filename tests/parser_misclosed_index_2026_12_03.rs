//! B-2026-12-03-79: an index whose `[` is closed by the wrong bracket, or
//! never closed, made the `v[a:b]` mend's bracket scan run for ever, so
//! `karac check`, `fmt` and `fix` never returned. Each now reports the
//! bracket and stops.
//!
//! B-2026-12-03-81: after a stray module-scope `unsafe`, recovery passed
//! the next `unsafe` and stopped at its `extern`, which then read as
//! missing its `unsafe`: every `karac fix` pass inserted another.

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

#[test]
fn fix_settles_after_a_stray_unsafe_before_an_extern_block() {
    let dir = scratch("unsafe");
    for (i, src) in [
        "unsafe ;\nextern \"C\" {}\nfn main() {}\n",
        "unsafe x extern \"C\" {}\nfn main() {}\n",
        "unsafe é extern \"C\" {}\nfn main() {}\n",
        "😀extern \"C\" {}\nfn main() {}\n",
        "unsafe unsafe extern \"C\" {}\nfn main() {}\n",
    ]
    .into_iter()
    .enumerate()
    {
        let file = dir.join(format!("u{i}.kara"));
        std::fs::write(&file, src).unwrap();
        karac("fix", &file);
        let once = std::fs::read_to_string(&file).unwrap();
        karac("fix", &file);
        let twice = std::fs::read_to_string(&file).unwrap();
        assert_eq!(once, twice, "{src:?}: a second pass changed the file");
        assert_eq!(once.matches("unsafe extern").count(), 1, "{src:?}: {once}");
        // The block's own `unsafe` is read as its own: only the stray
        // token before it is reported.
        let (_, err) = karac("check", &file);
        assert!(
            !err.contains("a foreign-import block is written"),
            "{src:?}: {err}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
