# Lane-diff fuzzer

Generators write a seeded Kāra program; `run.py` runs it on `mir-interp`, `mir-llvm`,
`mir-llvm-asan` and `mir-build` (`KARAC_HASH_SEED=1`) and records each finding as a JSON
line carrying the generator and seed, so `python3 <gen> <seed>` regenerates the program.

| Generator | Covers |
|---|---|
| `gen1.py` | moves, borrows, Vec/Option/enum/struct containers, closures, loops with break, early return, matches; every `R` prints `d<id>` at its drop |
| `gen2.py` | defer/errdefer with `?`, shared handles, Option fields, partial moves, escaping closures, while-let, labeled blocks, Map/SortedMap, guards |
| `gen3.py` | integer and float arithmetic at every width: casts, wrapping/checked/saturating/overflowing, shifts, euclid, ilog, f32 rounding, loop accumulators; values hidden from the optimiser beside literal ones |
| `gen4.py` | iterator pipelines (map, filter, zip, chain, scan, flat_map, step_by, ...) into every sink, ranges up to 100,000 |
| `gen5.py` | traits with default methods, an associated type, generic impls picked by bound, dyn values in Vec/Map/SortedMap with Drop bodies, UTF-8 cut at char boundaries |
| `gen6.py` | auto-par shapes: reductions, disjoint indexed writes, early exits, statement groups, loops that must stay in order, panics inside candidate loops, f64 sums, TaskGroup chunks. Run it with `run6.py`, not `run.py` |
| `gen7.py` | tasks and channels with output that is deterministic however they interleave: fan-in, pipelines with recv in loop+match, an early-dropped receiver, cancellation and try_join, isolating groups that panic, Mutex/Atomic counters, nested groups. Run it with `run7.py`, which repeats `__mir-llvm-run` and a build at KARAC_THREADS 1, 2, 4 and 8 |

```bash
cargo build --release --features llvm        # plus the runtime archives (CLAUDE.md)
python3 scripts/fuzz/run.py 1 500 --gen gen3.py --crash-ok --out /tmp/fz3
python3 scripts/fuzz/triage.py /tmp/fz3/findings.jsonl
```

`run6.py` builds each program three ways (default, `KARAC_AUTO_PAR=0`, and `KARAC_AUTO_PAR_SIZE=0`, which turns the cost gate off) and runs each parallel binary `--reps` times at `KARAC_THREADS` 2, 4 and 8, comparing every run with `__mir-run`. Schedule-sensitive faults show up more often when the batch runs beside other load.

Finding kinds are `refused` (check refuses a generated program, either a generator gap or a false positive), `diff` (stdout, exit code or panic line differ), `asan`, `crash`, `timeout`, and `balance` (a lane did not drop every made `R` exactly once). With `--crash-ok`, a panic that every lane agrees on is not a finding. `triage.py` sets aside diffs that differ only in the sign of a zero (B-2026-12-03-27).

Excluded on purpose: a NaN's sign and payload are not a property of the program (design.md, F32 and F64), so `gen3.py` masks NaN before `to_bits()`. A `Map` is emptied in key order before its scope ends, because its iteration order is per-hash.

The first runs, at e47c04f5fb, covered 1500 seeds each for gen1 and gen2, 7500 for gen3 and 2500 for gen4. The only finding was B-2026-12-03-27. gen6 at 1500 seeds found B-2026-12-03-63, a panic in a parallel reduction that sometimes loses its message. gen7 found B-2026-12-03-64, a finished task's defer torn down at a contended lock.
