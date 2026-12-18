#!/usr/bin/env python3
"""Run shard I of N of the root crate's integration tests.

Every tests/*.rs target is assigned by stable name hash, so new tests are
included automatically and each target runs in exactly one shard.
Shard 0 also runs workspace lib/bin tests (what `cargo test --all`
covers beyond root integration tests)."""
import hashlib, pathlib, subprocess, sys
i, n = int(sys.argv[1]), int(sys.argv[2])
targets = sorted(p.stem for p in pathlib.Path("tests").glob("*.rs"))
mine = [t for t in targets if int(hashlib.md5(t.encode()).hexdigest(), 16) % n == i]
print(f"shard {i}/{n}: {len(mine)} of {len(targets)} integration targets", flush=True)
rc = 0
if i == 0:
    rc |= subprocess.run(["cargo", "test", "--workspace", "--lib", "--bins", "--no-fail-fast"]).returncode
    rc |= subprocess.run(["cargo", "test", "--workspace", "--doc", "--no-fail-fast"]).returncode
args = ["cargo", "test", "--no-fail-fast"]
for t in mine:
    args += ["--test", t]
rc |= subprocess.run(args).returncode
sys.exit(rc)
