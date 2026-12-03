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
| `gen8.py` | patterns: nested enums, guards, `@` with ranges, int/char consts, slices with a rest, or-patterns binding one name, `ref` against owned scrutinees with partial moves; drop balance checks every move |
| `gen9.py` | text against an outside oracle: format specs, int/float Display and parse at the edges, Unicode case and lengths. `--expected` prints what the docs say each line must be (computed in Python); run with `run.py --oracle` |
| `gen10.py` | shared/weak graphs (strong edges acyclic, weak back edges anywhere), handles in Vecs, maps and closures, a shared enum; the ASan lane's LeakSanitizer is the leak oracle |
| `gen11.py` | I/O, with `--oracle`: file write/read/append/seek/`set_len` round-trips, `fs.read_lines` and `BufReader` `lines`/`read_line` over mixed line endings, provoked `IoError` kinds, child processes over pipes (`cat`, `wc -c`, `sh -c 'exit N'`, a dropped stdin, an early wait, a write to an exited child) and a localhost TCP echo between two tasks. Paths are bare relative names, and each lane runs in its own fresh temp dir |
| `gen12.py` | front-end robustness: a corpus program mutated at token boundaries (delete, duplicate, swap or move tokens, truncate, swap identifiers or types, unbalance brackets, non-ASCII, CRLF and lone CR, stray keywords). Its harness is `run12.py`, not `run.py` |
| `gen13.py` | compile-time scaling: `gen13.py <family> <N>` prints one program per construct family (long fn, branchy fn, nesting, many fns, big int and enum matches, method chains, impls, generic fns and depth, closures, a long f-string, const tables, a wide struct) whose size grows with N. Its harness is `run13.py`, which times `karac check` and `karac build --release` at N = 100 to 1600 and prints each family's log-log growth exponent |
| `gen14.py` | packages: an executable and a path-dependency library with nested modules, `pub`, default and `private` items, `as` renames, `pub import` re-exports, wildcard pairs, generic lib items instantiated at app types, a local module hiding a same-named dependency, a `[link]` table on the dependency (zlib's `compressBound`) and a cycle through a `_test.kara` file (exempt). At most one deliberate violation (E0111, E0124, E0221 or E0223, from design.md §4). Its harness is `run14.py` |

```bash
cargo build --release --features llvm        # plus the runtime archives (CLAUDE.md)
python3 scripts/fuzz/run.py 1 500 --gen gen3.py --crash-ok --out /tmp/fz3
python3 scripts/fuzz/triage.py /tmp/fz3/findings.jsonl
```

`run12.py` puts each gen12 mutant through `karac check --output=json`, `karac fix` (check again, fix again), `karac fmt` (fmt again, check the output) and kara-lsp's outline and formatting (the shipped `--profile release-lsp` build), each with a 10 s timeout. Its kinds are `crash`, `timeout`, `span` (a JSON line/column outside the file, a replacement off a char boundary, a hint whose `old` is not the text there), `fix` (not idempotent, or a checking program refused after it), `fmt` (not idempotent, or the check verdict lost), `fmt-literal` (a literal's spelling changed: design.md § karac fmt) and `lsp`. Other token changes are fmt's to make. `minimize.py <file> timeout|crash --tool check|fmt|fix` shrinks a finding by delta debugging over lines, tokens and characters. A seed's mutant depends on `klex.py`, so run12 saves every failing mutant as `m<seed>.kara` in its out dir.

`run14.py` writes each gen14 tree into a fresh temp dir and runs `karac check` in `app/`: an expected refusal must exit nonzero naming its code, a clean tree must check. A clean tree then runs under `karac run --interp`, `karac run` and `karac build` plus the binary, each compared with the stdout gen14 computes, and `karac test` when it has a test file. Kinds: `crash`, `false-refusal`, `missed-refusal`, `wrong-code`, `lane-fail`, `lane-diff`, `test-fail`.

`run6.py` builds each program three ways (default, `KARAC_AUTO_PAR=0`, and `KARAC_AUTO_PAR_SIZE=0`, which turns the cost gate off) and runs each parallel binary `--reps` times at `KARAC_THREADS` 2, 4 and 8, comparing every run with `__mir-run`. Schedule-sensitive faults show up more often when the batch runs beside other load.

`--oracle` adds the kind `oracle`: a lane whose stdout differs from the generator's `--expected` text. Where the oracle and docs/library disagree the docs decide, and the generator follows them (gen9's zero-pad rule is design.md §3 at d6e60c0d7).

Finding kinds are `refused` (check refuses a generated program, either a generator gap or a false positive), `diff` (stdout, exit code or panic line differ), `asan`, `crash`, `timeout`, and `balance` (a lane did not drop every made `R` exactly once). With `--crash-ok`, a panic that every lane agrees on is not a finding. `triage.py` sets aside diffs that differ only in the sign of a zero (B-2026-12-03-27).

Excluded on purpose: a NaN's sign and payload are not a property of the program (design.md, F32 and F64), so `gen3.py` masks NaN before `to_bits()`. A `Map` is emptied in key order before its scope ends, because its iteration order is per-hash.

The first runs, at e47c04f5fb, covered 1500 seeds each for gen1 and gen2, 7500 for gen3 and 2500 for gen4. The only finding was B-2026-12-03-27. gen6 at 1500 seeds found B-2026-12-03-63, a panic in a parallel reduction that sometimes loses its message. gen7 found B-2026-12-03-64, a finished task's defer torn down at a contended lock. Writing gen10 found B-2026-12-03-69; gen8, gen9 and gen10 at 3000 seeds each were clean, and so was gen11 at 3000 seeds once its oracle stopped treating a zero-byte `read_exact` as an error and a zero-byte write past the end as one that leaves a gap. gen12 at 3000 seeds found B-2026-12-03-79 (19 mutants, all shrinking to a three-byte index closed by the wrong bracket, such as `v[)`, which hangs check, fix, fmt and the LSP), B-2026-12-03-80 (fmt re-renders literals) and B-2026-12-03-81 (`karac fix` inserting `unsafe` without end). gen13's first run (at 1d0a47b660) found B-2026-12-03-82 to -89: exponential time in block nesting, a refusal past 683 chained untyped integer statements, a stack overflow on long `+` and method chains, and quadratic or worse growth in f-string holes (LLVM LSR), `.map` chains, lets per function, abort sites per function and deep generic chains. gen14 at 1500 seeds (d96b105690: 1006 clean trees through all three lanes, 494 refusals) was clean once its generator stopped naming functions `f16`.
