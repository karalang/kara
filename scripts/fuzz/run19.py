#!/usr/bin/env python3
"""Lane diff for gen19: run19.py [--seeds A-B] [--lanes interp,jit,build,asan] [--out DIR]

Each seed's program goes into a fresh temp dir, must pass `karac check`, and
runs on each lane; every lane's stdout must equal the oracle's: the regex
lines from conformance/regex_oracle (the Rust `regex` crate regex.md names),
then the normalization lines from Python's unicodedata. The build lanes link
the opt-in `regex` and `unicode` archives (CLAUDE.md § Runtime archives),
which must be built at the runtime's current source. Kinds: refused, crash
(a lane exits nonzero or times out), asan, diff (with the first differing
line). Findings go to DIR/findings.jsonl with the source."""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen19  # noqa: E402

KARAC = str(HERE.parents[1] / "target/release/karac")
ENV = dict(os.environ, KARAC_HASH_SEED="1")


def expected(g):
    return [l for case in gen19.conf_regex.oracle(g["regex_cases"]) for l in case] + g["expected_norm"]


def one(seed, lanes, timeout, split):
    g = gen19.generate(seed)
    if split:  # B-2026-12-04-16: each opt-in in its own program
        re_lines = [l for case in gen19.conf_regex.oracle(g["regex_cases"]) for l in case]
        found = []
        for src, want in ((g["source_regex"], re_lines), (g["source_norm"], g["expected_norm"])):
            found += run_prog(src, "\n".join(want) + "\n", lanes, timeout)
        return g, found
    return g, run_prog(g["source"], "\n".join(expected(g)) + "\n", lanes, timeout)


def run_prog(source, want, lanes, timeout):
    found = []
    with tempfile.TemporaryDirectory(prefix="fz19-", dir=os.environ.get("FZ_TMP")) as d:
        (Path(d) / "a.kara").write_text(source)
        c = subprocess.run([KARAC, "check", "a.kara"], cwd=d, capture_output=True, text=True, env=ENV)
        if c.returncode != 0:
            return [{"kind": "refused", "msg": (c.stdout + c.stderr)[-1500:]}]
        cmds = {"interp": [[KARAC, "__mir-run", "a.kara"]], "jit": [[KARAC, "run", "a.kara"]],
                "build": [[KARAC, "build", "-o", "a.out", "a.kara"], ["./a.out"]],
                "asan": [[KARAC, "__mir-llvm-asan", "a.kara"]]}
        for lane in lanes:
            so = None
            for cmd in cmds[lane]:
                try:
                    p = subprocess.run(cmd, cwd=d, capture_output=True, timeout=timeout, env=ENV)
                except subprocess.TimeoutExpired:
                    found.append({"kind": "crash", "lane": lane, "msg": "timeout"})
                    break
                so, se = p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
                if "Sanitizer" in se:
                    found.append({"kind": "asan", "lane": lane, "msg": se[-3000:]})
                    break
                if p.returncode != 0:
                    found.append({"kind": "crash", "lane": lane, "rc": p.returncode, "msg": (so + se)[-1500:]})
                    break
            else:
                if so != want:
                    gl, wl = so.split("\n"), want.split("\n")
                    k = next((i for i in range(max(len(gl), len(wl))) if (gl[i:i + 1] or [None]) != (wl[i:i + 1] or [None])), 0)
                    found.append({"kind": "diff", "lane": lane, "line": k + 1,
                                  "got": gl[k] if k < len(gl) else None, "want": wl[k] if k < len(wl) else None})
    return found


def main():
    global KARAC
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-100")
    ap.add_argument("--lanes", default="interp,jit,build,asan")
    ap.add_argument("--karac", default=KARAC)
    ap.add_argument("--timeout", type=float, default=180)
    ap.add_argument("--out", default="/tmp/kara-fuzz19")
    ap.add_argument("--together", action="store_true", help="one program using both opt-ins (B-2026-12-04-16)")
    a = ap.parse_args()
    KARAC = a.karac
    lo, hi = (int(x) for x in a.seeds.split("-"))
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(out / "findings.jsonl", "a") as f:
        for seed in range(lo, hi + 1):
            g, found = one(seed, a.lanes.split(","), a.timeout, not a.together)
            tally["seeds"] = tally.get("seeds", 0) + 1
            for x in found:
                x.update(seed=seed)
                key = f"{x.get('lane', 'check')}:{x['kind']}"
                tally[key] = tally.get(key, 0) + 1
                f.write(json.dumps(dict(x, source=g["source"])) + "\n"); f.flush()
                print(f"seed {seed}: {key} line {x.get('line', '')} got={x.get('got')!r} want={x.get('want')!r} "
                      f"{x.get('msg', '')[-300:]}", flush=True)
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
