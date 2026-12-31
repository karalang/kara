#!/usr/bin/env python3
"""Run shard I of N of the root crate's integration tests.

Targets are assigned by duration-weighted LPT (longest processing time):
sort by estimated cost descending, give each target to the currently
lightest shard. Every shard computes the same assignment from the same
checkout, so each target runs in exactly one shard and new tests are
included automatically (default cost for unmeasured targets).

Why not hash assignment (the previous scheme): measured 2026-12-17 on
run 50228961623, md5 assignment put typechecker + parser + mir_build
all in shard 3, which took 1h19m ubuntu / 1h40m macos / >2h06m windows
while shard 1 took 16m / 25m / 22m. File size alone does not predict
cost either (cli is 1.2MB but cheap; typechecker is 1.9MB and most of
shard 3's time), so known-heavy targets carry explicit weights below,
in rough ubuntu-minutes. The workspace lib/bin + doc tests are
treated as one more weighted item instead of always landing on shard 0
(shard 0 was second-heaviest on ubuntu/macos for that reason).

Set TEST_SHARD_DRY_RUN=1 to print the assignment without running cargo.
"""
import os, pathlib, subprocess, sys

# Estimated cost, ubuntu-minutes x10, from run 50228961623 shard totals:
# typechecker dominates shard 3 (79m ubuntu with parser+mir_build and
# ~380 small targets); lib/doc bundle is most of shard 0's excess over
# shard 1 (41m vs 16m). Revisit when a shard's measured time drifts.
# Measured execution seconds, CI 50483839746 (fb574a5) Ubuntu shards.
# fmt_round_trip alone was 5094s; it is replicated on every shard with
# FMT_CORPUS_SHARD=i/n partitioning its corpus, so its per-shard weight
# is 5094/n (set in assign). Other >20s targets verbatim from that run;
# remaining targets averaged (8115-5764)/1581 ~= 1.5s.
WEIGHTS = {"fmt_round_trip":5094,"docs_conformance":101,"rv32_mend_rows_2026_12_03":90,"litesql_mend_rows_2026_12_02":81,"book_conformance":70,"search_mend_rows_2026_12_03":66,"diagnostics_corpus":65,"http_hardening_2026_11_17":62,"doc_std_2026_12_02":51,"design_pins":40,"doc_std_builtin":23,"cancel_inside_cleanup":21}
LIB_DOC_WEIGHT = 660  # 183s execution + ~477s extra lib/doc compile
REPLICATED = {"fmt_round_trip"}

# Windows-specific execution seconds from two successful full PR runs
# (52577490323, 52600660733). Keep the formatter partition equal; its
# runtime differs by runner/shard but is not portable enough to predict.
# Calibration runs 52577490323, 52600660733 and 52846249420 showed
# 0.48--1.31s marginal compile/link cost per target and 10.6--14.1min for
# lib/doc. Start conservatively with a 0.75s per-target cost and 850s
# lib/doc budget (round up the observed high end). Separate that bundle
# so it does not displace hundreds of cheap integration tests. These are
# assignment weights, not claims about actual runner wall time.
WINDOWS_WEIGHTS = {
    "core_strict_check": 223, "docs_conformance": 113,
    "rv32_mend_rows_2026_12_03": 106, "cli": 102,
    "litesql_mend_rows_2026_12_02": 98, "design_pins": 87,
    "diagnostics_corpus": 81, "book_conformance": 79,
    "search_mend_rows_2026_12_03": 77, "repl_v2": 71,
    "http_hardening_2026_11_17": 62, "repl_conformance": 54,
    "doc_std_2026_12_02": 54, "cancel_inside_cleanup_2026_12_03": 39,
    "package_std_imports": 34, "doc_std_builtin_2026_12_02": 30,
    "py_go_habit_rows": 24, "book_snippets": 21,
    "help_named_fixes_row_74": 21, "mend_rustisms": 18,
    "diagnostics_corpus_tooling": 17, "mend_examples_converge": 16,
    "fix_coverage_source_fixes": 15, "repl_sweep_rows_2026_11_20": 15,
    "kata_1146_binary_search_by_key": 14, "effects_builtin_element_impls": 13,
    "diagnostics_coverage": 13, "example_corpus": 13,
    "check_file_in_package_2026_11_25": 12, "http_client_head_limits": 11,
    "json_depth_2026_12_03": 10,
}
WINDOWS_DEFAULT_EXEC = 1.4
WINDOWS_TARGET_COMPILE = 0.75
WINDOWS_LIB_DOC_WEIGHT = 850


