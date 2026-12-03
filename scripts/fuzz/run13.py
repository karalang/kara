#!/usr/bin/env python3
"""Compile-time scaling for gen13: run13.py [--families a,b] [--ns 100,200,400,800,1600] [--out DIR]

For each family and N: `karac check` and `karac build --release`, wall time
(best of --reps), each in its own temp dir. A family stops growing once a
step passes --cap seconds. The growth exponent is the log-log slope between
consecutive N, and the reported one is the slope over the largest two N that
both took at least 0.2 s (below that, process start-up dominates). Writes
DIR/scaling.json and prints a table; a family whose exponent passes 1.3, or
any single program over 10 s, is what review asked to see as a perf row."""
import argparse, json, math, os, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen13  # noqa: E402


def timed(cmd, cwd, cap):
    t0 = time.monotonic()
    try:
        r = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=cap)
        return time.monotonic() - t0, r.returncode, r.stderr.decode("utf-8", "replace")[-400:]
    except subprocess.TimeoutExpired:
        return None, "timeout", ""


def slope(pts):
    pts = [(n, t) for n, t in pts if t is not None and t >= 0.2]
    if len(pts) < 2:
        return None
    (n1, t1), (n2, t2) = pts[-2], pts[-1]
    return math.log(t2 / t1) / math.log(n2 / n1)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--families", default=",".join(gen13.FAMILIES))
    ap.add_argument("--ns", default="100,200,400,800,1600")
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--cap", type=float, default=120)
    ap.add_argument("--reps", type=int, default=1)
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--out", default="/tmp/kara-fuzz13")
    a = ap.parse_args()
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    res = {}
    for fam in a.families.split(","):
        rows = []
        stop = {"check": False, "build": a.no_build}
        for n in [int(x) for x in a.ns.split(",")]:
            src = gen13.FAMILIES[fam](n)
            row = {"n": n, "bytes": len(src)}
            with tempfile.TemporaryDirectory(prefix="fz13-") as t:
                (Path(t) / "source.kara").write_text(src)
                for step, cmd in (("check", [a.karac, "check", "source.kara"]),
                                  ("build", [a.karac, "build", "--release", "source.kara"])):
                    if stop[step]:
                        row[step] = None; continue
                    best, rc, err = None, None, ""
                    for _ in range(a.reps):
                        s, rc, err = timed(cmd, t, a.cap)
                        best = s if best is None or (s is not None and s < best) else best
                    row[step] = round(best, 3) if best is not None else None
                    if rc not in (0,):
                        row[step + "_exit"] = rc; row[step + "_err"] = err
                    if best is None or best > a.cap / 2:
                        stop[step] = True
            rows.append(row)
            print(f"{fam:14} n={n:5} check={row.get('check')} build={row.get('build')}"
                  + (f" check_exit={row.get('check_exit')}" if "check_exit" in row else "")
                  + (f" build_exit={row.get('build_exit')}" if "build_exit" in row else ""), flush=True)
        res[fam] = {"rows": rows,
                    "check_exp": slope([(r["n"], r["check"]) for r in rows]),
                    "build_exp": slope([(r["n"], r["build"]) for r in rows])}
        (out / "scaling.json").write_text(json.dumps(res, indent=1))
    print("\nfamily          check-exp  build-exp  worst")
    for fam, v in res.items():
        worst = max([x for r in v["rows"] for x in (r.get("check"), r.get("build")) if x is not None] or [0])
        f = lambda x: f"{x:9.2f}" if x is not None else "        -"
        flag = " <-" if any(x is not None and x > 1.3 for x in (v["check_exp"], v["build_exp"])) or worst > 10 else ""
        print(f"{fam:14} {f(v['check_exp'])} {f(v['build_exp'])} {worst:7.1f}s{flag}")


if __name__ == "__main__":
    main()
