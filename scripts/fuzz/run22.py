#!/usr/bin/env python3
"""Lane diff for gen22: run22.py [--seeds A-B] [--lanes jit,build,asan] [--out DIR]

Each seed's program runs on the interpreter (`karac __mir-run`, the oracle),
then on each compiled lane: `karac run` (jit), `karac build --release` plus
the binary (build), and `__mir-llvm-asan` (asan). Kinds: refused (check or
the interpreter stops), crash (a lane exits nonzero), asan, diff (with the
first differing line). B-2026-12-04-60 shows as a diff on a list-literal
buffer's lines, or as a crash."""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen22  # noqa: E402

ENV = dict(os.environ, KARAC_HASH_SEED="1")


def run(cmd, cwd, timeout):
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, env=ENV)
        return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return "timeout", "", ""


def one(seed, karac, lanes, timeout):
    src = gen22.gen(seed)
    found = []
    with tempfile.TemporaryDirectory(prefix="fz22-") as d:
        (Path(d) / "a.kara").write_text(src)
        rc, want, se = run([karac, "__mir-run", "a.kara"], d, timeout)
        if rc != 0:
            return src, [{"kind": "refused", "msg": (want + se)[-1500:]}]
        cmds = {"jit": [[karac, "run", "a.kara"]], "build": [[karac, "build", "--release", "-o", "a.out", "a.kara"], ["./a.out"]],
                "asan": [[karac, "__mir-llvm-asan", "a.kara"]]}
        for lane in lanes:
            so = None
            for cmd in cmds[lane]:
                rc, so, se = run(cmd, d, timeout)
                if "Sanitizer" in se:
                    found.append({"kind": "asan", "lane": lane, "msg": se[-2000:]}); so = None; break
                if rc != 0:
                    found.append({"kind": "crash", "lane": lane, "rc": rc, "msg": (so + se)[-800:]}); so = None; break
            if so is not None and so != want:
                gl, wl = so.split("\n"), want.split("\n")
                k = next(i for i in range(max(len(gl), len(wl))) if (gl[i:i + 1] or [None]) != (wl[i:i + 1] or [None]))
                found.append({"kind": "diff", "lane": lane, "got": gl[k] if k < len(gl) else None,
                              "want": wl[k] if k < len(wl) else None})
    return src, found


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-200")
    ap.add_argument("--lanes", default="jit,build,asan")
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--timeout", type=float, default=120)
    ap.add_argument("--out", default="/tmp/kara-fuzz22")
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.seeds.split("-"))
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(out / "findings.jsonl", "a") as f:
        for seed in range(lo, hi + 1):
            src, found = one(seed, a.karac, a.lanes.split(","), a.timeout)
            tally["seeds"] = tally.get("seeds", 0) + 1
            for x in found:
                x.update(seed=seed)
                key = f"{x.get('lane', 'interp')}:{x['kind']}"
                tally[key] = tally.get(key, 0) + 1
                f.write(json.dumps(dict(x, source=src)) + "\n"); f.flush()
                print(f"seed {seed}: {key} got={x.get('got')!r} want={x.get('want')!r} {x.get('msg', '')[-200:]!r}", flush=True)
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
