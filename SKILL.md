# Kāra agent guide

Kāra is a systems language for AI-written code: declare intent, the compiler
handles ownership/effects/concurrency and reports decisions as structured
output an agent can read.

## Workflow
1. Write `.kara` code; `fn main() { println("Hello, world!"); }` runs with
   `karac run hello.kara`.
2. `karac check file.kara` typechecks. On errors, run `karac mend file.kara`
   first: it applies machine fixes for common mistakes (Python/Rust spellings,
   iterator surfaces) and reports what it changed.
3. Prefer stdlib methods over hand-rolled loops; check `docs/library/`
   (collections, numeric) before inventing helpers.
4. `while true` without a resolved `break` diverges (type `Never`), like
   bare `loop`. `break value` is only for `loop`/labeled blocks.
5. Eager collection helpers are named `*_eager` (unique, interleave_eager,
   cartesian_product_eager, combinations_eager) and allocate; iterator
   adapters are lazy.

## Pitfalls
- Python names (`Counter`, `hex`, `reduce`, `math`, `itertools`) get tailored
  hints naming the Kāra spelling — follow the hint, don't transliterate.
- Index-based `Vec.remove` is a migration pitfall; prefer drain/splice.
- Effects and ownership are checked: a method bounded `where T: Clone` runs
  `clone` on elements it copies.
