#!/usr/bin/env python3
"""Shrink a gen12 finding: minimize.py <file> <kind> [--tool check|fmt|fix] [--timeout S]

kind is `timeout` (the tool runs past --timeout seconds) or `crash` (the tool
panics: `panicked at`, exit 101, or a signal). Greedy delta debugging, first
over lines, then over klex tokens, then over characters; every candidate
runs in its own temp dir. Prints the smallest input that still fails."""
import argparse, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from klex import lex  # noqa: E402

K = str(HERE.parents[1] / "target/release/karac")


def fails(text, kind, tool, timeout):
    with tempfile.TemporaryDirectory(prefix="min12-") as t:
        p = Path(t) / "m.kara"; p.write_text(text)
        cmd = [K, tool, "m.kara"] + (["--output=json"] if tool == "check" else [])
        try:
            r = subprocess.run(cmd, cwd=t, capture_output=True, timeout=timeout, env=dict(os.environ, RUST_BACKTRACE="0"))
        except subprocess.TimeoutExpired:
            return kind == "timeout"
        err = r.stderr.decode("utf-8", "replace")
        return kind == "crash" and ("panicked at" in err or r.returncode == 101 or r.returncode < 0)


def ddmin(parts, ok):
    n = 2
    while len(parts) >= 2:
        chunk = max(1, len(parts) // n)
        reduced = False
        for i in range(0, len(parts), chunk):
            cand = parts[:i] + parts[i + chunk:]
            if cand and ok(cand):
                parts = cand; n = max(n - 1, 2); reduced = True; break
        if not reduced:
            if chunk == 1:
                break
            n = min(len(parts), n * 2)
    return parts


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("file"); ap.add_argument("kind", choices=["timeout", "crash"])
    ap.add_argument("--tool", default="check"); ap.add_argument("--timeout", type=float, default=3)
    a = ap.parse_args()
    text = Path(a.file).read_text()
    f = lambda s: fails(s, a.kind, a.tool, a.timeout)
    if not f(text):
        sys.exit("does not fail as given")
    lines = ddmin(text.splitlines(keepends=True), lambda p: f("".join(p)))
    text = "".join(lines)
    toks = lex(text)
    pieces, last = [], 0
    for s, e, _ in toks:  # each piece is a token plus the whitespace before it
        pieces.append(text[last:e]); last = e
    if last < len(text):
        pieces.append(text[last:])
    text = "".join(ddmin(pieces, lambda p: f("".join(p))))
    text = "".join(ddmin(list(text), lambda p: f("".join(p))))
    sys.stdout.write(text)


if __name__ == "__main__":
    main()
