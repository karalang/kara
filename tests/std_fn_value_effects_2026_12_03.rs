//! Std functions and methods named as values (design.md § Function values),
//! from the signature-promise pass of 2026-12-03:
//!
//! - B-2026-12-03-49: a std function's value carries the function's effects,
//!   as the call does. `fs.read_to_string` in a `with ()` slot is a check
//!   error, and a public function that calls it through a value declares it.
//! - B-2026-12-03-48: a method's value has the receiver as its first
//!   parameter, typed as the call's receiver is (`String.retain` takes a
//!   `mut ref String`, `Option.as_deref` resolves `T.View`).
//! - B-2026-12-03-47: the natively implemented methods are values too
//!   (`Slice.len`, `Atomic.fetch_add`, `Vec.with_capacity`, `fs.write`).
//!
//! Each running program is run under the interpreter and, with the backend,
//! built and run.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "llvm")]
mod common;

fn scratch(src: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("karac-stdfnval-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.kara"), src).unwrap();
    dir
}

fn karac(dir: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg("main.kara")
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn check_errors(src: &str) -> String {
    let dir = scratch(src);
    let c = karac(&dir, &["check"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!c.status.success(), "checked clean:\n{src}");
    String::from_utf8_lossy(&c.stderr).into_owned()
}

/// Checks `src` clean and runs it under the interpreter, then (with the
/// backend) builds and runs it; both must print `expected`.
fn runs(src: &str, expected: &str) {
    let dir = scratch(src);
    let c = karac(&dir, &["check"]);
    let err = String::from_utf8_lossy(&c.stderr);
    assert!(c.status.success() && !err.contains("error"), "{err}");
    let r = karac(&dir, &["__mir-run"]);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(String::from_utf8_lossy(&r.stdout), expected, "interpreter");
    #[cfg(feature = "llvm")]
    {
        let built = Command::new(env!("CARGO_BIN_EXE_karac"))
            .args(["build", "main.kara", "-o", "prog"])
            .current_dir(&dir)
            .output()
            .unwrap();
        if common::build_or_skip(&built).is_some() {
            let out = Command::new(dir.join("prog"))
                .current_dir(&dir)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "build");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_std_fn_value_in_a_pure_slot_is_refused() {
    let err = check_errors(
        "fn main() {\n    let r: (Fn(Str) -> Result[String, IoError] with ()) = fs.read_to_string;\n}\n",
    );
    assert!(
        err.contains("E0404") && err.contains("reads(FileSystem)") && err.contains("blocks"),
        "{err}"
    );
}

#[test]
fn a_public_fn_calling_a_std_fn_value_declares_its_effects() {
    let err = check_errors(
        "pub fn a(p: Str) -> bool {\n    let f = fs.read_to_string;\n    f(p).is_ok()\n}\nfn main() {}\n",
    );
    assert!(err.contains("E0400") && err.contains("FileSystem"), "{err}");
}

#[test]
fn std_fn_values_with_their_effects_run() {
    runs(
        r#"fn main() {
    let w: (Fn(Str, Str) -> Result[(), IoError] with writes(FileSystem) blocks) = fs.write;
    let r: (Fn(Str) -> Result[String, IoError] with reads(FileSystem) blocks) = fs.read_to_string;
    let e: (Fn(Str) -> bool with reads(FileSystem) blocks) = fs.exists;
    let p: Fn(Str) with writes(Stdout) = stdout.println;
    let _ = w("v.txt", "hello");
    match r("v.txt") {
        Ok(s) => p(s),
        Err(_) => p("err"),
    }
    println(e("v.txt"));
}
"#,
        "hello\ntrue\n",
    );
}

#[test]
fn method_values_take_the_receiver_as_the_call_does() {
    runs(
        r#"fn main() {
    let f: (Fn(mut ref String, own MutFn(char) -> bool) with ()) = String.retain;
    let mut s = "a1b2".to_string();
    f(mut s, |c| c.is_alphabetic());
    println(s);
    let g: (Fn(ref Option[String]) -> Option[Str] with ()) = Option.as_deref;
    let o = Some("x".to_string());
    println(g(o) ?? "none");
    let st: (Fn(Slice[i64], Slice[i64]) -> bool with ()) = Slice.starts_with;
    let v = [1, 2, 3];
    println(st(v[..], v[..2]));
    let mut set: SortedSet[i64] = SortedSet.new();
    set.insert(4);
    set.insert(2);
    let mn: (Fn(SortedSet[i64]) -> Option[ref i64] with ()) = SortedSet.min;
    match mn(set) {
        Some(x) => println(x),
        None => println("none"),
    }
}
"#,
        "ab\nx\ntrue\n2\n",
    );
}

#[test]
fn native_methods_are_values() {
    runs(
        r#"import std.sync.{Atomic};

fn main() {
    let len: (Fn(Slice[i64]) -> i64 with ()) = Slice.len;
    let v = [3, 1, 2];
    println(len(v[..]));
    let first: (Fn(Slice[i64]) -> Option[ref i64] with ()) = Slice.first;
    println(first(v[..]) ?? 0);
    let arr: (Fn(Slice[i64]) -> Option[Array[i64, 3]] with ()) = Slice.try_into_array;
    match arr(v[..]) {
        Some(a) => println(a[2]),
        None => println("none"),
    }
    let cap: (Fn(i64) -> Vec[String] with ()) = Vec.with_capacity;
    let mut w = cap(4);
    let clear: Fn(mut ref Vec[String]) with () = Vec.clear;
    w.push("a".to_string());
    clear(mut w);
    println(w.len());
    let take: (Fn(mut ref Option[String]) -> Option[String] with ()) = Option.take;
    let mut o = Some("t".to_string());
    println(take(mut o) ?? "none".to_string());
    println(o.is_none());
    let rf: (Fn(Str, Str) -> Option[i64] with ()) = Str.rfind;
    println(rf("abcabc", "bc") ?? -1);
    let mk: (Fn(i64) -> Atomic[i64] with ()) = Atomic.new;
    let add: (Fn(Atomic[i64], i64) -> i64 with ()) = Atomic.fetch_add;
    let load: (Fn(Atomic[i64]) -> i64 with ()) = Atomic.load;
    let a = mk(5);
    add(a, 2);
    println(load(a));
    let mut m: Map[String, i64] = Map.new();
    let oi: (Fn(own Entry[String, i64], own i64) -> mut ref i64 with ()) = Entry.or_insert;
    let r = oi(m.entry("k".to_string()), 5);
    *r = *r + 1;
    println(m["k"]);
}
"#,
        "3\n3\n2\n0\nt\ntrue\n4\n7\n6\n",
    );
}

/// Every native the library now hands out as a value, each called through
/// its value once (B-2026-12-03-47).
#[test]
fn every_native_value_runs() {
    runs(
        r#"import std.sync.{Atomic, Mutex, Receiver, SendError, Sender};

fn main() {
    let v = [3, 1, 2];
    let s = v[..];
    let len: (Fn(Slice[i64]) -> i64 with ()) = Slice.len;
    println(len(s));
    let is_empty: (Fn(Slice[i64]) -> bool with ()) = Slice.is_empty;
    println(is_empty(s));
    let get: (Fn(Slice[i64], i64) -> Option[ref i64] with ()) = Slice.get;
    println(get(s, 1) ?? 0);
    let last: (Fn(Slice[i64]) -> Option[ref i64] with ()) = Slice.last;
    println(last(s) ?? 0);
    let contains: (Fn(Slice[i64], i64) -> bool with ()) = Slice.contains;
    println(contains(s, 2));
    let sorted = [1, 2, 4];
    let bs: (Fn(Slice[i64], i64) -> Option[i64] with ()) = Slice.binary_search;
    println(bs(sorted[..], 4) ?? -1);
    let iss: (Fn(Slice[i64]) -> bool with ()) = Slice.is_sorted;
    println(iss(sorted[..]));
    let sa: (Fn(Slice[i64], i64) -> (Slice[i64], Slice[i64]) with ()) = Slice.split_at;
    let (a, b) = sa(s, 1);
    println(f"{a.len()} {b.len()}");
    let win: (Fn(Slice[i64], i64) -> Vec[Slice[i64]] with ()) = Slice.windows;
    println(win(s, 2).len());
    let ch: (Fn(Slice[i64], i64) -> Vec[Slice[i64]] with ()) = Slice.chunks;
    println(ch(s, 2).len());
    let tv: (Fn(Slice[String]) -> Vec[String] with ()) = Slice.to_vec;
    let names = ["a".to_string(), "b".to_string()];
    println(tv(names[..]).len());
    let mut m = [5, 4, 6];
    let sort: Fn(mut Slice[i64]) with () = Slice.sort;
    sort(mut m[..]);
    println(m[0]);
    let rev: Fn(mut Slice[i64]) with () = Slice.reverse;
    rev(mut m[..]);
    println(m[0]);
    let fill: Fn(mut Slice[String], String) with () = Slice.fill;
    let mut ns = ["x".to_string(), "y".to_string()];
    fill(mut ns[..], "z".to_string());
    println(ns[1]);
    let sw: Fn(mut Slice[i64], i64, i64) with () = Slice.swap;
    let mut m2 = [7, 8, 9];
    sw(mut m2[..], 0, 2);
    println(m2[0]);
    let sam: (Fn(mut Slice[i64], i64) -> (mut Slice[i64], mut Slice[i64]) with ()) = Slice.split_at_mut;
    let (l, r) = sam(mut m[..], 1);
    println(f"{l.len()} {r.len()}");
    let filled: (Fn(i64, own String) -> Vec[String] with ()) = Vec.filled;
    let fv = filled(2, "q".to_string());
    println(fv[1]);
    let from_fn: (Fn(i64, own MutFn(i64) -> String) -> Vec[String] with ()) = Vec.from_fn;
    println(from_fn(3, |i| i.to_string())[2]);
    let as_slice: (Fn(Vec[String]) -> Slice[String] with ()) = Vec.as_slice;
    println(as_slice(fv).len());
    let mut w = vec_of();
    let retain: Fn(mut ref Vec[String], own MutFn(String) -> bool) with () = Vec.retain;
    retain(mut w, |x| x != "b");
    println(w.len());
    let dedup: Fn(mut ref Vec[String]) with () = Vec.dedup;
    w.push("c".to_string());
    dedup(mut w);
    println(w.len());
    let so: (Fn(mut ref Vec[String], i64) -> Vec[String] with ()) = Vec.split_off;
    println(so(mut w, 1).len());
    let resize: Fn(mut ref Vec[String], i64, own String) with () = Vec.resize;
    resize(mut w, 3, "r".to_string());
    println(w[2]);
    let efs: Fn(mut ref Vec[String], Slice[String]) with () = Vec.extend_from_slice;
    efs(mut w, names[..]);
    println(w.len());
    let capf: (Fn(Vec[String]) -> i64 with ()) = Vec.capacity;
    println(capf(w) >= 5);
    let reserve: Fn(mut ref Vec[String], i64) with () = Vec.reserve;
    reserve(mut w, 10);
    let re: Fn(mut ref Vec[String], i64) with () = Vec.reserve_exact;
    re(mut w, 10);
    let mut set: SortedSet[String] = SortedSet.new();
    set.insert("a".to_string());
    let sc: Fn(mut ref SortedSet[String]) with () = SortedSet.clear;
    sc(mut set);
    println(set.len());
    let dq: (Fn(i64) -> VecDeque[String] with ()) = VecDeque.with_capacity;
    println(dq(3).len());
    let mut o = Some("t".to_string());
    let rp: (Fn(mut ref Option[String], own String) -> Option[String] with ()) = Option.replace;
    println(rp(mut o, "u".to_string()) ?? "none".to_string());
    let so2: (Fn(Str, Str) -> Option[(Str, Str)] with ()) = Str.split_once;
    match so2("k=v", "=") { Some((k, x)) => println(f"{k} {x}"), None => println("none") }
    let rso: (Fn(Str, Str) -> Option[(Str, Str)] with ()) = Str.rsplit_once;
    match rso("a=b=c", "=") { Some((k, x)) => println(f"{k} {x}"), None => println("none") }
    let sat: (Fn(Str, i64) -> (Str, Str) with ()) = Str.split_at;
    let (h, t) = sat("hello", 2);
    println(f"{h} {t}");
    let wc: (Fn(i64) -> String with ()) = String.with_capacity;
    println(wc(4).len());
    let mn: (Fn(own String) -> Mutex[String] with ()) = Mutex.new;
    let mx = mn("m".to_string());
    println(mx.lock().value.len());
    let mk: (Fn(i64) -> Atomic[i64] with ()) = Atomic.new;
    let at = mk(10);
    let st: Fn(Atomic[i64], i64) with () = Atomic.store;
    st(at, 3);
    let sw: (Fn(Atomic[i64], i64) -> i64 with ()) = Atomic.swap;
    println(sw(at, 4));
    let ce: (Fn(Atomic[i64], i64, i64) -> Result[i64, i64] with ()) = Atomic.compare_exchange;
    println(ce(at, 4, 8).is_ok());
    let fs_: (Fn(Atomic[i64], i64) -> i64 with ()) = Atomic.fetch_sub;
    fs_(at, 1);
    let fand: (Fn(Atomic[i64], i64) -> i64 with ()) = Atomic.fetch_and;
    fand(at, 6);
    let forr: (Fn(Atomic[i64], i64) -> i64 with ()) = Atomic.fetch_or;
    forr(at, 1);
    let fx: (Fn(Atomic[i64], i64) -> i64 with ()) = Atomic.fetch_xor;
    fx(at, 2);
    println(at.load());
    let (tx, rx): (Sender[String], Receiver[String]) = channel(2);
    let send: Fn(Sender[String], own String) -> Result[(), SendError[String]] = Sender.send;
    let _ = send(tx, "c".to_string());
    let tsend: Fn(Sender[String], own String) -> Result[(), SendError[String]] = Sender.try_send;
    let _ = tsend(tx, "d".to_string());
    let sclone: (Fn(Sender[String]) -> Sender[String] with ()) = Sender.clone;
    let _ = sclone(tx);
    let recv: Fn(Receiver[String]) -> Option[String] = Receiver.recv;
    println(recv(rx) ?? "none".to_string());
    let trecv: Fn(Receiver[String]) -> Option[String] = Receiver.try_recv;
    println(trecv(rx) ?? "none".to_string());
    let oiw: (Fn(own Entry[String, i64], own OnceFn() -> i64) -> mut ref i64 with ()) = Entry.or_insert_with;
    let mut mp: Map[String, i64] = Map.new();
    let rr = oiw(mp.entry("z".to_string()), || 9);
    println(*rr);
}

fn vec_of() -> Vec[String] {
    let mut w: Vec[String] = Vec.new();
    w.push("a".to_string());
    w.push("b".to_string());
    w
}
"#,
        "3\nfalse\n1\n2\ntrue\n2\ntrue\n1 2\n2\n2\n2\n4\n6\nz\n9\n1 2\nq\n2\n2\n1\n2\n1\nr\n5\ntrue\n0\n0\nt\nk v\na=b c\nhe llo\n0\n1\n3\ntrue\n5\nc\nd\n9\n",
    );
}
