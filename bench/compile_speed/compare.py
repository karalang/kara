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
  --fallback-status             gate: only validated static regression exits 3
  --paired P                    gate: validate same-run rounds after static failure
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
import statistics
import sys
from pathlib import Path


# Keep this in sync with the measured corpus in bench.sh. Checking the
# committed baseline as well prevents existing workloads from disappearing.
PAIRED_RUNS = {"seed_kata": 30, "synthetic": 10}
REQUIRED_WORKLOADS = set(PAIRED_RUNS)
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


def load_paired(path, expected):
    """Read complete, interleaved head/base/rustc rounds from one runner."""
    data = json.loads(Path(path).read_text())
    if not isinstance(data, dict) or not isinstance(data.get("workloads"), dict):
        raise ValueError(f"{path}: expected paired workloads")
    workloads = data["workloads"]
    if set(workloads) != set(expected) or set(workloads) != REQUIRED_WORKLOADS:
        raise ValueError(f"{path}: paired workloads do not match the static gate")
    out = {}
    for w, rounds in sorted(workloads.items()):
        if not isinstance(rounds, list) or len(rounds) != PAIRED_RUNS[w]:
            raise ValueError(f"{path}: {w}: expected {PAIRED_RUNS[w]} complete paired rounds")
        for row in rounds:
            if not isinstance(row, dict) or set(row) != {"base", "head", "rustc"}:
                raise ValueError(f"{path}: {w}: incomplete paired round")
            if any(type(v) not in (int, float) or not math.isfinite(v) or v <= 0
                   for v in row.values()):
                raise ValueError(f"{path}: {w}: paired times must be positive and finite")
        base, head, rustc = (statistics.mean(row[c] for row in rounds)
                             for c in ("base", "head", "rustc"))
        if any(not math.isfinite(v) or v <= 0
               for v in (base / rustc, head / rustc, head / base)):
            raise ValueError(f"{path}: {w}: paired ratios must be positive and finite")
        out[w] = (base, head, rustc)
    return out


def paired_report(args, paired, base, static_failures):
    """A noisy base must also breach the static gate; otherwise fail closed."""
    lines = [
        "", "### Same-run fallback (exact integration base and PR on one runner)",
        "", "| workload | base karac | PR karac | shared rustc -O | base ratio | PR ratio | PR vs base | verdict |",
        "|---|---|---|---|---|---|---|---|",
    ]
    failures = []
    for w, (b, h, r) in paired.items():
        base_ratio, head_ratio = b / r, h / r
        delta = h / b - 1
        limit = base[w][2] * (1 + args.threshold)
        # If the initial static failure cannot be reproduced on the base,
        # or a newly observed static failure is confined to the PR, the
        # base comparison cannot justify overriding the static failure.
        if (w in static_failures or head_ratio > limit) and base_ratio <= limit:
            verdict = "FAIL (base passes static)"
        elif h > b * (1 + args.threshold):
            verdict = "FAIL (PR regression)"
        else:
            verdict = "PASS"
        if verdict != "PASS":
            failures.append(w)
        lines.append(
            f"| {w} | {b:.3f}s | {h:.3f}s | {r:.3f}s | {base_ratio:.2f}x | "
            f"{head_ratio:.2f}x | {delta:+.1%} | {verdict} |")
    lines.extend(["", "Same-run decision: " + ("FAIL" if failures else "PASS") + "."])
    return lines, failures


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
    ap.add_argument("--fallback-status", action="store_true",
                    help="gate: exit 3 only for a validated static regression; invalid data exits 2")
    ap.add_argument("--paired",
                    help="gate: same-run head/base/rustc rounds, only after a valid static failure")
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
    if (args.paired or args.fallback_status) and not args.baseline:
        ap.error("--paired and --fallback-status require --baseline")
    try:
        if not math.isfinite(args.threshold) or args.threshold < 0:
            raise ValueError("threshold must be finite and non-negative")
        payload, latest = load_ratios(args.latest)
        base = {}
        if args.baseline:
            _, base = load_ratios(args.baseline)
            require_workloads(base, REQUIRED_WORKLOADS, args.baseline)
        elif args.write_baseline and Path(args.write_baseline).exists():
            # An empty bootstrap is allowed for writing, never for gating.
            _, base = load_ratios(args.write_baseline, allow_empty=True)
        require_workloads(latest, REQUIRED_WORKLOADS | base.keys(), args.latest)
        paired = None
        if args.paired:
            # The fallback uses the same committed corpus and baseline, with
            # a shared rustc observation in each complete paired round.
            if latest.keys() != base.keys():
                raise ValueError("paired comparison requires the same baselined workloads")
            paired = load_paired(args.paired, latest.keys())
    except (OSError, ValueError, OverflowError, KeyError) as e:
        message = f"Invalid benchmark data: {e}"
        if args.markdown:
            Path(args.markdown).write_text(f"### Compile-speed gate failed\n\n{message}\n")
        print(message, file=sys.stderr)
        return 2 if args.fallback_status else 1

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
    if paired is not None:
        if not failures:
            # A static pass should never request the expensive second leg.
            lines.extend(["", "Invalid benchmark data: paired fallback without a static failure."])
            rc = 2 if args.fallback_status else 1
            md = "\n".join(lines) + "\n"
            if args.markdown:
                Path(args.markdown).write_text(md)
            print(md)
            return rc
        extra, failures = paired_report(args, paired, base, failures)
        lines.extend(extra)
    md = "\n".join(lines) + "\n"

    if args.markdown:
        Path(args.markdown).write_text(md)
    print(md)

    if failures:
        if paired is None:
            print(f"GATE FAIL: {', '.join(failures)} regressed more than "
                  f"{args.threshold:.0%} over baseline", file=sys.stderr)
        else:
            print(f"GATE FAIL: paired comparison did not justify passing {', '.join(failures)}",
                  file=sys.stderr)
        return 3 if args.fallback_status and paired is None else 1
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
