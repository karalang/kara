#!/usr/bin/env python3
"""wasm lane: run18.py <from> <to> --gen gen1.py [--gen gen3.py ...] [--out DIR]

Re-runs existing generators' seeds on `--target=wasm_wasi`, against the
native lanes. Per seed: `karac check`, `karac __mir-run` (the reference),
`karac __mir-llvm-run` (native), then `karac build --target=wasm_wasi` and
the module under node's WASI (preview1; runwasi.js beside this file, as no
wasmtime is installed here). For a generator with `--expected` (gen9), the
reference is that text. A finding is a wasm run whose stdout or exit code
differs from the reference while native matches it (wasm-diff), a wasm build
that fails (wasm-build-fail), or a timeout. Seeds whose native lane already
differs are counted, not reported: run.py covers them."""
import argparse, json, os, subprocess, sys, tempfile
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent


def run(cmd, cwd, timeout):
    try:
        p = subprocess.run(cmd, cwd=cwd, env=dict(os.environ, KARAC_HASH_SEED="1"), capture_output=True, timeout=timeout, stdin=subprocess.DEVNULL)
        return {"exit": p.returncode, "stdout": p.stdout.decode("utf-8", "replace"), "stderr": p.stderr.decode("utf-8", "replace")[-1500:]}
    except subprocess.TimeoutExpired:
        return {"exit": "timeout", "stdout": "", "stderr": ""}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("lo", type=int)
    ap.add_argument("hi", type=int)
    ap.add_argument("--gen", action="append", required=True)
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--out", default="/tmp/kara-fuzz18")
    ap.add_argument("--timeout", type=float, default=120)
    a = ap.parse_args()
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    fl = (out / "findings.jsonl").open("a")
    stats = Counter()
    for gen in a.gen:
        for seed in range(a.lo, a.hi + 1):
            src = subprocess.run([sys.executable, str(HERE / gen), str(seed)], capture_output=True, text=True, check=True).stdout
            exp = None
            if gen == "gen9.py":
                exp = subprocess.run([sys.executable, str(HERE / gen), str(seed), "--expected"], capture_output=True, text=True, check=True).stdout
            f = None
            with tempfile.TemporaryDirectory(prefix="fz18-") as t:
                (Path(t) / "source.kara").write_text(src)
                if run([a.karac, "check", "source.kara"], t, a.timeout)["exit"] != 0:
                    stats[gen + ":refused"] += 1
                    continue
                ref = run([a.karac, "__mir-run", "source.kara"], t, a.timeout)
                rsig = (exp, 0) if exp is not None else (ref["stdout"], ref["exit"])
                nat = run([a.karac, "__mir-llvm-run", "source.kara"], t, a.timeout)
                if (nat["stdout"], nat["exit"] != 0) != (rsig[0], rsig[1] != 0):
                    stats[gen + ":native-differs"] += 1
                    continue
                b = run([a.karac, "build", "--target=wasm_wasi", "source.kara"], t, a.timeout)
                if b["exit"] != 0 or not (Path(t) / "source.wasm").exists():
                    f = {"kind": "wasm-build-fail", "stderr": (b["stdout"] + b["stderr"])[-1500:]}
                else:
                    w = run(["node", "--no-warnings", "--stack-size=8000", str(HERE / "runwasi.js"), "source.wasm"], t, a.timeout)
                    if w["exit"] == "timeout":
                        f = {"kind": "timeout"}
                    elif (w["stdout"], w["exit"] != 0) != (rsig[0], rsig[1] != 0):
                        f = {"kind": "wasm-diff", "exit": w["exit"], "ref_exit": rsig[1], "got": w["stdout"][-1200:],
                             "want": (rsig[0] or "")[-1200:], "stderr": w["stderr"][-800:]}
            stats[gen + ":seeds"] += 1
            if f:
                f.update(seed=seed, gen=gen)
                fl.write(json.dumps(f) + "\n"); fl.flush()
                stats[gen + ":" + f["kind"]] += 1
                print(f"{gen} seed {seed}: {f['kind']}", flush=True)
    print("SUMMARY " + " ".join(f"{k}={v}" for k, v in sorted(stats.items())), flush=True)


if __name__ == "__main__":
    main()
