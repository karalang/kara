#!/usr/bin/env python3
"""select / timeout / deadline sweep for gen16: run16.py <from> <to> [--reps 5]

Per seed: `karac check`, then `karac __mir-run` once, `karac __mir-llvm-run`
--reps times and a built binary --reps times, the repeated lanes cycling
KARAC_THREADS through 1, 2, 4 and 8 (as run7.py). Every run's stdout must hold
gen16's expected list (gen16.matches: lines in order, drop lines as
multisets where the spec leaves their order open). Kinds: refused,
build-fail, timeout, crash (nonzero exit), oracle. KARAC_HASH_SEED=1."""
import argparse, json, os, subprocess, sys, tempfile
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen16  # noqa: E402

THREADS = ["1", "2", "4", "8"]


def run(cmd, cwd, env, timeout):
    try:
        p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, timeout=timeout, stdin=subprocess.DEVNULL)
        return {"exit": p.returncode, "stdout": p.stdout.decode("utf-8", "replace"), "stderr": p.stderr.decode("utf-8", "replace")[-2000:]}
    except subprocess.TimeoutExpired:
        return {"exit": "timeout", "stdout": "", "stderr": ""}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("lo", type=int)
    ap.add_argument("hi", type=int)
    ap.add_argument("--reps", type=int, default=5)
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--out", default="/tmp/kara-fuzz16")
    ap.add_argument("--timeout", type=float, default=120)
    a = ap.parse_args()
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    fl = (out / "findings.jsonl").open("a")
    stats = Counter()
    base = dict(os.environ, KARAC_HASH_SEED="1")
    for seed in range(a.lo, a.hi + 1):
        src, exp = gen16.generate(seed)
        finds = []

        def judge(lane, rr, th):
            if rr["exit"] == "timeout":
                finds.append({"kind": "timeout", "lane": lane, "threads": th})
            elif rr["exit"] != 0:
                finds.append({"kind": "crash", "lane": lane, "threads": th, "exit": rr["exit"], "stderr": rr["stderr"][-800:], "stdout": rr["stdout"][-800:]})
            else:
                ok, at = gen16.matches(rr["stdout"], exp)
                if not ok:
                    got = rr["stdout"].split("\n")
                    finds.append({"kind": "oracle", "lane": lane, "threads": th, "at": at,
                                  "got": got[max(0, at - 3):at + 4], "want": exp[max(0, at - 3):at + 4]})

        with tempfile.TemporaryDirectory(prefix="fz16-") as t:
            (Path(t) / "source.kara").write_text(src)
            c = run([a.karac, "check", "source.kara"], t, base, a.timeout)
            if c["exit"] != 0:
                finds.append({"kind": "refused", "stderr": (c["stdout"] + c["stderr"])[-1500:]})
            else:
                judge("interp", run([a.karac, "__mir-run", "source.kara"], t, base, a.timeout), "-")
                for rep in range(a.reps):
                    th = THREADS[rep % 4]
                    judge("jit", run([a.karac, "__mir-llvm-run", "source.kara"], t, dict(base, KARAC_THREADS=th), a.timeout), th)
                b = run([a.karac, "build", "source.kara"], t, base, a.timeout)
                if b["exit"] != 0 or not (Path(t) / "source").exists():
                    finds.append({"kind": "build-fail", "stderr": (b["stdout"] + b["stderr"])[-1500:]})
                else:
                    for rep in range(a.reps):
                        th = THREADS[rep % 4]
                        judge("build", run(["./source"], t, dict(base, KARAC_THREADS=th), a.timeout), th)
        for f in finds:
            f["seed"] = seed
            fl.write(json.dumps(f, ensure_ascii=False) + "\n"); fl.flush()
            stats[f["kind"]] += 1
        stats["seeds"] += 1
        stats["clean"] += not finds
        print(f"seed {seed}: " + (", ".join(f"{f['kind']}:{f.get('lane', '')}/{f.get('threads', '')}" for f in finds) or "clean"), flush=True)
    print("SUMMARY " + " ".join(f"{k}={v}" for k, v in sorted(stats.items())), flush=True)


if __name__ == "__main__":
    main()
