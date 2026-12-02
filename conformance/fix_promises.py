"""The refused and deprecated spellings that docs/library/core-types.md,
strings.md and collections.md promise a `karac fix` for, held to the
promise: `karac check --output=json` must report a diagnostic on each
carrying a machine-applicable fix (`replacement` or `fix_diff`, design.md
§ One fix shape); `karac fix` must leave a program that checks with no error
or warning; and that program must print what the case expects on the
interpreter and the compiled build.

    python3 conformance/fix_promises.py [--lanes interp,build]
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from harness import KARAC, run

# (name, page sentence, source, expected stdout after the fix)
CASES = [
    ("option_as_deref", "core-types.md `as_deref`: karac fix inserts .as_deref() on the owned side", """
fn token() -> Option[String] {
    Some("abc".to_string())
}

fn main() {
    let want: Str = "abc";
    println(token() == Some(want));
}
""", "true\n"),
    ("option_flatten", "core-types.md: .flatten() over Option items is refused, and its fix keeps the values with .filter_map", """
fn main() {
    let v: Vec[Option[i64]] = [Some(1), None, Some(3)];
    let w: Vec[i64] = v.into_iter().flatten().collect();
    println(w);
}
""", "[1, 3]\n"),
    ("option_is_ok", "core-types.md: is_ok/is_err on an Option warn, and karac fix rewrites them", """
fn main() {
    let o: Option[i64] = Some(3);
    let n: Option[i64] = None;
    println(f"{o.is_ok()} {n.is_ok()} {o.is_err()} {n.is_err()}");
}
""", "true false false true\n"),
    ("reverse_tuple_struct", "core-types.md Reverse: Reverse(x), r.0 and Reverse<T> are rewritten", """
use std::cmp::Reverse;

fn main() {
    let mut v: Vec[(Reverse<i64>, i64)] = [];
    v.push((Reverse(3), 1));
    v.push((Reverse(7), 2));
    v.sort();
    println(f"{v[0].0.0} {v[0].1}");
}
""", "7 2\n"),
    ("str_slice", "strings.md `slice`: karac check warns and karac fix rewrites s.slice(a, b) to s[a..b]", """
fn main() {
    let s = "héllo".to_string();
    println(s.slice(0, 3));
}
""", "hé\n"),
    ("str_char_pattern", "strings.md: every pattern is a Str; a char pattern is refused with its Str spelling", """
fn main() {
    let s = "banana";
    println(s.replacen('a', "o", 1));
    println(s.contains('n'));
}
""", "bonana\ntrue\n"),
    ("copy_from_slice", "collections.md `copy_from_slice`: refused, and karac fix writes the range assignment or clone_from_slice", """
fn main() {
    let mut a: Vec[i64] = [1, 2, 3, 4];
    let b: Vec[i64] = [9, 8];
    a[1..3].copy_from_slice(b);
    println(a);
    let mut s: Vec[String] = ["x".to_string(), "y".to_string()];
    let t: Vec[String] = ["p".to_string(), "q".to_string()];
    s.copy_from_slice(t);
    println(s);
}
""", "[1, 9, 8, 4]\n[p, q]\n"),
]


def diags(path):
    r = subprocess.run([KARAC, "check", "--output=json", str(path)], capture_output=True, text=True)
    try:
        return json.loads(r.stdout).get("diagnostics", [])
    except json.JSONDecodeError:
        return [{"severity": "error", "message": "no JSON: " + (r.stdout + r.stderr)[-300:]}]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lanes", default="interp,build")
    lanes = tuple(ap.parse_args().lanes.split(","))
    passed = failed = 0
    for name, sentence, src, want in CASES:
        problems = []
        with tempfile.TemporaryDirectory(prefix="kara-fix-") as d:
            p = Path(d) / "main.kara"
            p.write_text(src.lstrip())
            before = [x for x in diags(p) if x.get("severity") in ("error", "warning")]
            if not before:
                problems.append("no diagnostic before the fix")
            for x in before:
                if not x.get("replacement") and not x.get("fix_diff"):
                    problems.append(f"no machine-applicable fix: {x.get('code')} {x.get('message', '')[:160]}")
            subprocess.run([KARAC, "fix", str(p)], capture_output=True, text=True)
            fixed = p.read_text()
            after = [x for x in diags(p) if x.get("severity") in ("error", "warning")]
            for x in after:
                problems.append(f"after the fix: {x.get('code')} {x.get('message', '')[:160]}")
            if not after:
                res = run(fixed, backends=lanes)
                for lane in lanes:
                    for code, out, err in res.get(lane, []):
                        if code != 0 or out != want:
                            problems.append(f"[{lane}] exit {code}, got {out!r}, want {want!r} {err[-200:]}")
        if problems:
            failed += 1
            print(f"FAIL {name} ({sentence})")
            for pr in problems:
                print("    " + pr)
            print("    fixed text:\n" + "\n".join("      " + ln for ln in fixed.splitlines()))
        else:
            passed += 1
    print(f"fix_promises: {passed} passed, {failed} failed")
    sys.exit(1 if failed or not passed else 0)


if __name__ == "__main__":
    main()
