//! A closure handed to a generic parameter that its callee puts in the
//! struct it returns is held by the result, not stored: `fn hold[F](f: own
//! F) -> Hold[F] { Hold { f: f } }` returns its closure, so `let h =
//! hold(|| s.len() + t)` is a view of `s` (review ruling 2026-11-27, cs.670,
//! core semantics §9.3, §5.3; B-2026-11-27-68). It was refused E0500 "value
//! 's' was moved into an escaping closure". A generic slot stored where it
//! outlives the call (a collection the caller passed in) still escapes, and
//! a holder that goes on to escape takes its closure with it, as MIR
//! lowering has it: pushed or put in a tuple it is E0500, where the
//! checker had let MIR's move check report it as an internal error.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static CALL: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-generic-holder-view-{}-{}",
        std::process::id(),
        CALL.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    (dir, f)
}

/// `karac check` on `src`: whether it passed, and its output.
fn check(src: &str) -> (bool, String) {
    let (dir, f) = file(src);
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&f)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The program's stdout under `cmd`, after `karac check` accepted it;
/// `None` when a compiled backend cannot link.
fn run(src: &str, cmd: &str) -> Option<String> {
    let (ok, out) = check(src);
    assert!(ok, "check:\n{out}\n{src}");
    let (dir, f) = file(src);
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&f)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    if cmd != "__mir-run" {
        common::link_or_skip(if out.status.success() {
            Ok(())
        } else {
            Err(err.clone())
        })?;
    }
    assert!(out.status.success(), "{cmd}: {err}\n{src}");
    Some(String::from_utf8(out.stdout).unwrap())
}

fn runs_everywhere(src: &str, want: &str) {
    let mut lanes = vec!["__mir-run"];
    if cfg!(feature = "llvm") {
        lanes.extend(["__mir-llvm-run", "__mir-llvm-asan"]);
    }
    for cmd in lanes {
        if let Some(out) = run(src, cmd) {
            assert_eq!(out, want, "{cmd}\n{src}");
        }
    }
}

/// `src` is refused with `code`, its message containing `words`.
fn refused(src: &str, code: &str, words: &str) {
    let (ok, out) = check(src);
    assert!(!ok, "{src}\n{out}");
    assert!(out.contains(code) && out.contains(words), "{src}\n{out}");
}

#[test]
fn a_closure_returned_in_a_generic_holder_is_a_view() {
    runs_everywhere(
        "struct Hold[F] { f: F }\n\
         fn hold[F](f: own F) -> Hold[F] { Hold { f: f } }\n\
         fn main() { let t = 3; let s = \"abc\".to_string(); let h = hold(|| s.len() + t); \
         println((h.f)()); println(s); }\n",
        "6\nabc\n",
    );
    // Returned on from the caller, the holder takes its captures by move.
    runs_everywhere(
        "struct Hold[F] { f: F }\n\
         fn hold[F](f: own F) -> Hold[F] { Hold { f: f } }\n\
         fn mk() -> Hold[Fn() -> i64] { let s = \"abc\".to_string(); hold(|| s.len()) }\n\
         fn main() { let h = mk(); println((h.f)()); }\n",
        "3\n",
    );
}

#[test]
fn the_holder_borrows_what_its_closure_captures() {
    refused(
        "struct Hold[F] { f: F }\n\
         fn hold[F](f: own F) -> Hold[F] { Hold { f: f } }\n\
         fn main() { let t = 3; let mut s = \"abc\".to_string(); let h = hold(|| s.len() + t); \
         s.push_str(\"d\"); println((h.f)()); }\n",
        "E0516",
        "while `h` still holds a borrow of it",
    );
}

#[test]
fn a_generic_slot_stored_past_the_call_still_escapes() {
    refused(
        "struct Hold[F] { f: F }\n\
         fn keep[F](v: mut ref Vec[Hold[F]], f: own F) { v.push(Hold { f: f }); }\n\
         fn main() { let s = \"abc\".to_string(); let mut v = Vec.new(); keep(mut v, || s.len()); \
         println(v.len()); println(s); }\n",
        "E0500",
        "value 's' was moved into an escaping closure",
    );
}

#[test]
fn a_holder_that_escapes_takes_its_closure_with_it() {
    let moved = "value 's' was moved into an escaping closure";
    refused(
        "struct Hold[F] { f: F }\n\
         fn hold[F](f: own F) -> Hold[F] { Hold { f: f } }\n\
         fn main() { let s = \"abc\".to_string(); let h = hold(|| s.len()); let mut v = Vec.new(); \
         v.push(h); println((v[0].f)()); println(s); }\n",
        "E0500",
        moved,
    );
    refused(
        "fn id[F](f: own F) -> F { f }\n\
         fn main() { let s = \"abc\".to_string(); let h = id(|| s.len()); let mut v = Vec.new(); \
         v.push(h); println((v[0])()); println(s); }\n",
        "E0500",
        moved,
    );
    refused(
        "fn id[F](f: own F) -> F { f }\n\
         fn main() { let s = \"abc\".to_string(); let h = id(|| s.len()); let k = (h, 1); \
         println((k.0)()); println(s); }\n",
        "E0500",
        moved,
    );
    // Only called, it stays.
    runs_everywhere(
        "fn id[F](f: own F) -> F { f }\n\
         fn main() { let s = \"abc\".to_string(); let h = id(|| s.len()); println(h()); println(s); }\n",
        "3\nabc\n",
    );
}

/// The holder built in a local and then handed back goes where the literal
/// would (B-2026-12-02-211): returned it is a view, pushed past the call it
/// still escapes, and only used in the body it stays.
#[test]
fn a_holder_bound_to_a_local_follows_the_local() {
    runs_everywhere(
        "struct Hold[F] { f: F }\n\
         fn hold[F](f: own F) -> Hold[F] { let h = Hold { f: f }; h }\n\
         fn hold2[F](f: own F) -> Hold[F] { let h = Hold { f: f }; return h; }\n\
         fn run[F: Fn() -> i64](f: own F) -> i64 { let h = Hold { f: f }; (h.f)() }\n\
         fn main() { let t = 3; let s = \"abc\".to_string(); let h = hold(|| s.len() + t); \
         println((h.f)()); let g = hold2(|| s.len()); println((g.f)()); println(run(|| s.len())); \
         println(s); }\n",
        "6\n3\n3\nabc\n",
    );
    refused(
        "struct Hold[F] { f: F }\n\
         fn keep[F](v: mut ref Vec[Hold[F]], f: own F) { let h = Hold { f: f }; v.push(h); }\n\
         fn main() { let s = \"abc\".to_string(); let mut v = Vec.new(); keep(mut v, || s.len()); \
         println(v.len()); println(s); }\n",
        "E0500",
        "value 's' was moved into an escaping closure",
    );
}
