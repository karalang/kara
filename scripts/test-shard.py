#!/usr/bin/env python3
"""Run shard I of N of the root crate's integration tests.

Targets are assigned by duration-weighted LPT (longest processing time):
sort by estimated cost descending, give each target to the currently
lightest shard. Every shard computes the same assignment from the same
checkout, so each target runs in exactly one shard and new tests are
included automatically (default cost from file size).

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
WEIGHTS = {"typechecker":110,"cli":300,"ownership":150,"parser":80,"mir_build":60,"core_strict_check":60,"effectchecker":180,"resolver":600,"concurrency":200,"http_server":150,"mir_io":450,"doc":300}
LIB_DOC_WEIGHT = 400


def weight(p):
    return WEIGHTS.get(p.stem, 1 + p.stat().st_size / 50000)  # per-target compile base + size


def assign(n):
    targets = sorted(pathlib.Path("tests").glob("*.rs"),
                       key=lambda p: (-weight(p), p.stem))
    loads = [0] * n
    shards = [[] for _ in range(n)]
    # lib/doc is the second-heaviest item; place it before the fillers
    # so LPT balances around it instead of stacking it on a full shard.
    lib_doc_shard = None
    items = [(LIB_DOC_WEIGHT, None)] + [(weight(p), p) for p in targets]
    items.sort(key=lambda it: -it[0])
    for w, p in items:
        i = min(range(n), key=lambda j: loads[j])
        loads[i] += w
        if p is None:
            lib_doc_shard = i
        else:
            shards[i].append(p.stem)
    return shards, loads, lib_doc_shard


def main():
    i, n = int(sys.argv[1]), int(sys.argv[2])
    shards, loads, lib_doc_shard = assign(n)
    mine = sorted(shards[i])
    total = sum(len(s) for s in shards)
    print(f"shard {i}/{n}: {len(mine)} of {total} integration targets, "
          f"estimated load {loads[i]:.1f} (all shards {[round(x,1) for x in loads]}), "
          f"lib/doc on shard {lib_doc_shard}", flush=True)
    if os.environ.get("TEST_SHARD_DRY_RUN"):
        print("\n".join(mine))
        return 0
    rc = 0
    if i == lib_doc_shard:
        rc |= subprocess.run(["cargo", "test", "--workspace", "--lib",
                              "--bins", "--no-fail-fast"]).returncode
        rc |= subprocess.run(["cargo", "test", "--workspace", "--doc",
                              "--no-fail-fast"]).returncode
    args = ["cargo", "test", "--no-fail-fast"]
    for t in mine:
        args += ["--test", t]
    rc |= subprocess.run(args).returncode
    return rc


if __name__ == "__main__":
    sys.exit(main())
