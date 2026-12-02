"""docs/library/iterators.md, against Rust's `Iterator`, which the page
follows method by method. Random chains over a `Vec[i64]`: a source
(`v.iter().cloned()`, `v.into_iter()`, an integer range, or the lazy runs
of `v.windows(k).into_iter()` and `v.chunks(k).into_iter()` summed per run,
collections.md's `SliceRuns` ruling), then adaptors (`map`, `filter`,
`filter_map`, `skip`, `take` with negative counts too, `skip_while`,
`take_while`, `step_by`, `enumerate` and `zip` mapped back to `i64`,
`chain`, `scan`, `flat_map`, `rev` where the page says the chain is
double-ended), then a terminal (`collect`, `count`, `sum`, `min`, `max`
and their `_by_key` forms with ties, `any`, `all`, `find`, `position`,
`last`, `nth`, `fold`, `reduce`, `partition`, `try_fold`, `peekable` with
`next_if`, and `len` where the page says the chain is exact-size). An
`inspect` on the source counts the items each chain pulls, so laziness is
held to Rust's too (no `zip` then: Rust's zip may skip a side's closures).
Kāra's `take`/`skip` of a negative count is zero and `nth` of a negative
index is `None`; the Rust side writes those out.

    python3 conformance/iter_model.py [--seed N] [--cases N] [--lanes interp,build,asan]
"""

import argparse
import os
import random
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from harness import Report, run

MAPS = [("x * 2 + 1", "x * 2 + 1"), ("x - 3", "x - 3"), ("x % 7", "x % 7"), ("x * x", "x * x")]
PREDS = [("x % 3 != 0", "x % 3 != 0"), ("x > 2", "*x > 2"), ("x % 2 == 0", "x % 2 == 0"), ("x < 10", "*x < 10")]


def chain(rng):
    """(kara, rust, double_ended, exact_size, may_inspect) for a chain of
    `i64` items."""
    n = rng.randrange(0, 9)
    vals = [rng.randrange(-5, 15) for _ in range(n)]
    vlit = ", ".join(map(str, vals))
    k = rng.randrange(5)
    inspect = rng.random() < 0.5
    ki = ".inspect(|x| { pulled += 1; })" if inspect else ""
    ri = ".inspect(|x| pulled += 1)" if inspect else ""
    if k == 0:
        kc, rc, de, es = f"v.iter().cloned(){ki}", f"v.iter().cloned(){ri}", True, True
    elif k == 1:
        kc, rc, de, es = f"v.into_iter(){ki}", f"v.into_iter(){ri}", True, True
    elif k == 2:
        a, b = rng.randrange(-3, 4), rng.randrange(-3, 12)
        kc, rc, de, es = f"({a}..{b}){ki}", f"({a}i64..{b}){ri}", True, False
    else:
        w = rng.randrange(1, 4)
        what = "windows" if k == 3 else "chunks"
        kc = f"v.{what}({w}).into_iter().map(|r| sum_run(r)){ki}"
        rc = f"v.{what}({w}).map(|r| r.iter().sum::<i64>()){ri}"
        de, es = True, True
    if inspect:
        de = es = False  # the page lists neither for `inspect` (Rust's is both)
    for _ in range(rng.randrange(0, 4)):
        a = rng.randrange(13)
        if a == 0:
            km, rm = rng.choice(MAPS)
            kc += f".map(|x| {km})"
            rc += f".map(|x| {rm})"
        elif a == 1:
            kp, rp = rng.choice(PREDS)
            kc += f".filter(|x| {kp})"
            rc += f".filter(|x| {rp})"
            es = False
        elif a == 2:
            m = rng.randrange(-2, 5)
            kc += f".skip({m})"
            rc += f".skip({max(m, 0)})"
            de = de and es
        elif a == 3:
            m = rng.randrange(-2, 6)
            kc += f".take({m})"
            rc += f".take({max(m, 0)})"
            de = de and es
        elif a == 4:
            kp, rp = rng.choice(PREDS)
            kc += f".skip_while(|x| {kp})"
            rc += f".skip_while(|x| {rp})"
            de = es = False
        elif a == 5:
            kp, rp = rng.choice(PREDS)
            kc += f".take_while(|x| {kp})"
            rc += f".take_while(|x| {rp})"
            de = es = False
        elif a == 6:
            s = rng.randrange(1, 4)
            kc += f".step_by({s})"
            rc += f".step_by({s})"
            de = es = False
        elif a == 7 and es:
            kc += ".enumerate().map(|p| p.0 * 100 + p.1)"
            rc += ".enumerate().map(|p| p.0 as i64 * 100 + p.1)"
            de = de and es
        elif a == 8 and not inspect:
            m = rng.randrange(0, 6)
            kc += f".zip(0..{m}).map(|p| p.0 * 10 + p.1)"
            rc += f".zip(0i64..{m}).map(|p| p.0 * 10 + p.1)"
            de = es = False
        elif a == 9:
            m = rng.randrange(0, 3)
            kc += f".chain(20..{20 + m})"
            rc += f".chain(20i64..{20 + m})"
            de = es = False  # the page does not list `chain` as double-ended
        elif a == 10:
            kc += ".scan(0, |acc, x| if acc + x > 40 { None } else { Some((acc + x, acc + x)) })"
            rc += ".scan(0i64, |acc, x| if *acc + x > 40 { None } else { *acc += x; Some(*acc) })"
            de = es = False
        elif a == 11:
            kc += ".flat_map(|x| 0..(x % 3))"
            rc += ".flat_map(|x| 0..(x % 3))"
            de = es = False
        elif a == 12 and de:
            kc += ".rev()"
            rc += ".rev()"
    return vlit, kc, rc, de, es, inspect


