#!/usr/bin/env python3
"""Release-lane check for gen21: run21.py [--seeds A-B] [--levels 2,3] [--out DIR]

Each seed's program runs on the interpreter (`karac __mir-run`, the oracle),
then is built with `karac build --release` at each -O level and run. A
segfault, any other nonzero exit or a different stdout is a finding (kinds:
refused, crash, diff), written to DIR/findings.jsonl with the source. The
fault B-2026-12-04-55 describes shows as a crash with rc -11 (SIGSEGV)."""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen21  # noqa: E402

ENV = dict(os.environ, KARAC_HASH_SEED="1")


def run(cmd, cwd, timeout, env=ENV):
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, env=env)
        return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return "timeout", "", ""


def one(seed, karac, levels, timeout):
    src = gen21.gen(seed)
    found = []
    with tempfile.TemporaryDirectory(prefix="fz21-") as d:
        (Path(d) / "a.kara").write_text(src)
        rc, want, se = run([karac, "__mir-run", "a.kara"], d, timeout)
        if rc != 0:
            return src, [{"kind": "refused", "msg": (want + se)[-1500:]}]
        for o in levels:
            env = dict(ENV, KARAC_OPT_LEVEL=str(o))
            rc, so, se = run([karac, "build", "--release", "-o", f"o{o}", "a.kara"], d, timeout, env)
            if rc != 0:
                found.append({"kind": "refused", "lane": f"O{o}", "msg": (so + se)[-1500:]})
                continue
            rc, so, se = run([f"./o{o}"], d, timeout)
            if rc != 0:
                found.append({"kind": "crash", "lane": f"O{o}", "rc": rc, "msg": se[-800:]})
            elif so != want:
                found.append({"kind": "diff", "lane": f"O{o}", "got": so[-300:], "want": want[-300:]})
    return src, found


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-200")
    ap.add_argument("--levels", default="2,3")
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--timeout", type=float, default=120)
    ap.add_argument("--out", default="/tmp/kara-fuzz21")
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.seeds.split("-"))
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(out / "findings.jsonl", "a") as f:
        for seed in range(lo, hi + 1):
            src, found = one(seed, a.karac, [int(x) for x in a.levels.split(",")], a.timeout)
            tally["seeds"] = tally.get("seeds", 0) + 1
            for x in found:
                x.update(seed=seed)
                key = f"{x.get('lane', 'interp')}:{x['kind']}"
                tally[key] = tally.get(key, 0) + 1
                f.write(json.dumps(dict(x, source=src)) + "\n"); f.flush()
                print(f"seed {seed}: {key} rc={x.get('rc', '')} {x.get('msg', x.get('got', ''))[-200:]!r}", flush=True)
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
