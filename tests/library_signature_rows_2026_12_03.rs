//! The signature-promise pass of 2026-12-03 (conformance/sig_promises.py)
//! found these compiler-side disagreements with a documented signature:
//!
//! - B-2026-12-03-40 (io.md § HTTP): the client `Response.header` and
//!   `HttpError.header` checked the name against `String`, so a `Str`
//!   parameter was refused; B-2026-11-19-119 had fixed only `Request.header`.
//! - B-2026-12-03-41 (strings.md § Iteration): `impl DoubleEndedIterator[Item = X]`
//!   was refused (`Item` is `Iterator`'s), and a supertrait's methods were not
//!   callable on such a value.
//! - B-2026-12-03-42 (strings.md § Unicode): `normalize` refused a borrowed
//!   `NormalizationForm`, the form a bare parameter of it has.
//! - B-2026-12-03-43 (strings.md § Building): `s.extend(items)` with `items: own I`
//!   under `I: IntoIterator[Item = char]` was ambiguous between `Extend[char]`
//!   and `Extend[String]`.
//! - B-2026-12-03-44 (strings.md § Operators, core-semantics §3.1): the method
//!   form `a.add(b)` took `b` by value, though `+` borrows both operands.
//!
//! Each program is checked and run under the interpreter (the HTTP one only
//! checked: it needs a server).

use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

fn karac(src: &str, args: &[&str]) -> Output {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("karac-libsig1203-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.kara"), src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg("main.kara")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn checks(src: &str) {
    let c = karac(src, &["check"]);
    let err = String::from_utf8_lossy(&c.stderr);
    assert!(c.status.success() && !err.contains("error"), "{err}");
}

/// Checks `src` clean, then runs it under the interpreter and returns stdout.
fn checks_and_runs(src: &str) -> String {
    checks(src);
    let r = karac(src, &["__mir-run"]);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    String::from_utf8_lossy(&r.stdout).into_owned()
}

#[test]
fn response_and_http_error_header_take_the_name_as_str() {
    checks(
        r#"import std.net.{Response, HttpError};

fn a(r: Response, n: Str) -> Option[String] { r.header(n) }
fn b(e: HttpError, n: Str) -> Option[String] { e.header(n) }
fn c(r: Response, n: String) -> Option[String] { r.header(n) }
fn main() {}
"#,
    );
}

#[test]
fn double_ended_iterator_binds_iterators_item() {
    let out = checks_and_runs(
        r#"fn chars_of(s: Str) -> impl DoubleEndedIterator[Item = char] { s.chars() }
fn idx(s: Str) -> impl DoubleEndedIterator[Item = (i64, char)] { s.char_indices() }
fn main() {
    let up: Vec[char] = chars_of("abc").map(|c| c.to_ascii_uppercase()).collect();
    println(up.len());
    let mut n = 0;
    for c in chars_of("héllo") { n = n + 1; }
    println(n);
    let back: String = chars_of("xyz").rev().collect();
    println(back);
    let mut it = idx("aé");
    match it.next_back() { Some((i, c)) => println(f"{i} {c}"), None => println("none") }
    match it.next() { Some((i, c)) => println(f"{i} {c}"), None => println("none") }
}
"#,
    );
    assert_eq!(out, "3\n5\nzyx\n1 é\n0 a\n");
}

#[test]
fn an_unknown_binding_on_a_subtrait_is_still_refused() {
    let c = karac(
        "fn f(s: Str) -> impl DoubleEndedIterator[Itme = char] { s.chars() }\nfn main() {}\n",
        &["check"],
    );
    let err = String::from_utf8_lossy(&c.stderr);
    assert!(
        !c.status.success() && err.contains("E_UNKNOWN_ASSOC_TYPE_BINDING"),
        "{err}"
    );
}

#[test]
fn normalize_takes_a_borrowed_form() {
    let out = checks_and_runs(
        r#"fn norm(s: Str, form: NormalizationForm) -> String { s.normalize(form) }
fn main() {
    println(norm("e\u{301}", NormalizationForm.Nfc).len());
    println(norm("é", NormalizationForm.Nfd).len());
}
"#,
    );
    assert_eq!(out, "2\n3\n");
}

#[test]
fn string_extend_over_a_bound_generic_picks_by_item() {
    let out = checks_and_runs(
        r#"fn add_chars[I: IntoIterator[Item = char]](s: mut ref String, items: own I) { s.extend(items) }
fn add_strs[I: IntoIterator[Item = String]](s: mut ref String, items: own I) { s.extend(items) }
fn main() {
    let mut s = String.new();
    add_chars(mut s, "ab".chars());
    add_strs(mut s, ["cd".to_string(), "e".to_string()]);
    println(s);
}
"#,
    );
    assert_eq!(out, "abcde\n");
}

#[test]
fn string_add_method_borrows_its_right_operand() {
    let out = checks_and_runs(
        r#"fn cat(a: String, b: String) -> String { a.add(b) }
fn main() {
    let a = "ab".to_string();
    let b = "cd".to_string();
    let c = a.add(b);
    let d = a + b;
    let f = cat(a, b);
    let g = c.add("x".to_string());
    println(f"{a} {b} {c} {d} {f} {g}");
}
"#,
    );
    assert_eq!(out, "ab cd abcd abcd abcd abcdx\n");
}
