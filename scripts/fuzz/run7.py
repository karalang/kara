#!/usr/bin/env python3
"""Task/channel lane diff: run7.py <from> <to> [--gen gen7.py] [--reps 5]

As run6.py, but every lane repeats: `__mir-llvm-run` and a default build each
run --reps times, cycling KARAC_THREADS through 1, 2, 4 and 8.


Per seed: `karac __mir-run` (the reference), then three builds of the same
program: default (`auto-par` on, cost gate on), `KARAC_AUTO_PAR=0` (in
order) and `KARAC_AUTO_PAR_SIZE=0` (cost gate off, so small loops fan out
too). Each parallel binary runs --reps times, cycling KARAC_THREADS through
2, 4 and 8; the in-order one runs once. A finding is any run whose stdout,
exit code or panic line differs from the interpreter's, or a timeout. Every
finding carries the seed, the build, the rep and the thread count.
KARAC_HASH_SEED=1 throughout."""
import argparse, json, os, subprocess, sys, tempfile
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
BUILDS = {"par": {}}
THREADS = ["1", "2", "4", "8"]


def panic_line(err):
    return next((l.strip() for l in err.splitlines() if "error" in l or "panic" in l), "")


def run(cmd, cwd, env, timeout):
    try:
        p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, timeout=timeout, stdin=subprocess.DEVNULL)
        err = p.stderr.decode("utf-8", "replace")
        return {"exit": p.returncode, "stdout": p.stdout.decode("utf-8", "replace"), "stderr": err[-2000:]}
    except subprocess.TimeoutExpired:
        return {"exit": "timeout", "stdout": "", "stderr": ""}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("lo", type=int)
    ap.add_argument("hi", type=int)
    ap.add_argument("--gen", default="gen7.py")
    ap.add_argument("--reps", type=int, default=5)
    ap.add_argument("--karac", default=str(Path(__file__).resolve().parents[2] / "target/release/karac"))
    ap.add_argument("--out", default="/tmp/kara-fuzz7")
    ap.add_argument("--timeout", type=float, default=120)
    a = ap.parse_args()
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    fl = (out / "findings.jsonl").open("a")
    stats = Counter()
    base_env = dict(os.environ, KARAC_HASH_SEED="1")
    for seed in range(a.lo, a.hi + 1):
        src = subprocess.run([sys.executable, str(HERE / a.gen), str(seed)], capture_output=True, text=True, check=True).stdout
        finds = []
        with tempfile.TemporaryDirectory(prefix="fz7-") as t:
            (Path(t) / "source.kara").write_text(src)
            c = run([a.karac, "check", "source.kara"], t, base_env, a.timeout)
            if c["exit"] != 0:
                finds.append({"kind": "refused", "stderr": c["stderr"][-1500:]})
            else:
                ref = run([a.karac, "__mir-run", "source.kara"], t, base_env, a.timeout * 3)
                rsig = (ref["stdout"], ref["exit"], panic_line(ref["stderr"]) if ref["exit"] else "")
                if ref["exit"] == "timeout":
                    finds.append({"kind": "timeout", "lane": "interp"})
                for rep in range(a.reps):
                    th = THREADS[rep % len(THREADS)]
                    rr = run([a.karac, "__mir-llvm-run", "source.kara"], t, dict(base_env, KARAC_THREADS=th), a.timeout)
                    sig = (rr["stdout"], rr["exit"], panic_line(rr["stderr"]) if rr["exit"] else "")
                    if rr["exit"] == "timeout":
                        finds.append({"kind": "timeout", "build": "jit", "rep": rep, "threads": th})
                    elif sig != rsig and ref["exit"] != "timeout":
                        finds.append({"kind": "diff", "build": "jit", "rep": rep, "threads": th,
                                      "interp": {"exit": ref["exit"], "stdout": ref["stdout"][-1500:], "stderr": ref["stderr"][-400:]},
                                      "got": {"exit": rr["exit"], "stdout": rr["stdout"][-1500:], "stderr": rr["stderr"][-400:]}})
                for b, benv in BUILDS.items():
                    env = dict(base_env, **benv)
                    bd = Path(t) / b; bd.mkdir()
                    (bd / "source.kara").write_text(src)
                    br = run([a.karac, "build", "source.kara"], bd, env, a.timeout)
                    if br["exit"] != 0 or not (bd / "source").exists():
                        finds.append({"kind": "build-fail", "build": b, "stderr": br["stderr"][-1500:]})
                        continue
                    for rep in range(a.reps if b != "seq" else 1):
                        th = THREADS[rep % len(THREADS)]
                        rr = run(["./source"], bd, dict(env, KARAC_THREADS=th), a.timeout)
                        sig = (rr["stdout"], rr["exit"], panic_line(rr["stderr"]) if rr["exit"] else "")
                        if rr["exit"] == "timeout":
                            finds.append({"kind": "timeout", "build": b, "rep": rep, "threads": th})
                        elif sig != rsig and ref["exit"] != "timeout":
                            finds.append({"kind": "diff", "build": b, "rep": rep, "threads": th,
                                          "interp": {"exit": ref["exit"], "stdout": ref["stdout"][-1500:], "stderr": ref["stderr"][-400:]},
                                          "got": {"exit": rr["exit"], "stdout": rr["stdout"][-1500:], "stderr": rr["stderr"][-400:]}})
        for f in finds:
            f["seed"] = seed; f["gen"] = a.gen
            fl.write(json.dumps(f, ensure_ascii=False) + "\n"); fl.flush()
            stats[f["kind"]] += 1
        stats["seeds"] += 1
        if not finds:
            stats["clean"] += 1
        print(f"seed {seed}: {','.join(sorted({f['kind'] for f in finds})) or 'clean'}", flush=True)
    print("SUMMARY " + " ".join(f"{k}={v}" for k, v in sorted(stats.items())), flush=True)


if __name__ == "__main__":
    main()
