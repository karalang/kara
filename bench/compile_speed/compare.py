#!/usr/bin/env python3
"""Gate + report logic for the compile-speed bench.

Reads hyperfine-schema JSON (latest.json from bench.sh; baseline.json committed
to the repo) where each result is named `<compiler>:<workload>` with compilers
`karac` / `rustc`.

The gated quantity is the karac/rustc RATIO per workload, not the absolute
karac time: both compilers shift together across runner generations, so the
ratio is far more stable than either absolute (see README.md § Baseline).
Absolute deltas are reported as context.

Modes:
  --ratios-only                 print per-workload ratios (bench.sh footer)
  --baseline B [--markdown F]   gate: fail (exit 1) if any workload's ratio
                                exceeds baseline ratio by more than
                                --threshold (default 30%); write a markdown
                                report for the PR comment / step summary
  --write-baseline B            rewrite B when a new workload is measured or
                                a watched ratio moves beyond --drift (5%);
                                leave B alone if any ratio would worsen
  --allow-regression             allow an intentional baseline increase for
                                review in a regular PR; CI never sets this
  --drift-out F                  write a markdown record of a proposed or
                                completed baseline refresh
"""

import argparse
import json
import math
import sys
from pathlib import Path


# Keep this in sync with the measured corpus in bench.sh. Checking the
# committed baseline as well prevents existing workloads from disappearing.
REQUIRED_WORKLOADS = {"seed_kata", "synthetic"}
COMPILERS = {"karac", "rustc"}


def load_ratios(path, *, allow_empty=False):
    payload = Path(path).read_text()
    data = json.loads(payload)
    if not isinstance(data, dict) or not isinstance(data.get("results"), list):
        raise ValueError(f"{path}: expected a benchmark results list")
    table = {}
    for result in data["results"]:
        name = result.get("command") if isinstance(result, dict) else None
        if not isinstance(name, str) or ":" not in name:
            raise ValueError(f"{path}: expected a compiler:workload result, got {name!r}")
        compiler, workload = name.split(":", 1)
        if compiler not in COMPILERS or not workload:
            raise ValueError(f"{path}: invalid benchmark result {name!r}")
        mean = result.get("mean")
        if type(mean) not in (int, float) or not math.isfinite(mean) or mean <= 0:
            raise ValueError(f"{path}: {name} needs a positive, finite mean")
        pair = table.setdefault(workload, {})
        if compiler in pair:
            raise ValueError(f"{path}: duplicate result for {name}")
        pair[compiler] = mean

    out = {}
    for workload, pair in sorted(table.items()):
        missing = COMPILERS - pair.keys()
        if missing:
            names = ", ".join(f"{c}:{workload}" for c in sorted(missing))
            raise ValueError(f"{path}: missing measurements: {names}")
        k, r = pair["karac"], pair["rustc"]
        ratio = k / r
        if not math.isfinite(ratio) or ratio <= 0:
            raise ValueError(f"{path}: {workload} needs a positive, finite ratio")
        out[workload] = (k, r, ratio)
    if not out and not allow_empty:
        raise ValueError(f"{path}: no benchmark measurements")
    return payload, out


