#!/usr/bin/env python3
"""Cold interleaved builds of the exact base, tested PR and shared Rust twin.

The normal hyperfine/static gate never calls this. On a valid ratio failure
the workflow builds the tested merge commit's first parent with the same
toolchain, then runs this comparator on the same runner. Each complete round
contains one cold compile for each compiler; orders rotate to avoid giving one
compiler all the early/late samples. Both native synthetic twins must agree
with rustc before measuring. The seed kata remains compile-only.
"""

import argparse
import itertools
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from compare import PAIRED_RUNS


def checked_run(cmd, cwd, env=None):
    result = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True,
                            timeout=300, check=False)
    if result.returncode:
        raise RuntimeError(
            f"{cmd[0]} failed ({result.returncode}):\n"
            f"{result.stdout.decode(errors='replace')}{result.stderr.decode(errors='replace')}")
    return result.stdout


def compile_one(variant, workload, binaries, cwd):
    kara = variant != "rustc"
    output = cwd / (workload if kara else workload + "_rs")
    output.unlink(missing_ok=True)
    env = os.environ.copy()
    if kara:
        compiler = binaries[variant]
        env["KARAC_RUNTIME"] = str(compiler.parent / "libkarac_runtime.a")
        cmd = [str(compiler), "build", workload + ".kara"]
    else:
        cmd = ["rustc", "-O", "-o", output.name, workload + ".rs"]
    start = time.perf_counter()
    stdout = checked_run(cmd, cwd, env)
    elapsed = time.perf_counter() - start
    # Reject a compiler lacking LLVM, a missing executable, or a stale output.
    if (kara and not any(line.startswith(b"Built:") for line in stdout.splitlines())
            or not output.is_file() or not os.access(output, os.X_OK)):
        raise RuntimeError(f"{variant}: no native build artifact for {workload}")
    return elapsed, output


def oracle(binaries, cwd):
    expected = None
    for variant in ("rustc", "base", "head"):
        _, output = compile_one(variant, "synthetic", binaries, cwd)
        actual = checked_run([str(output)], cwd)
        if expected is None:
            expected = actual
        elif actual != expected:
            raise RuntimeError(f"synthetic twin divergence for {variant}: {actual!r} != {expected!r}")
    print(f"synthetic twin oracle: all three printed {expected.decode(errors='replace').strip()}")


def measure(binaries, cwd, counts):
    results = {}
    orders = list(itertools.permutations(("base", "head", "rustc")))
    for workload in PAIRED_RUNS:
        rounds = []
        warmup = 3 if workload == "seed_kata" else 1
        for i in range(-warmup, counts[workload]):
            row = {}
            for variant in orders[i % len(orders)]:
                row[variant], _ = compile_one(variant, workload, binaries, cwd)
            if i >= 0:
                rounds.append(row)
        results[workload] = rounds
        print(f"{workload}: {len(rounds)} complete paired cold rounds")
    return {"workloads": results}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", required=True, type=Path)
    parser.add_argument("--head", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    # Lower counts support local smoke tests; compare.py rejects incomplete
    # counts for an actual gate.
    parser.add_argument("--runs-short", type=int, default=PAIRED_RUNS["seed_kata"])
    parser.add_argument("--runs-long", type=int, default=PAIRED_RUNS["synthetic"])
    args = parser.parse_args()
    if args.runs_short <= 0 or args.runs_long <= 0:
        parser.error("run counts must be positive")
    binaries = {"base": args.base.absolute(), "head": args.head.absolute()}
    output = args.output.absolute()
    output.unlink(missing_ok=True)
    for variant, compiler in binaries.items():
        if not compiler.is_file() or not os.access(compiler, os.X_OK):
            parser.error(f"{variant}: missing executable {compiler}")
        if not (compiler.parent / "libkarac_runtime.a").is_file():
            parser.error(f"{variant}: matching runtime archive is missing")
    corpus = Path(__file__).resolve().parent
    with tempfile.TemporaryDirectory(prefix="kara-speed-paired-") as directory:
        cwd = Path(directory)
        for workload in PAIRED_RUNS:
            for ext in ("kara", "rs"):
                name = workload + "." + ext
                shutil.copyfile(corpus / name, cwd / name)
        oracle(binaries, cwd)
        data = measure(binaries, cwd, {"seed_kata": args.runs_short,
                                       "synthetic": args.runs_long})
    output.write_text(json.dumps(data, indent=2) + "\n")


if __name__ == "__main__":
    main()
