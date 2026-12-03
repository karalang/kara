#!/usr/bin/env python3
"""Lane-diff fuzz harness: run.py <from> <to> [--gen genN.py] [--crash-ok] [--oracle] [--karac K] [--out DIR]

For each generator seed: generate, then run on mir-interp, mir-llvm,
mir-llvm-asan and mir-build with KARAC_HASH_SEED=1. A finding is any of:
  refused   - karac check refuses a generated program (generator gap or false positive)
  diff      - stdout or exit code differs between lanes
  asan      - the ASan lane reports (stderr has AddressSanitizer/LeakSanitizer)
  balance   - a lane's output does not drop every made R exactly once
  crash     - nonzero exit on any lane (also a diff unless all agree)
  timeout   - any lane timed out
Each finding is one JSON line in DIR/findings.jsonl carrying the seed, so
`<gen> <seed>` regenerates the program.
"""
import argparse, json, re, subprocess, sys, tempfile, time
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "corpus"))
from corpus_lib import run_program  # noqa: E402

HERE = Path(__file__).resolve().parent
LANES = ["mir-interp", "mir-llvm", "mir-llvm-asan", "mir-build"]


def balance(out: str):
    made = Counter(int(m) for m in re.findall(r"^mk(\d+)$", out, re.M))
    # loop resources print mk<k*100+i>; their drops print the same id
    dropped = Counter(int(m) for m in re.findall(r"^d(\d+)$", out, re.M))
    bad = {i: (made[i], dropped[i]) for i in set(made) | set(dropped) if made[i] != dropped[i]}
    return bad


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("lo", type=int)
    ap.add_argument("hi", type=int)
    ap.add_argument("--karac", default=str(Path(__file__).resolve().parents[2] / "target/release/karac"))
    ap.add_argument("--out", default="/tmp/kara-fuzz")
    ap.add_argument("--timeout", type=float, default=60)
    ap.add_argument("--lanes", default=",".join(LANES))
    ap.add_argument("--gen", default="gen1.py")
    ap.add_argument("--oracle", action="store_true", help="the generator prints the expected stdout with --expected; every lane must match it")
    ap.add_argument("--crash-ok", action="store_true", help="a panic every lane agrees on is not a finding")
    a = ap.parse_args()
    lanes = a.lanes.split(",")
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    fl = (out / "findings.jsonl").open("a")
    stats = Counter()
    for seed in range(a.lo, a.hi + 1):
        src = subprocess.run([sys.executable, str(HERE / a.gen), str(seed)],
                             capture_output=True, text=True, check=True).stdout
        expected = None
        if a.oracle:
            expected = subprocess.run([sys.executable, str(HERE / a.gen), str(seed), "--expected"],
                                      capture_output=True, text=True, check=True).stdout
        with tempfile.TemporaryDirectory(prefix="fz-") as t:
            e = Path(t); (e / "source.kara").write_text(src)
            res = {}
            for ln in lanes:
                r = run_program(e, ln, a.karac, a.timeout, {"KARAC_HASH_SEED": "1"})
                dec = lambda b: b.decode("utf-8", "replace") if isinstance(b, bytes) else (b or "")
                res[ln] = {"status": r["status"], "exit": r.get("exit"),
                           "stdout": dec(r.get("stdout")), "stderr": dec(r.get("stderr"))[-3000:]}
                if r["status"] == "refused":
                    break
        finds = []
        ran = {k: v for k, v in res.items() if v["status"] == "ran"}
        for k, v in res.items():
            if v["status"] == "refused":
                finds.append({"kind": "refused", "lane": k, "stderr": v["stderr"][-1500:]})
            if v["status"] == "timeout":
                finds.append({"kind": "timeout", "lane": k})
        pl = lambda v: next((l.strip() for l in v["stderr"].splitlines() if "error" in l or "panic" in l), "") if v["exit"] else ""
        sig = {k: (v["stdout"], v["exit"], pl(v)) for k, v in ran.items()}
        if len(set(sig.values())) > 1:
            finds.append({"kind": "diff", "lanes": {k: {"exit": v["exit"], "stdout": v["stdout"][-2000:],
                                                       "stderr": v["stderr"][-800:]} for k, v in ran.items()}})
        for k, v in ran.items():
            if expected is not None and v["stdout"] != expected:
                bad = [(x, y) for x, y in zip(expected.splitlines(), v["stdout"].splitlines()) if x != y]
                finds.append({"kind": "oracle", "lane": k, "lines": bad[:20], "exit": v["exit"], "stderr": v["stderr"][-600:]})
            if "Sanitizer" in v["stderr"]:
                finds.append({"kind": "asan", "lane": k, "stderr": v["stderr"]})
            if v["exit"] != 0 and not (a.crash_ok and len(set(sig.values())) == 1 and len(ran) == len(lanes)):
                finds.append({"kind": "crash", "lane": k, "exit": v["exit"], "stderr": v["stderr"][-1500:]})
            b = balance(v["stdout"])
            if b and v["exit"] == 0:
                finds.append({"kind": "balance", "lane": k, "bad": {str(i): c for i, c in b.items()}})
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