TERMS = [
    ("collect", "{ let c: Vec[i64] = IT.collect(); vs(c) }", "vs(IT.collect::<Vec<i64>>())"),
    ("count", "IT.count()", "IT.count()"),
    ("sum", "{ let s: i64 = IT.sum(); s }", "IT.sum::<i64>()"),
    ("min", "oi(IT.min())", "oi(IT.min())"),
    ("max", "oi(IT.max())", "oi(IT.max())"),
    ("min_by_key", "oi(IT.min_by_key(|x| x % 4))", "oi(IT.min_by_key(|x| x % 4))"),
    ("max_by_key", "oi(IT.max_by_key(|x| x % 4))", "oi(IT.max_by_key(|x| x % 4))"),
    ("any", "IT.any(|x| x > 8)", "IT.any(|x| x > 8)"),
    ("all", "IT.all(|x| x > -4)", "IT.all(|x| x > -4)"),
    ("find", "oi(IT.find(|x| x % 5 == 1))", "oi(IT.find(|x| *x % 5 == 1))"),
    ("position", "oi(IT.position(|x| x % 4 == 0))", "ou(IT.position(|x| x % 4 == 0))"),
    ("last", "oi(IT.last())", "oi(IT.last())"),
    ("nth", "oi(IT.nth(N))", "nth(IT, N)"),
    ("fold", "IT.fold(7, |a, x| a * 3 + x)", "IT.fold(7i64, |a, x| a.wrapping_mul(3).wrapping_add(x))"),
    ("reduce", "oi(IT.reduce(|a, x| a - x))", "oi(IT.reduce(|a, x| a - x))"),
    ("partition", "{ let (a, b): (Vec[i64], Vec[i64]) = IT.partition(|x| x % 2 == 0); f\"{vs(a)}|{vs(b)}\" }",
     "{ let (a, b): (Vec<i64>, Vec<i64>) = IT.partition(|x| x % 2 == 0); format!(\"{}|{}\", vs(a), vs(b)) }"),
    ("try_fold", "oi(IT.try_fold(0, |a, x| if a + x > 30 { None } else { Some(a + x) }))",
     "oi(IT.try_fold(0i64, |a, x| if a + x > 30 { None } else { Some(a + x) }))"),
    ("next_if", "{ let mut p = IT.peekable(); let a = oi(p.next_if(|x| x > 0)); let b = oi(p.next()); f\"{a} {b}\" }",
     "{ let mut p = IT.peekable(); let a = oi(p.next_if(|x| *x > 0)); let b = oi(p.next()); format!(\"{} {}\", a, b) }"),
]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--cases", type=int, default=300)
    ap.add_argument("--lanes", default="interp,build")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    rep = Report("iter_model")
    rustc = os.environ.get("RUSTC") or shutil.which("rustc")
    if not rustc:
        sys.exit("iter_model: no rustc")
    kfns, kcalls, rbody = [], [], []
    for c in range(args.cases):
        vlit, kc, rc, de, es, inspect = chain(rng)
        name, kt, rt = rng.choice(TERMS)
        nth = rng.randrange(-2, 6)
        if es and rng.random() < 0.2:
            name, kt, rt = "len", "IT.len()", "IT.len()"
        kexpr = kt.replace("IT", kc).replace("(N)", f"({nth})")
        rexpr = rt.replace("IT", rc).replace(", N)", f", {nth})")
        # One function per case: B-2026-11-27-71.
        kfns.append(f"fn case{c}() {{\n    let v: Vec[i64] = [{vlit}];\n    let mut pulled = 0;\n"
                    f"    let r = {kexpr};\n    println(f\"{c} {name} {{r}} {{pulled}}\");\n}}\n")
        kcalls.append(f"    case{c}();")
        rbody.append(f"    {{ let v: Vec<i64> = vec![{vlit}]; let mut pulled = 0i64;\n"
                     f"      let r = {rexpr};\n      println!(\"{c} {name} {{}} {{}}\", r, pulled); }}")
    khead = ("fn oi[T: Display](o: Option[T]) -> String {\n    match o {\n        Some(x) => f\"S{x}\",\n"
             "        None => \"N\".to_string(),\n    }\n}\n\n"
             "fn vs(v: Vec[i64]) -> String {\n    let mut s = String.new();\n    for x in v.iter() {\n"
             "        s.push_str(f\"{x},\");\n    }\n    s\n}\n\n"
             "fn sum_run(r: Slice[i64]) -> i64 {\n    let mut s = 0;\n    for x in r.iter() {\n        s += *x;\n    }\n    s\n}\n\n")
    rhead = ("#![allow(unused)]\nuse std::fmt::Display;\n"
             "fn oi<T: Display>(o: Option<T>) -> String { match o { Some(x) => format!(\"S{}\", x), None => \"N\".into() } }\n"
             "fn ou(o: Option<usize>) -> String { oi(o) }\n"
             "fn vs(v: Vec<i64>) -> String { v.iter().map(|x| format!(\"{},\", x)).collect() }\n"
             "fn nth<I: Iterator<Item = i64>>(mut it: I, n: i64) -> String { if n < 0 { \"N\".into() } else { oi(it.nth(n as usize)) } }\n")
    with tempfile.TemporaryDirectory(prefix="iter-rs-") as d:
        (Path(d) / "m.rs").write_text(rhead + "fn main() {\n" + "\n".join(rbody) + "\n}\n")
        b = subprocess.run([rustc, "-O", "--edition", "2021", "-o", str(Path(d) / "m"), str(Path(d) / "m.rs")],
                           capture_output=True, text=True)
        if b.returncode != 0:
            sys.exit("rustc failed:\n" + b.stderr[-5000:])
        want = subprocess.run([str(Path(d) / "m")], capture_output=True, text=True, check=True).stdout.splitlines()
    src = khead + "\n".join(kfns) + "\nfn main() {\n" + "\n".join(kcalls) + "\n}\n"
    res = run(src, backends=tuple(args.lanes.split(",")))
    rep.check_runs(res, [" ".join(w.split(" ", 2)[:2]) for w in want], want)
    rep.finish()


if __name__ == "__main__":
    main()