def weight(p, windows=False):
    if windows and p.stem not in REPLICATED:
        return WINDOWS_WEIGHTS.get(p.stem, WINDOWS_DEFAULT_EXEC) + WINDOWS_TARGET_COMPILE
    return WEIGHTS.get(p.stem, 1.5)


def assign(n, windows=None):
    if n <= 0:
        raise ValueError("shard count must be positive")
    if windows is None:
        # Native Windows Python reports win32 on both 32- and 64-bit
        # platforms. Every other platform retains the existing assignment.
        windows = sys.platform == "win32"
    targets = sorted(pathlib.Path("tests").glob("*.rs"),
                       key=lambda p: (-weight(p, windows), p.stem))
    loads = [0] * n
    shards = [[] for _ in range(n)]
    # Include lib/doc before sorting; LPT balances around this expensive
    # bundle instead of stacking it on a full shard.
    lib_doc_shard = None
    lib_weight = WINDOWS_LIB_DOC_WEIGHT if windows else LIB_DOC_WEIGHT
    items = [(lib_weight, None)] + [
        (weight(p, windows), p) for p in targets if p.stem not in REPLICATED
    ]
    for p in targets:
        if p.stem in REPLICATED:
            for shard in shards: shard.append(p.stem)
            loads = [x + weight(p, windows) / n for x in loads]
    items.sort(key=lambda it: -it[0])
    for w, p in items:
        i = min(range(n), key=lambda j: loads[j])
        loads[i] += w
        if p is None:
            lib_doc_shard = i
        else:
            shards[i].append(p.stem)
    return shards, loads, lib_doc_shard


def cargo_command():
    # Keep the CI Build step and every test invocation on the same profile.
    # An unset variable preserves the repository's normal local/scheduled profile.
    level = os.environ.get("KARA_CI_KARAC_OPT_LEVEL")
    if level is None:
        return ["cargo"]
    if level not in ("1", "2"):
        raise ValueError("KARA_CI_KARAC_OPT_LEVEL must be 1 or 2")
    return ["cargo", "--config", f"profile.dev.package.karac.opt-level={level}"]


def main():
    i, n = int(sys.argv[1]), int(sys.argv[2])
    if not 0 <= i < n:
        raise ValueError("shard index must be in range 0..n")
    shards, loads, lib_doc_shard = assign(n)
    mine = sorted(shards[i])
    total = sum(len(s) for s in shards)
    print(f"shard {i}/{n}: {len(mine)} of {total} integration targets, "
          f"estimated load {loads[i]:.1f} (all shards {[round(x,1) for x in loads]}), "
          f"lib/doc on shard {lib_doc_shard}", flush=True)
    if os.environ.get("TEST_SHARD_DRY_RUN"):
        print("\n".join(mine))
        return 0
    cargo = cargo_command()
    rc = 0
    os.environ["FMT_CORPUS_SHARD"] = f"{i}/{n}"
    if i == lib_doc_shard:
        rc |= subprocess.run(cargo + ["test", "--workspace", "--lib",
                              "--bins", "--no-fail-fast"]).returncode
        rc |= subprocess.run(cargo + ["test", "--workspace", "--doc",
                              "--no-fail-fast"]).returncode
    args = cargo + ["test", "--no-fail-fast"]
    for t in mine:
        args += ["--test", t]
    rc |= subprocess.run(args).returncode
    return rc


if __name__ == "__main__":
    sys.exit(main())
