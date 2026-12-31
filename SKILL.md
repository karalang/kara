# Kāra agent guide

Kāra is a systems language for AI-written code: declare intent, the compiler
handles ownership/effects/concurrency and reports decisions as structured
output an agent can read.

## Workflow
1. Write `.kara` code; `fn main() { println("Hello, world!"); }` runs with
   `karac run hello.kara`.
2. `karac check file.kara` typechecks. On errors, run `karac fix file.kara`
   (`--dry-run` previews): it applies machine fixes where available; many
   Python hints are help-only, so don't expect automatic rewrites.
3. Prefer stdlib methods over hand-rolled loops; check `docs/library/`
   (collections, numeric) before inventing helpers.
4. `while true` without a resolved `break` diverges (type `Never`), like
   bare `loop`. `break value` is only for `loop`/labeled blocks.
5. Eager collection helpers allocate (e.g. `unique`, `interleave_eager`,
   `cartesian_product_eager`, `combinations_eager`); iterator adapters are lazy.

## Pitfalls
- Python names (`Counter`, `hex`, `reduce`, `math`, `itertools`) get tailored
  hints naming the Kāra spelling — follow the hint, don't transliterate.
- Index-based `Vec.remove` is a migration pitfall; remove by index with `drain(i..i+1)`; `splice(at, items)` inserts.
- Effects and ownership are checked: a method bounded `where T: Clone` runs
  `clone` on elements it copies.