def require_workloads(latest, expected, path):
    missing = expected - latest.keys()
    if missing:
        raise ValueError(f"{path}: missing workloads: {', '.join(sorted(missing))}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--latest", required=True)
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--baseline")
    mode.add_argument("--ratios-only", action="store_true")
    mode.add_argument("--write-baseline")
    ap.add_argument("--allow-regression", action="store_true",
                    help="write-baseline: allow weakening the gate for a reviewed update")
    ap.add_argument("--markdown")
    ap.add_argument("--threshold", type=float, default=0.30,
                    help="gate: max allowed ratio regression vs baseline")
    ap.add_argument("--drift", type=float, default=0.05,
                    help="write-baseline: min ratio movement that rewrites")
    ap.add_argument("--drift-out",
                    help="write-baseline: file for the proposed or completed drift report")
    ap.add_argument("--refresh-on", default="",
                    help="write-baseline: comma-separated workloads whose drift "
                         "may trigger a refresh (default: all). Noisy short "
                         "workloads (e.g. seed_kata, whose between-run variance "
                         "exceeds --drift) are left out so they don't churn the "
                         "baseline — a new workload can still trigger a refresh. "
                         "All ratios are checked before writing any of them.")
    args = ap.parse_args()

    if args.allow_regression and not args.write_baseline:
        ap.error("--allow-regression requires --write-baseline")
    try:
        payload, latest = load_ratios(args.latest)
        base = {}
        if args.baseline:
            _, base = load_ratios(args.baseline)
            require_workloads(base, REQUIRED_WORKLOADS, args.baseline)
        elif args.write_baseline and Path(args.write_baseline).exists():
            # An empty bootstrap is allowed for writing, never for gating.
            _, base = load_ratios(args.write_baseline, allow_empty=True)
        require_workloads(latest, REQUIRED_WORKLOADS | base.keys(), args.latest)
    except (OSError, ValueError, OverflowError) as e:
        message = f"Invalid benchmark data: {e}"
        if args.markdown:
            Path(args.markdown).write_text(f"### Compile-speed gate failed\n\n{message}\n")
        print(message, file=sys.stderr)
        return 1

    if args.ratios_only:
        for w, (k, r, ratio) in latest.items():
            print(f"  {w}: karac {k:.3f}s / rustc {r:.3f}s = {ratio:.2f}x")
        return 0

    if args.write_baseline:
        return refresh_baseline(args, payload, latest, base)

    # Gate mode.
    rows, failures = [], []
    for w, (k, r, ratio) in latest.items():
        if w in base:
            b = base[w][2]
            delta = (ratio - b) / b
            verdict = "PASS" if ratio <= b * (1 + args.threshold) else "FAIL"
            if verdict == "FAIL":
                failures.append(w)
            rows.append((w, k, r, ratio, f"{b:.2f}x", f"{delta:+.1%}", verdict))
        else:
            rows.append((w, k, r, ratio, "—", "—", "no baseline"))

    header = f"| workload | karac | rustc -O | ratio | baseline | Δ ratio | verdict |"
    sep = "|---|---|---|---|---|---|---|"
    lines = [
        f"### Compile-speed gate ({args.threshold:.0%} threshold on karac/rustc ratio)",
        "", header, sep,
    ]
    for w, k, r, ratio, b, d, v in rows:
        lines.append(f"| {w} | {k:.3f}s | {r:.3f}s | {ratio:.2f}x | {b} | {d} | {v} |")
    md = "\n".join(lines) + "\n"

    if args.markdown:
        Path(args.markdown).write_text(md)
    print(md)

    if failures:
        print(f"GATE FAIL: {', '.join(failures)} regressed more than "
              f"{args.threshold:.0%} over baseline", file=sys.stderr)
        return 1
    return 0


def refresh_baseline(args, payload, latest, base):
    trigger = {w.strip() for w in args.refresh_on.split(",") if w.strip()}
    new = [w for w in latest if w not in base]
    drifted = [w for w in latest
               if w in base and (not trigger or w in trigger)
               and abs(latest[w][2] - base[w][2]) / base[w][2] > args.drift]
    if not (new or drifted):
        scope = f" among {', '.join(sorted(trigger))}" if trigger else ""
        print(f"baseline unchanged (drift did not exceed {args.drift:.0%}{scope})")
        return 0

    # Refreshing rewrites all ratios, not just the ones that triggered it.
    # Even a smaller increase in a non-trigger workload would weaken its gate.
    regressed = [w for w in latest if w in base and latest[w][2] > base[w][2]]
    held_for_review = bool(regressed and not args.allow_regression)
    if held_for_review:
        status = f"Baseline unchanged; review required for higher ratios: {', '.join(regressed)}."
    else:
        Path(args.write_baseline).write_text(payload)
        status = "Baseline rewritten"
        if regressed:
            status += f" (explicit override for higher ratios: {', '.join(regressed)})"
        status += "."

    lines = [
        "### Baseline refresh — karac/rustc ratio moves",
        "", status, "", "| workload | baseline | new | Δ ratio | direction |",
        "|---|---|---|---|---|",
    ]
    print(status)
    for w, (_, _, cur) in latest.items():
        if w not in base:
            old, delta, direction = "—", "—", "new"
        else:
            prev = base[w][2]
            if cur == prev:
                continue
            old, delta = f"{prev:.2f}x", f"{(cur - prev) / prev:+.2%}"
            direction = "REGRESSED" if cur > prev else "improved"
        print(f"  {w}: {old} -> {cur:.2f}x ({delta}) {direction}")
        lines.append(f"| {w} | {old} | {cur:.2f}x | {delta} | {direction} |")
    if args.drift_out:
        Path(args.drift_out).write_text("\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
