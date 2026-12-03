# Changelog

All notable changes to the Kāra language and compiler will be documented in this file.

> **Maintenance note (2026-10-28).** This file is a coarse milestone record.
> 0.8.0 was released on 2026-11-01; 0.8.x releases carry fixes only. Progress is in
> [`docs/roadmap.md`](docs/roadmap.md), the bug ledger
> [`docs/bugs-v2.jsonl`](docs/bugs-v2.jsonl) (rollup in
> [`docs/bugs-v2.md`](docs/bugs-v2.md); the pre-M3 ledger is archived in
> [`docs/legacy/`](docs/legacy/)) and `git log`. The 2026-08-15 entry below
> describes the legacy compiler, deleted at M3 on 2026-10-24: its tree-walk
> interpreter, layout blocks, contracts, GPU and self-hosting claims do not
> describe v1.

---

## 0.8.2 — unreleased

Fixes only. Threads add entries here; 0.8.1 was tagged at 95de259351.

### Programs 0.8.1 accepted that are now refused

- A public function that drops a socket it owns (`TcpStream`, `TlsStream`,
  a listener, a `UdpSocket`) declares `sends(Network)`: closing sends the FIN
  (a TLS stream's `close_notify` first) and waits for no peer. One that calls
  `recv_timeout` declares `receives(Channel)`, and one that calls
  `send_timeout` declares `sends(Channel)`; their clauses named only the
  clock and the wait. A `for` loop over `rx.into_iter()` is charged the
  receive's `receives(Channel) suspends` (B-2026-12-02-227, B-2026-12-03-2).
- A task spawned from inside another `TaskGroup` task takes that task's own
  locals by move (core-semantics §9.5): it captured them by `ref`, so an
  inner task the outer one handed back unjoined read a freed local
  (AddressSanitizer heap-use-after-free). The inner task now owns them
  (B-2026-11-27-46).
- A closure assigned to a binding declared earlier (`f = || ..`) takes the
  places declared after that binding by move, as §9.1 says for a place that
  dies first: writing a `Copy` place it reads, using a `Copy` place it
  writes, or using a moved non-`Copy` place afterwards is refused where
  `karac check` accepted it (the first printed a stale copy; the last stopped
  in the MIR move check with no span). A closure sent through a channel's
  `send` / `try_send` / `send_timeout` escapes (§9.3), so a later use of a
  place it captured is E0500 (B-2026-11-27-47, B-2026-11-27-48).
- `p.read_volatile()` and `p.write_volatile(v)` on a raw pointer carry
  `reads(Hardware)` and `writes(Hardware)`, as the `volatile_read` /
  `volatile_write` intrinsics and `VolatileCell` already did (review
  ruling 2026-11-26): a `pub fn` doing one declares it (`E0400`
  otherwise), and `karac query effects` and the auto-parallel conflict
  model see the device access. They carried no effect (B-2026-11-26-98).
- A method or associated function of an inherent `impl` follows the three
  levels of visibility a free function does (design.md §4 Visibility): a
  default one called from another package, or a `private` one from another
  directory, is `E0111`, as a method call, `Type.m(x)`, `Type.f()` or the
  value `Type.m`. 0.8.1 let any module call any of them, so a library could
  not keep a helper method out of its API. No program in the corpus called
  one across that line (B-2026-11-25-54).
- A named `..rest` over an owned `Array[T, N]` borrows its middle, a
  `ref Array[T, K]` into the array, as design.md § Slice and array
  patterns says the rest binding does ("borrows, never moves"); it was an
  `Array[T, K]` that took the elements. So `rest` can no longer be passed
  to an `own` parameter or outlive the array, and the elements it covers
  now drop with the array, in index order, after the bindings beside them
  (`[ref x, ..rest]` printed `drop 2, drop 3` at the arm's end, before
  `drop 1`). A later use of the array, which then stopped with MIR's
  internal move check, runs when nothing was moved out and is refused at
  `karac check` when an element was (B-2026-11-25-44).
- `#[derive(Serialize, Deserialize)]` refuses a field whose type, or a
  part of it, has no impl in the library: `i128`, `u128` and `Result[T,
  E]`, alone or in a `Vec` or `Option`. `karac check` accepted them and
  every backend stopped at "no method 'serialize'" (B-2026-11-25-49).
  `Array[T, N]` is implemented now (see Added).
- `#[no_effect(allocates(Heap))]` refuses a `.clone()` that copies a heap
  buffer: a `String`, a `Vec` or other collection, a `Box`, or an
  `Option`, `Result`, tuple, array or derived-`Clone` type holding one,
  and `Option[ref T]`'s `.cloned()` of one. Only a `Map`, `Set` or
  `SortedMap` clone was charged, and a clone of a tuple of numbers was
  charged by mistake; it is free now (B-2026-11-25-51).
- Two `par` branches that each sort, clone or dedup a `Vec` of a program
  type, or file or look up its key in a `Map` or `Set`, conflict when that
  type's `cmp`, `clone`, `eq` or `hash` writes a resource: the branch is
  charged the program impls the built-in runs on what it holds, as `karac
  query effects` already showed (B-2026-11-24-44). A function whose
  clause names a keyed resource (`writes(UserDb[i])`, the deferred
  parameterized form) is charged the whole resource, so two branches that
  call it conflict, whatever the keys (B-2026-11-24-45).

- A call to a generic method is charged the instance's impl of each trait its
  signature bounds, whether or not its body is in view. A `for` loop over a
  program iterator, and `count`, `sum`, `collect`, `extend`, `zip`, `rev` or a
  `map` chain driving it, reported none of its `next`'s effects, nor did
  `sum` with a program `Add` or `extend` with a program `IntoIterator`: a
  `pub fn` that looped over an iterator whose `next` writes Stderr owed no
  clause, and `#[no_effect(writes(Stderr))]` on it passed. Each is now
  charged the impl it reaches, through the library's adapters, a program's
  generic adapter and an `impl Iterator` result.
  The library's signatures now bound what their bodies run, so generic code
  must too: collecting or extending into a `SortedSet` or `SortedMap` and
  `SortedMap.get_mut` take `Ord` on the key, and `cloned()` takes `Clone`
  on the item (B-2026-11-23-17).
- An associated function called through a type-parameter bound is charged
  the instance's impl. `fn build[T: Make]() -> T { T.make() }` called at a
  type whose `make` writes Stderr reported no effects, so a `pub fn`
  calling it owed no clause and `#[no_effect(writes(Stderr))]` on it
  passed; the method form through a bound was already charged
  (B-2026-11-23-16).
- A built-in operation is charged the element impls it runs.
  `xs.contains(x)`, `xs == ys`, `xs.sort()`, `it.max()`, a `Map`, `Set` or
  `SortedSet` insert or lookup, `println(x)`, an f-string hole,
  `xs.join(sep)`, `xs.clone()`, `xs.resize(n, v)`, `o.unwrap_or_default()`
  and a derived impl over a field each run the element type's `eq`, `cmp`,
  `hash`, `to_string`, `clone` or `default`, and reported none of its
  effects: a function that called `contains` on a `Vec[Big]` whose `eq`
  writes Stderr passed `#[no_effect(writes(Stderr))]`. Each is now charged
  the impl its documented bound names, for the element type at the call
  (docs/library/collections.md § Element traits). A call through a bound
  on a standard trait (`T: PartialEq`) is charged at the instance too:
  `same(1, 2)` no longer takes the effects of every `eq` in the program
  (B-2026-11-23-15).
- An operator is charged the program impl it runs. `==` / `!=`, a compound
  assignment (`+=`, `-=`, `*=`), unary `-` and `~`, indexing `c[k]` and
  `assert_eq` on a type whose impl has effects reported none of them:
  with an `impl PartialEq` whose `eq` writes Stderr, `a == b` was found to
  write nothing, so `#[no_effect(writes(Stderr))]` on its function passed
  and a `pub fn` whose body is `a == b` owed no clause, while `a.eq(b)`
  and `a + b` were charged. Indexing is charged `index` for a read and
  `index_mut` for a write, and an operator on a value of a type parameter
  is charged at each call that instantiates it, as the method spelling is
  (B-2026-11-23-10).
- When two impls inherit one trait default method, each impl's copy of its
  body is charged its own callees. Every copy was charged the last impl's:
  with `impl Walk for Loud`, whose `step` writes Stderr, written above
  `impl Walk for Quiet`, a function running the default on a `Loud` was
  found to write nothing, so `#[no_effect(writes(Stderr))]` on it passed,
  a `pub fn` calling it owed no clause, and `program_effects` left
  `writes(Stderr)` out. Such a function is now refused, as it always was
  with the two impls in the other order (B-2026-11-23-7).
- A value that is dropped while a collection of references still refers
  to it is refused in four more places: `m[k] = w.clone()` on a
  `Map[K, ref V]`, `m.entry(k).or_insert(w.clone())` and
  `o.replace(w.clone())` on an `Option[ref T]` (E0516: bind the value to a
  variable that outlives the collection), and `refs.extend(words)` or
  `refs.extend([w.clone()])` on a `Vec[ref T]` or `VecDeque[ref T]`, which
  consumes the source its items live in (extend by `words.iter()`). Each
  checked clean and read freed memory (B-2026-11-22-2's remaining forms).
- `o.take()` and `o.replace(v)` on an `Option` are refused while a borrow of
  its value is live (E0516), as any other write to `o` is; they ran, and
  the borrow then read the value that had been taken out.
- `karac check` of a package checks every target it declares, and every
  target `--targets` names, never the host alone: a package with
  `[build] targets = ["wasm_wasi"]` whose main uses `std.net` now fails check
  as it fails build (B-2026-11-22-31).
- `kara.toml`: a `[package].name` that is not an identifier once each `-`
  reads as `_` (`"my app"`, `"fn"`) is an error suggesting one; `authors`
  must be a list of strings; `[build] targets = []` is an error (leave the key
  out to build for the host); an unknown top-level table warns
  (B-2026-11-22-34).
- `pub const` / `private const` in a block is an error saying a block
  constant takes no visibility (B-2026-11-22-33).
- `karac run` of a single file that imports `std.web` is refused with the
  same E0411 target-gate errors `karac check` reports (the native target
  provides no `Display` or `Storage` resource); it used to run on stubs.
  Ruling: run = check (B-2026-11-21-20).
- A `mut ref self` method called on a `let` binding of a return-position
  `impl Trait` value (`let e = evens(); e.next()`) is E0510, as on the
  concrete type and on `dyn Trait`; the fix is `let mut e`, which no longer
  draws `unused_mut` (B-2026-11-20-119).
- A `mut` marker on an argument to a method parameter that is not a
  mutable borrow (`s.poke(mut n)` for `fn poke(self, n: i64)`) is E0219,
  as at a function's parameter, and `karac fix` deletes it
  (B-2026-11-20-124).
- A join of an integer and a float literal (`if c { 1 } else { 2.5 }`) is
  the branch mismatch design.md §8 names; it was accepted and then failed
  on both backends with invalid MIR (B-2026-11-20-110).
- A method of a gated standard trait (`std.log`'s `Backend.emit`) is found
  only where the trait's name is imported, in a lone file as in a package
  (B-2026-11-20-115).
- A second equality on one associated type in a `where` clause
  (`I.Item = i64, I.Item = String`) is refused (B-2026-11-20-118).
- A generic impl that overlaps a standard one
  (`impl[T: Display] Display for Vec[T]`) is refused as the concrete form
  was; it replaced or was ignored beside the library's (B-2026-11-20-125).
- `impl Display for (i64, H)` overlaps the library's tuple `Display` and is
  refused; it was accepted and then ignored (B-2026-11-20-122). An impl over
  type parameters (`impl[A, B] Show for (A, B)`) is refused as not supported
  yet, and an inherent `impl (i64, i64)` as not allowed (B-2026-11-21-30).
- `impl[T] Show for *mut T` is refused as not supported yet, and an inherent
  `impl *mut i64` as not allowed; both were accepted and dead
  (B-2026-11-21-81).
- A use of an `impl Trait` result after what its signature lends it is
  moved or written: `let it = count_logged(xs, log); drop(log);
  it.count()` is E0516, as design.md § `impl Trait` says. The result
  borrowed only what its hidden type held, so a body returning a
  `VecIntoIter` borrowed nothing (B-2026-11-20-121). The value is live
  until its scope ends unless it is consumed, as if its type had a `Drop`
  body (B-2026-11-21-92).

- `cycle` on `take`, `skip`, `enumerate`, `step_by`, `rev`, `zip` or
  `cloned` over a closure adaptor (`v.iter().map(f).take(3).cycle()`),
  with the diagnostic a bare `map(f).cycle()` gets. `karac check`
  accepted it and `run` and `build` then failed with an internal borrow
  error in the iterator's `clone`: the wrapper's `Clone` impl was taken
  without its `I: Clone` bound (iterators.md § cycle, B-2026-11-20-90).
- `fs.copy(p, p)`, and a copy onto the same file through a link, fails with
  `InvalidInput` and leaves the file intact. It emptied the file and returned
  `Ok(0)`, as Rust's `std::fs::copy` does (review-thread ruling 2026-11-20,
  B-2026-11-20-51).
- `BufReader.fill_buf` and `BufReader.consume` on a plain `let` (E0510).
  Both take `mut ref self`, so the reader is `let mut br`, as for any other
  method that writes its receiver; they were accepted on a plain `let`. A
  `VolatileCell.write` likewise now needs, and uses, the `let mut` it was
  told it did not need (B-2026-11-20-32).
- A bare `MutFn` parameter handed to an `own` function parameter (core
  semantics §9.6, E0518). `fn has(v: ref Vec[i64], f: MutFn(i64) -> bool)
  -> bool { v.iter().cloned().any(f) }` was accepted, though `f` is
  borrowed and calling it in the same body is refused: `any` called a
  `MutFn` through a shared borrow. The fix declares the parameter `f: mut
  ref MutFn(..)` (and its callers pass `mut g`), or `own` when the function
  keeps it. A bare, borrowed parameter still takes it (B-2026-11-20-9).
- A `#[serde(...)]` key the derives do not read where it stands is an
  error, with a did-you-mean rename that `karac fix` applies:
  `#[serde(skip_serialising)]` wrote the field it was meant to hide, and
  `#[serde(tagg: "kind")]` left the enum externally tagged, both with a
  clean check. A key that needs a value and has none (`rename`), or a
  flag given one (`skip: true`), is refused too (B-2026-11-20-24).
- `Json.deserialize` refuses `null` for an `f64` or `f32` field, as
  serde_json does, with the field's path (`f: expected a number, found
  null`); it read NaN. NaN and the infinities are still written `null`,
  so they do not round-trip: a field that needs them is `Option[f64]` or
  has its own impl (B-2026-11-20-29).

- `#[derive(Serialize)]` or `#[derive(Deserialize)]` over a type that
  holds a `std.secret.Secret` (a field, or inside an `Option`, a `Vec`,
  a tuple) is refused at the declaration, naming the field: a secret is
  never serialized implicitly (design.md § Secret Type). `karac check`
  accepted it and every backend then failed with "no method 'serialize'
  on type 'Secret'". Write the impl by hand, or derive on a non-secret
  mirror type (B-2026-11-19-63).
- A generic `F`'s function-trait bound decides how it is called and what
  it takes, as a written function type does (core semantics §9.6): a bare
  `f: F` under `F: MutFn(..)` or `F: OnceFn(..)` is a borrow and cannot be
  called (`karac fix` declares it `own F`), nor can an `OnceFn` through
  `mut ref F`; and `F: Fn(..)` refuses a closure that writes a capture.
  These were judged on each instance, so a `MutFn` could be called twice
  through a shared borrow (B-2026-11-19-76).
- A closure that writes a capture is not stored where `Fn` is declared: a
  struct field, a tuple element, a `Vec` or array element, or a generic
  field instantiated at `Fn` (`G[Fn() -> i64]`). Declaring the slot `Fn`
  made the shared call legal (B-2026-11-19-74). A `MutFn` in a tuple
  element or a generic field is called only through unique access, as one
  in a struct field already was (B-2026-11-19-75).
- A local that holds a non-escaping function parameter is held to the
  parameter's rule (core semantics §9.3): an adaptor bound by `let` (`let
  it = v.into_iter().filter(f); it`) or a closure bound by `let` that
  captures it (`let g = |x| f(x); g`) could be returned, stored in a field
  or pushed into a collection, keeping the borrowed `f` past the call;
  each is now E0200 naming the local and `f`, as returning the adaptor or
  closure directly already was (B-2026-11-19-103).

- A call through an escaping function value has the effects its type
  declares (design.md §12): a struct field, a collection element, an
  `escaping` parameter, and a `for` binding over a collection of them is
  charged the clause written on its `Fn(..)` type, nothing for `with ()`,
  and every effect when the type writes no clause. `pub fn go(j: Job) ->
  i64 { (j.run)(3) }` with `run: Fn(i64) -> i64 with writes(OrderDb)`
  checked clean without a `with` clause; it now needs `with
  writes(OrderDb)`, and `#[no_effect]` sees the write. The type is read
  from the source (a field's or parameter's declared type, a `let`'s
  annotation, the element type of one); a clause naming an effect
  variable is still solved per instance (B-2026-11-19-38).
- A public inherent method with no `with` clause is checked against the
  effects it declares, none, as a public function is (design.md §12):
  `impl Job { pub fn go(self) -> i64 { println("x"); self.n } }` checked
  clean, and so did a public `fire` that calls it, which was charged none
  of `go`'s effects. The error's machine fix writes the clause, and
  `karac fix` then declares the public callers too. No corpus program,
  kata or example relied on it (B-2026-11-19-87).
- A function whose named parameter has no default is refused as a value:
  `fn connect(host: String; port: i64)` then `let c = connect;` or
  `ap(connect)` is E0215, naming `port` and the closure to write,
  `|host| connect(host, port: …)` (design.md § Function values). The value
  took `port` by position, so `c("ab", 40)` ran without its label
  (B-2026-11-19-70).
- A function under `#[no_effect(panics)]` that reads or writes a `mut`
  field of a `shared` value is refused when the field carries a borrow
  flag (its type is neither `Copy` nor counted): the access panics
  "already borrowed" when another handle holds the field, so it is a
  `panics` atom (design.md §12). `fn g(i: I, j: I) { for x in i.items {
  j.items.push(x); } }` was accepted and then panicked for `g(a, a)`;
  `program_effects` now lists `panics` for such a program
  (B-2026-11-19-21).
- Inside a generic item, a projection of its own parameter (`I.Item`
  under `I: Iterator`) is a type of its own, as the parameter is: a value
  of it is refused where a concrete type is wanted (`let s: bool = x` with
  `x` from `it.next()`), unless a `where I.Item = T` equality fixes it.
  It unified with any type, so such a body checked and its instance failed
  at run with "invalid MIR". No corpus program, kata or example relied on
  it (B-2026-11-19-43).
- Two attributes of one scope naming the same lint, `#[allow(deprecated)]`
  then `#[deny(deprecated)]`, are `error[E_DUPLICATE_LINT_LEVEL]`, as one
  attribute naming it twice already was; the later one silently won
  (design.md §17 Lint levels, B-2026-11-19-50).
- An inner attribute `#![...]` at the top of a file is checked against the
  attribute registry: `#![frobnicate]` is `E_UNKNOWN_ATTRIBUTE`, and a
  registered attribute other than the lint levels and `rc_budget`
  (`#![derive(Debug)]`) is refused naming the item it belongs on; both were
  accepted and ignored (B-2026-11-19-52).
- A call that gives an unbounded type parameter a type without
  `PartialEq`, `PartialOrd` or `Display`, when the generic body uses
  `==`/`!=`, `<`/`<=`/`>`/`>=` or an f-string interpolation on it, is
  refused at the call, naming the type and the trait, also through a
  generic caller that passes its own parameter on. `fn h[T](x: T) ->
  String { f"{x}" }` called with a struct that has no `Display` printed
  it by shape, and an unbounded `a == b` compared two `Secret[String]`s
  by shape, in variable time (printing one gave `<redacted>`). The body itself gets a
  `deprecated` warning whose machine fix adds the bound; it becomes an
  error at the next minor release (design.md §8, B-2026-11-18-25).
- A const generic parameter's name is Const class, as design.md §3 CN-3
  and CN-7 say: `struct Buf[const Cap: i64]` is refused with `CAP`
  suggested, and the spec's `struct Matrix[T, const ROWS: i64, const COLS:
  i64]`, refused until now, checks. A one-letter `N` checks as before
  (B-2026-11-18-24).
- A type deriving `Serialize` or `Deserialize` whose field's type lacks the
  trait is refused at check, naming the field, its type and the type that
  lacks it: `#[derive(Serialize)] struct U { id: UserId }` with no derive
  on `UserId` (or on a plain struct field) checked clean and then failed
  at run with "no method 'serialize' on type 'UserId'" (design.md §9,
  B-2026-11-18-21).
- An unsuffixed float literal is range-checked against the type its
  context gives it, as a suffixed one already was: `let a: f32 = 1e39;`,
  an `f32` argument `1e39`, `let e: f16 = 70000.0;` and the same literal
  through a variable or a `Vec[f32]` element were infinities with no
  diagnostic, and are now `float literal `1e39` is out of range for 'f32',
  the type its context gives it` (design.md §3, B-2026-11-16-340).
- `karac build --target=wasm32-wasip1` builds the `wasm_wasi` module, which
  is that triple; it was linked as a native triple and failed in `wasm-ld`
  on `crt1.o` and `-lpthread`. Any other wasm triple, `wasm32-wasip1-threads`
  included, is refused naming `--target=wasm_wasi` and saying threaded wasm
  is not in 0.8. `karac build --help` marks `wasm_browser` Not in 0.8, as
  `build` and `check` refuse it (B-2026-11-16-313, B-2026-11-16-314).
- Each `R` of `#[test(requires: [R])]` must be a program-rooted resource
  (core-semantics §14.13), and the error is `E_TEST_REQUIRES` at `R` in the
  test file. A provider-rooted `R` failed with E0419 at `<generated>` inside
  the test harness, and an undeclared one silently skipped the case as
  `unsatisfied_requires`. `#[test(...)]` on a plain `fn` is
  `E_TEST_ATTR_INVALID_TARGET`; it passed and did nothing. The harness's own
  `#[with_provider]` binding no longer draws `unused_mut` (B-2026-11-16-284,
  B-2026-11-17-15).
- A package that imports a dependency of one of its dependencies without
  declaring it (`app` depends on `mid`, `mid` on `lib`, and `app` writes
  `import lib.f;`) is refused, E0112, naming the manifest to add it to; a
  dependency's own imports are held to its own manifest (B-2026-11-17-38).
- A constant shift amount that is negative or at least the type's width
  (`let y: i8 = 1 << 8;`, `let y = 1 << 64;`, `a << 8` over `a: i8`) is a
  compile error, as constant overflow is; it evaluated to 0 on every
  backend, where the same shift by a variable traps (B-2026-11-16-323).
- A module file or directory under `src/` whose name is not snake_case
  (`src/Db.kara`, `src/Net/`) is refused, as design.md CN-2 says; the error
  names the path to rename it to (`src/db.kara`), keeping a platform or
  test suffix (B-2026-11-16-258).
- A `layout` block is refused under its own code, `E_DEFERRED_LAYOUT_BLOCK`:
  layout blocks are deferred (deferred.md § Layout), and no backend read one,
  so a program with one ran exactly as it does without it. Remove the block.
  The `layout_unassigned_fields` and `repr_c_layout_ignored` lints, and the
  layout checks behind W0150, W0151 and E0151, went with it
  (B-2026-11-16-257).
- `#[noblock]` / `@noblock` is an unknown attribute (E_UNKNOWN_ATTRIBUTE).
  An `extern` function's effects are now exactly its `with` clause: the
  ABI's `blocks` (and `panics` for `C-unwind`) is no longer added to an
  explicit clause, so a foreign function that does not block leaves
  `blocks` out, and one that does lists it (B-2026-11-16-261).
- A return-position `impl Iterator[Item = u8]` (or any inline associated-type
  binding) is no longer met by a witness of another integer width: an `i64`
  iterator let callers read `u8`s (B-2026-11-16-329).
- A type parameter that appears in no parameter type, not in the return
  type and in no other parameter's bound (`fn who[T: Named]() -> String`)
  is refused at the declaration: no call can decide it, since a call takes
  no type arguments (B-2026-11-16-333).
- A float literal past its type's range is an error: `1e400` was `inf`, and
  `1e39f32` an `f32` infinity (design.md §3; B-2026-11-16-339). Write
  `f64.INFINITY`. An unsuffixed literal that only its context makes `f32`
  is not checked yet (B-2026-11-16-340).
- A format spec's width or precision over 65535 (Rust's limit) is a
  compile error at the hole; `{n:4294967296}` compiled and the program
  ended with "out of memory" (B-2026-11-17-1).
- A view that reached an escaping closure or a `dyn` value by a route the
  borrow check did not follow is refused (E0509, or E0516 where the value
  keeps the borrow): a closure capturing a view parameter stored in a struct
  field, an enum payload, a nested struct or a collection, a closure stored
  through `Vec[..]` / `vec![..]` or a builder's `escaping` parameter, and a
  view-holding value cast to `dyn`, which owns its value and keeps no
  borrow. Each read freed memory at run time (core semantics §5.7, §9.3;
  B-2026-11-17-23, -24, -25). A let-bound closure later placed in
  `Vec[..]`, `vec![..]` or `[f; n]`, or passed to an `escaping` parameter,
  now captures by move, as one placed in `[f]` did.
- A blanket impl over its own parameter (`impl[T: Display] Tr for T`)
  beside an impl for a type that meets its bounds (`impl Tr for i64`) is an
  overlap, E0240; the concrete impl used to win silently, which is the
  specialization design.md rules out (B-2026-11-17-17).
- A method's `where` clause on its impl's parameter (`fn show(self) where
  T: Display`) is checked at each call (B-2026-11-17-18).
- An or-pattern whose alternatives bind one name at two types or in two
  modes (`Ok(x) | Err(x)` on `Result[i64, String]`, `L(ref d) | R(d)`) is
  refused; it passed check and failed in MIR (B-2026-11-17-29).
- Between the packages of one build, the orphan, blanket-impl and
  inherent-impl rules of design.md § Coherence are enforced, E0246: a
  library may not implement another package's trait for a type it does not
  own, write a blanket impl of a trait it does not define, or add inherent
  methods to another package's type (the application neither)
  (B-2026-11-17-36).
- A `pub fn` bounded on a package-private trait is E0221, as any other
  private item in a public signature (B-2026-11-17-39).
- A `Drop` body may suspend (sleep, wait on a channel, take a lock), as
  design.md § Drop says: dropping such a value is a suspending call in the
  task that destroys it, other tasks run while it waits, and in a
  cancelled task's teardown it runs to completion. Every lane failed on
  it ('call of unknown function', 'no body named'; B-2026-11-17-35). Inside
  a `shared` value, a map, a set, a deque, a library cell, a `dyn` or a
  function value it is not lowered yet and stops with a message
  (B-2026-11-17-101).
- A view stored in the value a `Mutex` holds, through its lock
  (`m.lock().value.push(r)`, `*g.value = Some(ref x)`), is refused (E0509)
  as a store into a `shared` field is, a generic instance's included
  (`Holder[ref i64].put`); it was accepted, and later reads saw whatever
  the dead places held (B-2026-11-17-132).
- A `Drop` body that suspends is now waited for behind a `shared` value's
  last handle (a `weak` handle that outlives it then reads as gone), a
  `dyn` value, a `Map`, `Set`, `SortedMap`, `SortedSet` or `VecDeque`
  entry, and a `Mutex`, with the spec's order: a map entry's key before
  its value, a deque front to back. These stopped with 'a `Drop` body that
  suspends was reached from a drop that cannot wait' (B-2026-11-17-101).
  A function value's environment, a `OnceCell` / `OnceLock` / `LazyLock`
  and a channel's queue still stop with it (B-2026-11-17-127).
- A closure a function returns holding a view of its argument, passed on
  to an `escaping` parameter that stores it in a struct, a `shared` value
  or a `dyn`, is refused (E0509) as a closure written at the call is; it
  was called after what it viewed was freed (B-2026-11-17-92). A function
  whose returned closures capture no view (`op(name) -> Fn(..)` choosing
  among closures) is unaffected.
- Features docs/deferred.md holds are refused at their declaration, each
  under its own code in the JSON `code` field (`karac explain` reaches it):
  an `effect group` (`E_DEFERRED_EFFECT_GROUP`, B-2026-11-16-256), a trait
  alias (`E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET`, once, not again at each use),
  and a type alias `impl Trait` (`E_TAIT_NOT_IMPLEMENTED_YET`), which ran
  with nothing checking that its functions return one type. A `try` block
  keeps its refusal under `E_TRY_BLOCK_NOT_IMPLEMENTED_YET`; these all
  shipped as `E0200` before (B-2026-11-16-298).
- A derive argument other than `snake_case` on an enum's `Display`
  (`#[derive(Display(all_fields))]`, `Display(bogus)`, `Eq(x)`, or
  `Display(snake_case)` on a struct) is refused; it was accepted and did
  nothing. A derived struct `Display` renders every field already
  (B-2026-11-16-262).
- `[package].version` must be a semver version (`MAJOR.MINOR.PATCH`, such
  as `"0.1.0"`), as design.md § 4 says; any string was accepted
  (B-2026-11-16-220).
- `KARAC_OPT_LEVEL` outside 0 to 3 is an error naming the value; `s`, `z`
  and anything else silently built at `-O2` (B-2026-11-16-218).
- `karac run` of a package whose `[build] targets` leave out `native` is
  refused with a message naming the targets, since it cannot run on this
  host (B-2026-11-16-219).
- A method call that only a dependency's unimported trait answers is an
  error that names the import (design.md § Method resolution): with
  `import kdep.util.W;` alone, `W { v: 1 }.show()` resolved through
  `kdep`'s trait `Show` and printed 8. With two dependency traits providing
  the method, importing one of them now picks it rather than reporting the
  call ambiguous (B-2026-11-16-180).
- `Some(w)`, `Ok(w)` or `Err(w)` whose integer payload narrows or changes
  sign into the slot is an error, as `let x: i64 = w` is: `Some(w)` with
  `w: u64` passed for an `Option[i64]` printed -1 for `u64.MAX`
  (B-2026-11-15-155). Write `as`. A widening payload stays implicit, and a
  constant that fits (`Some(0 - 1)` into `Option[i32]`) is range-checked as
  a literal is. The book's ch08 `find` returns `Option[i64]`, the index
  type.
- A method in `impl Tr for X` that the trait `Tr` does not declare is an
  error (design.md §9 "An impl holds only the trait's items",
  B-2026-11-15-98). A misspelled override (`fn descibe`) used to be
  accepted, leaving the trait's default running, and an extra method was
  callable. The help names the closest trait method when one is near, and
  otherwise says to move the method to an inherent `impl X`.
- A `?`, a `return`, or a `break` or `continue` whose loop encloses the
  block is an error in a `defer` or `errdefer` block, one diagnostic for the
  four: `a defer/errdefer block cannot leave its scope early (`?`, `return`,
  `break`, `continue`)` (design.md §10 Rules, B-2026-11-14-19). `karac check` and
  `build` died of a stack overflow on every one but `errdefer { return .. }`,
  which passed check and failed in the compiler's MIR stage. A loop or
  labeled block written inside the block still exits itself.
- `+` with a radix type in an f-string hole (`{n:+x}`, `{n:+08b}`) is an
  error at the hole: x/X/o/b print a bit pattern, which has no sign
  (design.md §3 Format specifiers, B-2026-11-14-41). `+` with `d` or no
  type is unchanged.

- A `test "..." { }` block in a package file that is not a `_test.kara`
  file is an error, `E_TEST_OUTSIDE_TEST_FILE`, naming the companion file
  to move it to: `karac test` runs only the blocks in `_test.kara` files,
  so it never ran (design.md §14 Testing, B-2026-11-13-76). A lone file
  outside a package is unchanged.

- `assert`'s condition must be a `bool`, and `assert_eq` / `assert_ne`
  operands are checked as `a == b` is: `assert(1)` and
  `assert_eq(1, "a".to_string())` passed check and then failed in the
  compiler's MIR stage (B-2026-11-13-36). Any count of arguments other than
  the operands and an optional message is an error.

- A `MutFn` stored in a struct field or a collection is called only through
  a unique access, as a local one is (core semantics §9.6). `(self.f)()`
  in a method with a bare `self`, `(h.f)()` on a bare parameter, and
  `(h.f)()` / `(fs[0])()` on a plain `let` were accepted, and the closure's
  state changed through each shared path. They now need `mut ref self`,
  `h: mut ref Holder` or `let mut`, which `karac fix` writes; such a call
  also counts as a use of the `let mut`, which drew `unused_mut`
  (B-2026-11-13-3).
- A method with a `self` or `mut ref self` receiver returns a borrow of
  `self` only (core semantics §5.4), whatever the result's type. Only
  `ref T` and `Slice[T]` arguments were held to it, so
  `fn pick(self, other: Str) -> Str { other }` was accepted, and so were
  `Option[ref T]`, `Option[Str]`, `Result[Str, E]`, tuple, `Vec[Str]` and
  view-struct arguments returned or wrapped (`Some(o)`, `(o, 1)`). A caller
  that kept the result past the argument read freed memory. They are now
  refused at the return; make the method an associated function, whose
  result borrows its view parameters (B-2026-11-13-31).
- `SortedMap.floor` and `ceiling` return `Option[(ref K, ref V)]`, the entry
  itself as docs/library/collections.md gives it and as `first` and `last`
  already did, not a copy typed `Option[(K, V)]`. A binding of the key is a
  `ref` into the map, so the map cannot be written while it is live: kata
  455's `let Some((size, _)) = cookies.ceiling(want)` followed by
  `cookies[size] -= 1` now takes the key out as `let size = *size;`. A
  helper declared over `Option[(K, V)]` takes `Option[(ref K, ref V)]`
  (B-2026-11-13-25).
- A `u128` literal past `i128::MAX` in another integer context is out of
  range: `let z: i128 = 170141183460469231731687303715884105728u128` was
  accepted and held `i128::MIN`, and `-340282366920938463463374607431768211455u128`
  was accepted and held `1`. The first is now "out of range for 'i128'", the
  second "cannot initialize unsigned type 'u128'" (B-2026-11-13-28).
- A registry dependency with no configured proxy is refused with error
  `E_REGISTRY_DEP_UNSUPPORTED` by `karac check`, `run`, `build` and `test`
  (B-2026-11-13-41). `build` and `test` warned and went on without it, so
  its first import was "unknown module"; `check` and `run` said nothing.
  `check` and `run` now also fetch a git dependency as `build` does
  (`E_GIT_FETCH_FAILED` when they cannot), the bare package `karac check`
  reports a cycle among path dependencies as `E_DEPENDENCY_CYCLE` rather than
  E0112 at the import, and every command warns of an unknown `[package]`
  key.
- A `shared` value held by a plain `let` cannot be lent as `mut`: a `mut`
  marker on the bare binding lends the binding itself, and a callee's
  `*t = n` replaced the object the `let` named. `advance(mut tail)` with
  `let tail = T { v: 1 }` was accepted; it now needs `let mut tail`, and
  `karac fix` adds the `mut` (design.md § Call-site `mut` markers,
  B-2026-11-10-22). A marker on a field or element of the value
  (`bump(mut t.v)`) still writes through the handle and needs none.
- A method that writes its receiver needs `let mut` on it for every library
  type, not only those the ownership pass's own table listed:
  `w.push_back(1)` on `let w: VecDeque[i64]` and `r.read_line(s)` on a plain
  `let r` reader were accepted. The fix is `let mut` (B-2026-11-09-101).
- `BufReader.new(x)` / `BufWriter.new(x)` (and `with_capacity`) over
  anything but a `File`, a child's pipe, a `TcpStream` or a `TlsStream` is
  refused with E0297. A `BufReader` over a `TcpStream` passed check, then
  failed under `karac run` ("of a closed file") and was freed as a file by a
  compiled build (B-2026-11-10-14). A generic wrapper
  (`fn wrap[R](r: own R) { BufReader.new(r) }`) is judged at each call that
  instantiates it, and the call that makes it buffer a non-source is refused
  there (B-2026-11-10-28).
- A program's impl of a library trait for a library type that the library
  already implements is refused as an overlap, naming the library's impl
  (design.md § Coherence: the application is exempt from the orphan rule,
  not the overlap rule). `impl Clone for String { .. }` was accepted and
  replaced the library's `clone` (B-2026-11-09-31).
- A float handed to an integer slot through a borrow is refused as it is by
  value: `Vec[u8].contains(d)` or `VecDeque[u8].contains(d)` with `let d =
  1.5`, and a `ref u8` or `mut ref u8` parameter given a float. The
  interpreter stopped on comparing an integer with a float and the binary
  printed `false` (B-2026-11-09-19).
- A generic body that puts its parameter in an `Atomic` is judged at each
  call that instantiates it: `wrap(1i8)` over `fn wrap[T](x: own T) ->
  Atomic[T]` is refused with E0272, as `Atomic[i8]` written directly is
  (B-2026-11-07-35).
- An `i64` or `u32` into an `isize`, and a `u64` into a `usize`, need `as`
  at a binding, an argument or a return (design.md § Mixed-width operands):
  `isize` and `usize` may be 32 bits, so they widen as 64-bit types but take
  only what fits in 32. `let m: isize = k` with `k: i64` was accepted
  (B-2026-11-08-48).
- A socket, the HTTP client or a server reached from `main` is refused when
  compiling for `wasm_wasi` (design.md § Resources each target provides):
  WASI preview 1 has no socket `connect` or `bind`, so `Network` is not
  provided there. `karac check --target=wasm_wasi` passed such a program and
  `karac build` then failed in `wasm-ld` on internal runtime symbols; the
  refusal now names the call chain (B-2026-11-08-37).
- `collect()` into a `Result[C, E]` refuses items whose error type is not
  `E`: `Err(5)` items into a `Result[Vec[i64], String]` were accepted
  (iterators.md § collect, B-2026-11-08-23).
- A tuple or an array held in a collection keeps its numbers' types, as a
  number held there does: a `Vec[(i64, i64)]` handed to a
  `Vec[(i64, u64)]` parameter was accepted, and the interpreter printed `-9`
  where the compiled binary printed `18446744073709551607`. A map whose key
  was an open literal let `Map[?, i64]` pass for a `Map[i64, u64]` the same
  way (B-2026-11-08-89).
- The deferred `std.cli` parser's `Parser`, `Arg`, `Args`, `CliError`,
  `Subcommand` and `SubcommandResult` are reached through `import std.cli`
  (deferred.md § std.cli), as `std.regex` and `std.json` are: `karac check`
  refuses a bare use, with the import as its fix, and `karac build` and
  `run` are unchanged. A program's own `enum CliError` or `struct Parser`
  no longer draws a `prelude_shadow` warning on every command
  (B-2026-11-08-29).
- A bare `collect()` kept by a `ref` or `mut ref` binding
  (`let q: ref Vec[i64] = it.collect();`) is refused as a reference to a
  temporary that outlives its statement (core-semantics §5.5), as
  `let q: ref Vec[i64] = make();` already was. It was accepted and the
  interpreter then stopped on `deref of non-reference` (B-2026-11-08-43).

### Deprecated (errors at the next minor release)

- `concat()` on a list of integer or float literals whose type is still
  inferred (`let v = [1, 2, 3]; v.concat()`) now gets the `deprecated`
  warning and its `join("")` fix, as an annotated `Vec[i64]` did
  (B-2026-12-02-233).
- `#[derive(Clone)]`, `#[derive(Debug)]` or `#[derive(Display)]` on a type
  with a field that lacks the trait: 0.8.x cloned or rendered the field by
  its shape; it is now a `deprecated` warning naming the field. A `Secret`
  field still renders as `<redacted>` (B-2026-11-16-330;
  tracker B-2026-11-16-335).
- A prefix collection literal (`Vec[a, b]`, `Set[a, b]`, `Map[k: v]`,
  `Array[v; n]`, `VecDeque[a]`, `SortedMap[k: v]`) warns `deprecated`:
  design.md § Collection literals has no prefix form, though the book
  taught it. `karac fix` writes the literal (`[a, b]`, `[k: v]`, `[v; n]`),
  `Vec.filled(n, v)`, `Set.from([..])` or `SortedMap.from([..])` where no
  expected type picks the collection, and `X.new()` for an empty one; an
  `Array[a, b]` or `VecDeque[a]` with nothing expecting that type keeps
  the warning without a fix. `#[allow(deprecated)]` on the enclosing item
  silences it. The next minor release refuses the prefix form
  (B-2026-11-16-255, tracker B-2026-11-17-112).
- An argument at a method's `mut ref` parameter takes the call-site `mut`
  marker, as a free function's already does (design.md § Call-site `mut`
  markers): `r.fill(s)` with `fn fill(ref self, buf: mut ref String)` warns
  `deprecated` and `karac fix` writes `r.fill(mut s)`. A `mut ref` or
  `mut Slice` forwarded from a parameter or binding needs no marker, and
  `#[allow(deprecated)]` on the enclosing item silences it. The corpus and
  the katas were migrated with `karac fix`, outputs unchanged. The next
  minor release refuses the unmarked form (B-2026-11-09-100).
- `concat()` on a `Vec` or `Slice` whose elements are neither sequences
  nor text, which joined their `Display` forms, warns `deprecated`;
  `karac fix` writes `join("")`, which prints the same. `#[allow(deprecated)]`
  on the enclosing item silences it. The next minor release refuses it
  (design.md § Vec; B-2026-11-11-51, tracker B-2026-11-11-81).

### Added

- `env.temp_dir() -> String with reads(Env)`, the directory for temporary
  files (`TMPDIR` when set and not empty, else `/tmp` on Unix and
  `wasm_wasi` and `GetTempPath` on Windows), and `process.id() -> i64`,
  with no effect; on `wasm_wasi` `process.id()` panics, as WASI has no
  process ids (time-random-env.md § Env, io.md § Processes,
  B-2026-11-27-100).
- `SortedMap.range_from(from)` and `SortedSet.range_from(from)` walk the
  entries from `from` to the end, for a key type no open range can name:
  Rust's `m.range(prefix.to_string()..)` over `String` keys, which `karac
  fix` now writes as `range_from` (B-2026-11-27-95). `IoError` implements
  `PartialEq`, so `e == IoError.NotFound` compiles (B-2026-11-27-94).
- `inspect` walks from the back and has a `len` over a source that does,
  and `a.chain(b)` walks from the back when both halves do, as in Rust:
  `v.iter().inspect(f).rev()`, `.inspect(f).len()` and `a.chain(b).rev()`
  were refused (B-2026-12-02-12).
- `Array[T, N]` implements `Serialize` and `Deserialize`: it is a JSON
  array of its `N` elements, nested arrays nest, and reading wants exactly
  `N`, refusing any other length with both named (`expected an array of 3
  elements, found 2`). A derived struct with an array field round-trips
  (docs/library/json.md, B-2026-11-26-69). `Array.from_fn(N, f)` builds
  an array whose length is a `const` parameter, which it refused.

- Every streaming hasher in `std.crypto` (`Sha256`, `Sha384`, `Sha512`,
  `HmacSha256`, `HmacSha384`, `HmacSha512`, `Sha1`) implements `Clone`:
  an independent copy of the running state, so a shared prefix is hashed
  once and branched from (docs/library/crypto.md). An HMAC's clone copies
  its keyed state. Same bytes on the interpreter and compiled programs;
  conformance/crypto/hashers_cloned_mid_stream checks each against Python's
  hashlib and hmac, ASan included.
- A `par` nested in a `par` branch can use the fields of an outer local
  the branch captured (core-semantics §11.1, §9.1): each nested branch
  reads, writes or lends the field path it names, at any depth, tuples
  included. A write beside a sibling's read of the same field is the
  §11.2 conflict E0418, at either level, naming the field (`t.k`, not
  `env.0`). Each stopped with the internal E0516 "the capture of `t` is
  not lowered yet" (B-2026-11-26-11).
- `String.to_ascii_lowercase()` and `to_ascii_uppercase()`, with Rust's
  meaning: ASCII letters change case and every other byte is kept
  (B-2026-11-26-63).

- A list literal in a `Slice` slot of a tuple, array or struct literal
  passed as an argument (`attrs([("objectClass", ["top", "domain"])])` for
  a `Slice[(Str, Slice[Str])]`) is lent for the call, as one passed straight
  to a `Slice` parameter is. It was refused with "expected '(Str,
  Slice[Str])', found '(String, Vec[String])'" (B-2026-11-26-62).

- `karac fix` rewrites more Rust: `F.Eq(..)` to `F.Eq { .. }`
  (B-2026-11-26-60), `.map_err(|_| e)` on an `Option` to `.ok_or_else(|| e)`
  where it suggested a `map_or` that does not fit (B-2026-11-26-64),
  `assert_eq!(a, b, "got {}", x)` to `assert_eq(a, b, f"got {x}")`
  (B-2026-11-26-65), and an enum variant constructor named as a value
  (`.map(Some)`, `.map(Tag.Name)`) to the closure `|a0| Some(a0)`
  (B-2026-11-26-66).

- `karac fix` writes more Rust shared-state code as Kāra: `mut self` on a
  method that hands `self` back becomes `own self`, where it was always
  `mut ref self` (B-2026-11-27-40); `Arc<T>` in a struct field becomes
  `ref T`, a borrow a task takes from its group's scope, unless the file
  fills the field with `Arc::new(..)` (B-2026-11-27-41); and a `u64` left at
  `set_read_timeout(Some(ms))` once `Duration::from_millis(ms)` is mended
  away gets `as i64` (B-2026-11-27-42).

- `karac fix` makes a group for a Rust `thread::spawn` anywhere in a
  function, not only in a statement of its body: a spawn in a loop
  (`handles.push(thread::spawn(..))` in an accept loop) gets
  `let group = TaskGroup.new();` before the loop, so the group outlives it,
  and later spawns in the same body share that group rather than each
  opening one (B-2026-11-27-60).

- `..mut ref rest` over a `mut ref Array[T, N]` binds `rest` as a
  `mut ref Array[T, K]` into the array itself (design.md § Slice and array
  patterns): writes through it, element by element, through `iter_mut`,
  `sort` or a whole `*rest = [..]`, land in the caller's array, and the
  elements the pattern binds beside it stay usable alongside it. MIR has a
  sub-array place (`_1[1..4]`) that borrowck treats as disjoint from the
  elements outside it. It was refused as "not lowered yet"; a copied
  element in the same pattern (`let [h, ..mut ref r] = a`) also no longer
  counts as moving `a` (B-2026-11-25-26).

- `RequestBuilder.body_bytes(b: Vec[u8])` and `Request.with_bytes(b: Vec[u8])`
  send a request body that is bytes, as they are, with `Content-Length` their
  count; `body`/`with_body` take text as before, and `karac fix` turns a
  `.body(v)` of a `Vec[u8]` into `.body_bytes(v)` (B-2026-11-25-80).

- `String`/`Str` have Rust's `eq_ignore_ascii_case(other: Str) -> bool`, as
  `char` and `u8` did (B-2026-11-25-81).

- A built-in type's own method in the UFCS form, `i64.abs(-3)`,
  `i64.pow(2, 10)`, `Vec.len(v)`, `char.is_alphabetic(c)`, `Map.contains_key(m, k)`,
  is the receiver call, as a user type's is (design.md § Method calls); a
  bare literal receiver takes the named type, so `i32.wrapping_add(2147483647, 1)`
  wraps at 32 bits. Named as a value, the integer, float, ASCII, string
  and container methods (`i64.pow`, `u64.count_ones`, `String.contains`,
  `Vec.len`, `Set.contains`, `Vec.first`) are function values, also when
  passed straight to a `Fn` parameter (`run(i64.abs, -5)`); one with no
  function value yet is refused with the closure to write, not as a missing
  constant (B-2026-11-25-40).

- More of a built-in type's methods are function values: the checked,
  overflowing, wrapping and saturating integer families
  (`i64.checked_add`, `u8.overflowing_mul`), the bit, logarithm and byte
  methods, the float functions, `Vec.windows` / `Vec.chunks`,
  `SortedSet.range` / `SortedMap.range` and their `range_inclusive`, the
  container reads and the building methods (`Vec.push` is
  `Fn(mut ref Vec[T], own T)`). The wrapper each stands for is generated
  from the method's family for the methods a program names that way
  (B-2026-11-26-17).

- A trait name in a UFCS call reaches the methods of its supertraits, as a
  bound does: `Ord.partial_cmp(a, b)` calls `PartialOrd`'s. A method no trait
  of the family declares is refused by name at the call (`Ord.max(a, b)`
  points at the free `max`), where it used to fail later as code not yet
  lowered (B-2026-11-26-4).

- An `as` cast to a number type no longer settles an unsuffixed literal
  binding early: `let mid = 5; let x = mid as f64; mid` in a `-> i32` body
  makes `mid` an `i32`, as a later argument or return would, where it used to
  be refused as a narrowing `i64` (B-2026-11-26-1).

- The interpreter wraps integer `Vector[T, N]` lane arithmetic at the lane
  width, as compiled code and the spec do (`Vector[u8, 4].splat(200)` added
  to itself is 144), where it stopped on an internal unchecked-overflow
  error (B-2026-11-26-73).

- An integer literal left open past an `as` cast is accepted as a tensor
  index, and `lossless_cast` on an operator's operand cast of one
  (`val * (base as i128)` over `let base = 10`) fires again: both
  regressed with B-2026-11-26-1 (B-2026-11-27-1).

- In the interpreter, a `Vector[T, N]` lane divided by zero (`/` or `%`)
  panics `div_by_zero`, as scalar division does, where it stopped on an
  internal error (B-2026-11-26-87, the interpreter's side).

- A `for` over a list literal leaves its numbers open for the loop's uses
  to fix, as a `let` of the list does: `for (rider, start, end) in [(10, 3,
  8), (5, 10, 16)] { b.check_in(rider, .., start) }` with `i32` parameters
  checks, where each literal took `i64` first and was refused
  (B-2026-11-26-2).

- `karac explain <file>.<fn>` on a function in a recursive group, or one
  that calls itself, adds a `Fixpoint:` section: the group, then the
  chain `φ0 = ∅`, `φ1`, … up to `φ*`, each step with the atoms it added
  and the callee or operation that added them (design.md §12 Recursion
  and fixpoints). `--format=json` carries it as `"fixpoint"`, `null` for a
  function in no cycle (B-2026-11-24-46).
- `Vec.set_len(n)`, an `unsafe fn`: the length becomes `n` and the
  elements past it are forgotten, not dropped, for code that has read them
  out through a raw pointer (docs/library/collections.md). Only shrinking
  is defined; the interpreter refuses a larger `n`.
- A program's trait impl for a tuple may be generic over its parts:
  `impl[A: Show, B: Show] Show for (A, B)` applies to every pair whose
  parts meet the bounds, nested pairs included, through a method call,
  `Trait.m(x)`, a bound, a default method, an associated function and a
  `dyn` coercion, on every backend (design.md § Coherence). It was refused
  as not supported. A parameter written twice stands for one type, impls
  for different arities coexist, and two impls whose targets unify are
  refused as overlapping, naming the tuples (B-2026-11-24-26).
- An HTTP `Response` may declare `body: Vec[u8]`. A server sends it as it is,
  with `Content-Length` its byte count and `content-type:
  application/octet-stream` when the handler sets none, and `Client.get`,
  `post` and `RequestBuilder.send` fill it with the body's bytes as they
  came. A bencoded tracker reply, a protobuf or CBOR API or a file server
  could not send a 20-byte hash or a 0xFF before; a body of any other type
  is refused at the handler, naming the two allowed (B-2026-11-23-60).
- `unused_variable` (W0324), a lint for a `let`, `for`, `match`-arm, `if let`
  or `while let` binding that nothing names again: `let x = 5;` never read,
  or the index of `for (i, step) in steps.iter().enumerate()`. Such a binding
  checked clean with no way to ask about it. It is off by default, as the
  style lints are; `-W unused_variable`, `#[warn(unused_variable)]` or a
  `[lints]` entry turns it on. `karac fix` writes `_name`, which keeps the
  binding, so its value is dropped where it was before. A binding that is
  only assigned, a parameter, an or-pattern's name, a shorthand field and a
  name that already starts with `_` are not reported (B-2026-11-20-146).
- `kara.toml` reads `[package].public_effects = "declared" | "inferred"`
  (design.md § Inference and declarations); the key was documented and
  drew an unknown-key notice, and every package was checked as `declared`.
  Under `inferred` a public function owes no `with` clause, a caller is
  charged what the function performs, `karac build` prints each public
  function's inferred set before the `Effects:` line and `Built:`
  (`public_function_effects` in JSON), and `#[no_effect]`, trait method clauses and any clause that is
  written are checked as before. Each package of a program is held to its
  own setting and the standard library to `declared`; a package that
  imports a dependency on `inferred` gets the new
  `inferred_dependency_effects` warning at its first import of it
  (B-2026-11-24-10).

- A program's trait impl for a concrete tuple type (`impl Show for (i64,
  i64)`) answers method calls, default methods, `Show.show(p)`, `T: Show`
  bounds and `dyn Show`, with its receiver mode and effects checked; it was
  accepted and then never found (B-2026-11-21-30).

- A program's trait impl for a raw pointer to a concrete type (`impl Show for
  *mut i64`, and `*const i64` apart) answers the same surfaces; it was
  accepted and then never callable. A pointer's own methods (`read`,
  `is_null`, ..) now work through a borrow of the pointer: a `ref *mut T`
  parameter, or `self` in such an impl (B-2026-11-21-81).

- `Mutex[T].try_lock()`: the guard when no task holds the mutex, `None`
  when one does, without waiting, as Rust's `Mutex::try_lock`, Go's
  `TryLock` and Java's `tryLock` do. A task holding one lock can try a
  second and back off (the dining philosophers' deadlock-free form). It
  adds no effect; `lock` still adds `blocks` (B-2026-11-19-30).
- `eprint`, the prelude's `print` for standard error, beside `eprintln`
  (B-2026-11-20-53).
- `Json` implements `Serialize` and `Deserialize`, as serde_json's
  `Value` does: a derived type can hold an untyped part (`data: Json`),
  `Json.deserialize` reads any value as a `Json`, and a `Json` is a log
  field. An object's repeated key is written once, at its first place with
  its last value, as `stringify` writes it (B-2026-11-20-28).
- `SortedMap.lower(k)` and `SortedMap.higher(k)`, the entries with the
  largest key below `k` and the smallest above it, beside `floor` and
  `ceiling` (B-2026-11-19-82). `Slice.starts_with(prefix)` and
  `Slice.ends_with(suffix)` compare elements, so a `Vec[u32]` OID is under
  a subtree when `oid.starts_with(base)` (B-2026-11-19-84).
- `TimedOut` (`std.time.timeout`) and `TaskFailed` (task groups) implement
  `Display` and `Error`, so `timeout(d, f)?`, `try_join()?` and an isolating
  group's `join()?` convert into `AnyError`. `TimedOut` prints `timed out`,
  and `TaskFailed` `task panicked at <location>: <message>` or
  `task cancelled` (B-2026-11-19-60).
- A parameter takes any irrefutable pattern, in functions and closures alike
  (design.md § Destructuring parameters): `Req { ref h, body }: own Req` and
  `h: ref hh`, a fixed-array pattern `[a, b, c]: Array[i64, 3]`,
  `name @ (a, b)`, and a distinct type's `Id(n): Id` check and run, where
  they were parse errors or refused as refutable. A pattern that can fail
  for its declared type (`E.A(x): E`, `Some(x)`, `[a, b]: Vec[i64]`) is
  refused once, naming its constructor (B-2026-11-18-27).
- An `Option` iterates as zero or one item, as Rust's does: `opt.iter()`
  views the value, `opt.into_iter()` moves it out, and `Option[T]` is
  `IntoIterator`, so `root.into_iter().collect()`,
  `flat_map(|o| o.into_iter())` and `v.extend(Some(x))` work. An `Option` is
  still not an `Iterator`: `.flatten()` over `Option` items stays refused with
  its `filter_map` fix (B-2026-11-18-11, B-2026-11-16-40).
- A trait's default method can carry its own `where Self: Bound`: the body
  is checked under it, a type that implements the trait without meeting it
  lacks only that method, and a call on one is refused naming the bound.
  `Iterator.cycle` is now that default method (`where Self: Clone`) rather
  than a copy on each library iterator, so a program's own `Clone`
  iterator cycles too (B-2026-11-17-97).
- `..mut ref rest` in a slice pattern binds a `mut Slice[T]` over a `Vec`
  or a `Slice` reached through a mutable place, so writes through `rest` land
  in the vector; against a `let` without `mut` it is refused as any
  `mut ref` binding is (B-2026-11-17-30).
- `Atomic[i64].new(0)` and `Mutex[T].new(x)`, the qualified constructors,
  work as `Vec[i64].new()` does, with the pin checked; they had "no method
  'new'" (B-2026-11-17-120).
- `x.hash(mut h)` written in a program works for `F64`, `F32`, `()`,
  `i128`, `u128` and tuples, feeding the bytes a table feeds (the float's
  bits, nothing, 16 bytes, each part), so a hand-written `impl Hash` can
  delegate to a float field; `Hasher` gains `write_i128` and `write_u128`
  (B-2026-11-17-65).
- `SipHash13BuildHasher {}.build()` and `FxBuildHasher {}.build()` make a
  `SipHash13Hasher` / `FxHasher` whose digest is the table's, and both meet a
  `B: BuildHasher` bound; a projection such as `B.Hasher` meets the bounds
  its trait declares on it (`type Hasher: Hasher`) (B-2026-11-17-66).
- `Duration` is `Display`, in Go's format (`250ms`, `1.5s`, `1m30s`,
  `2h0m0s`, `-3µs`, `0s`) (B-2026-11-17-67).
- `let p: P = Make.name()` calls `P`'s impl of the trait `Make`, taking
  `Self` from the expected type through the return type (`Self`,
  `Option[Self]`), even where `P` has an inherent `name` (B-2026-11-16-331).
- Every standard-library error type implements `Debug`, so `dbg(e)` takes a
  `DeserializeError`, `JsonError`, `ParseError`, `RegexError` and the rest
  under `karac check` as the backends already did (B-2026-11-16-334).
- `concat()` flattens a sequence of `Slice`s or arrays as it does one of
  `Vec`s: Rust's `parts.concat()` over a `Slice[Slice[u8]]` gives the
  `Vec[u8]` of every part's bytes, where it took the deprecated `Display`
  join and its fix to `join("")` did not check (B-2026-11-16-172), and
  `Vec[Array[u8, 2]]` flattens too (B-2026-11-16-173).

- A function taking a `frozen` handle may `match` on an `Option` field of
  it, `mut` or not: `match n.next { Some(m) => walk(m), None => 0 }` walks
  a frozen linked list as `for k in n.kids` walks a tree, and `m` is a
  frozen alias that counts nothing, so two `par` branches may walk one
  list. It was refused as "cannot be projected through `.next` yet"
  (design.md § Frozen handles, B-2026-11-15-93).

- `rotate_left` and `rotate_right` are `Slice` methods, so a part of a
  `Vec` turns in place, Rust's `s[k..=r].rotate_left(1)`, as do an array
  and a `mut Slice[T]` parameter; they were `Vec` methods only
  (library/collections.md, B-2026-11-15-35).

- `Request.bytes()`: a server's request body exactly as it was sent, as a
  `Vec[u8]`, for a binary upload, a protobuf or CBOR body, or a webhook
  signature check over the raw body; `body()` replaces each invalid UTF-8
  sequence (docs/library/io.md § HTTP server, B-2026-11-15-25).

- Every integer has `trailing_ones()` and `leading_ones()`, as Rust's, the
  ones counted within the receiver's width and returned as `i64` as the
  other bit counts are (library/core-types.md "Bit counts"; kata 2154).

- The iterator `chars()` returns has `as_str()`, the text it has not yet
  read, as Rust's `Chars::as_str` (library/strings.md; kata 2129).

- A struct or enum takes `const` parameters (design.md § Const generic
  parameters; B-2026-11-13-80): `struct Buf[const N: i64] { a: Array[i64, N] }`,
  written `Buf[3]`, `Buf[2 + 1]` or `Buf[SIZE]`, one type per value, served
  by `impl[const N: i64] Buf[N]`, where `N` is a value. Every argument on a
  user type was refused as "not yet supported in this slice".
- A function's result borrows what a view parameter views (core-semantics.md
  §5.4; B-2026-11-13-79): with `struct Cursor { src: Str, pos: i64 }`,
  `fn parse_until(c: mut ref Cursor, stop: char) -> Str` returns a view of
  the text `c.src` views, so two results can be live while `c` advances, a
  method on `Cursor` likewise. The second call was E0516. Returning a view of
  a field the parameter owns (a `String`) is now E0509 at the return; a
  `ref` written in the result keeps the borrow of the parameter.
- `TcpStream.read_to_end` and `TlsStream.read_to_end` append everything up
  to the end of the stream and return the count (docs/library/io.md;
  B-2026-11-13-73). A connection that carries one payload and closes, such as
  an FTP data connection, needed a hand-written `read` loop.
- A workspace root may be virtual: a `kara.toml` with `[workspace]` and
  `[workspace.dependencies]` and no `[package]` (design.md § Workspaces;
  B-2026-11-13-50). `karac build`, `check` and `test` at it run in each of
  `[workspace].members`, and a member's `workspace = true` dependencies come
  from it. A `path` in `[workspace.dependencies]` is relative to the root
  that declares it; it was joined to the member's directory, so a root's
  `path = "util"` was not found from `core/`.
- `div_euclid` and `rem_euclid` on every integer width and on `f32` /
  `f64`, as Rust's (design.md § Division, remainder and shifts). They
  existed only on `i64`; library/core-types.md now lists them, and
  `abs_diff` (B-2026-11-13-5).
- `assert(cond, msg)`, `assert_eq(a, b, msg)` and `assert_ne(a, b, msg)`
  take an optional `String` or `Str` message, evaluated only when the
  assertion fails; it replaces the `assertion failed: ...` line, and the
  operand lines follow (design.md §14 Assertions, B-2026-11-13-36).

- `String.normalize(form)` and `std.regex` build for `--target=wasm_wasi`. They
  passed `karac check --targets=wasm_wasi` and then failed in wasm-ld on an
  undefined `karac_unicode_normalize_mir` / `karac_regex_mir`. A wasm link now
  takes the opt-in wasm archive the object's symbols name
  (`libkarac_runtime_wasm_unicode.a`, `libkarac_runtime_wasm_regex.a`, and the
  `_threads_` pair), as a native link takes the native ones, and a missing one
  fails with its build recipe (B-2026-11-13-1).
- A script inside a package but outside its `src/` (`app/scripts/s.kara`)
  gets the package's dependencies under `karac run`, `check` and `build`,
  wherever it is run from (design.md § 4, Finding the package;
  B-2026-11-13-30). It was refused with "this file belongs to no package".
  The package's own `src/` modules are not part of the script's program.
- `Duration` has units below a millisecond: `Duration.us(n)` and
  `Duration.ns(n)` build one, and `as_us()`, `as_ns()` and `as_secs()`
  read one (library/time-random-env.md; B-2026-11-11-33). `sleep` of
  part of a millisecond now pauses that long; it used to round down to
  no pause. `karac fix` rewrites Rust's `from_micros`,
  `from_nanos`, `as_millis`, `as_micros` and `as_nanos` to them.
- `Duration` adds, subtracts and scales: `a + b`, `a - b`, `d * n`, `d / n`
  and their compound assignments (library/time-random-env.md;
  B-2026-11-11-72).
- `concat()` on a `Vec[Vec[T]]` or `Slice[Vec[T]]` flattens it, as Rust's
  does: the `Vec[T]` of every element's items in order, so
  `[a, b].concat()` builds one buffer from two (design.md § Vec,
  library/collections.md; B-2026-11-11-51). It was refused, since a `Vec`
  has no `Display` to join. A sequence of `String` or `Str` still gives one
  `String`.
- `String.from_utf8_lossy(bytes)` decodes bytes that may not be UTF-8,
  replacing each invalid sequence with U+FFFD, as Rust's does
  (library/strings.md; B-2026-11-11-24). Bytes read off a socket or a
  file now decode without a `Result` to unwrap.
- `std.cmp.Reverse[T]` orders a value the other way round
  (library/core-types.md § Reverse): `import std.cmp.Reverse;`, then
  `Reverse { value: score }` on one part of a heap's item or a sort key
  orders that part descending and the rest ascending, as
  `(Reverse { value: p.score }, p.name.clone())`. It is a struct with one
  field, `value`, and implements `Ord` by `T`'s order reversed, and `Eq`,
  `Hash`, `Clone`, `Copy`, `Debug` and `Display` when `T` does
  (B-2026-11-10-41).
- `read_exact(mut buf)` on `TcpStream`, `TlsStream`, `File`, `ChildStdout`,
  `ChildStderr` and `BufReader` reads until `buf` is full, as Rust's does:
  the usual way to read a binary protocol's fixed-size header
  (`conn.read_exact(mut head)?`). An early end is `UnexpectedEof`, which
  `NetError` gains for it (B-2026-11-10-44). A program that matches every
  `NetError` variant needs the new arm. A `BufReader`'s takes the bytes
  it holds first (B-2026-11-11-63).
- `impl From[NetError] for IoError`: a function that uses `?` on file and
  socket operations alike can return `IoError` alone, as Rust's
  `io::Result` does; it was refused "cannot convert error 'NetError' to
  'IoError'" (B-2026-11-11-25). Same-named variants keep their name, and
  the rest become `Other` with the error's display.
- `Iterator.eq(other)` compares two iterators item by item, as Rust's
  does: `digits.iter().eq(digits.iter().rev())`. Both must yield one item
  type. It was refused with "`VecIter` does not implement `PartialEq`"
  (B-2026-11-10-26). A trait default whose bound ties another iterator's
  item to `Self.Item` (`J: Iterator[Item = Self.Item]`) now checks in
  every impl it is copied into, a program's own traits included. Before,
  `Self.Item` was left unresolved there and `==` between the items was
  refused.
- `Result.unwrap_or_default()` gives the value, or `T`'s default on `Err`,
  as `Option.unwrap_or_default` does on `None`:
  `String.from_utf8(bytes).unwrap_or_default()` (B-2026-11-10-46).
- `Option.as_deref()` views an `Option[String]` as an `Option[Str]` and an
  `Option[Vec[T]]` as an `Option[Slice[T]]`, without moving or allocating
  (library/core-types.md): `req.header("X-Token").as_deref() == Some(TOKEN)`.
  The view borrows the option, so it cannot outlive it (B-2026-11-11-3).
- `BufReader` and `BufWriter` wrap a `TlsStream` and a socket a `Network`
  provider opened, on `karac run` and compiled builds alike: a buffered read
  over TLS waits inside its task, the handshake included, and a TLS failure
  is an `IoError`; over a provider's socket the buffer calls the fake's
  `read_stream` / `write_stream`, where the interpreter refused at the
  constructor and a compiled build exited 101 (B-2026-11-10-28).
- `BufReader` and `BufWriter` wrap a `TcpStream` (io.md § Buffered I/O):
  `BufReader.new(conn).lines()` reads a connection line by line, a read
  waits inside its task as the connection's own does, the calls have the
  connection's effects, and dropping the buffer closes the connection
  (B-2026-11-10-14).
- `drop(x)` in the prelude, an ordinary `fn drop[T](x: own T) {}`: `x`
  moves in and drops at the call, so a `BufWriter` flushes and a file
  closes there. A program's own `fn drop` still wins (B-2026-11-09-72).
- An `HttpError` for a status of 400 or more keeps the response:
  `status()`, `header(name)` (names compared without case) and `body()`,
  so a client can branch on a 409 or read a `Retry-After`. All three are
  `None` for a failure with no response, and for an `HttpError` a program
  or a fake provider builds. The message is unchanged
  (`<url>: status code <n>`) (B-2026-11-09-44).
- `File.write_all`, as `TcpStream`, `BufWriter` and `ChildStdin` have it:
  every byte of the buffer, by `write` until none is left
  (B-2026-11-09-70).
- `Json` implements `Clone`, so a field of a parsed body can be copied out
  of a borrowed tree (B-2026-11-09-48).
- `JsonError`, `SendError`, `RecvTimeoutError`, `SendTimeoutError`, and
  `PoolError[E]` when `E: Display`, implement `Display` and `Error`, as
  design.md §10 says every standard-library error type does, so `?`
  converts them into `AnyError`; `Json.parse(t)?` in a function returning
  `Result[_, AnyError]` was refused (B-2026-11-09-30).

- **Completion and rename in the editor.** `kara-lsp` answers
  `textDocument/completion`: after `.`, the fields and the methods taking
  `self` of the receiver's type, the library's and the builtin types'
  included (an iterator's `map` and `filter` before the file names them);
  after `std.`, the library's modules and their items; elsewhere, the
  locals and parameters in scope and the file's items. `textDocument/rename`
  renames a name at its declaration and every use in the file.

- **Signature help and inlay hints in the editor.** Inside a call's
  parentheses `kara-lsp` shows the callee's declaration with the parameter
  under the cursor, and says for each parameter what its mode means for the
  argument: borrowed (the default, core-semantics §4.1), `own` (it moves in)
  or `mut ref` (marked `mut` at the call). A builtin type's method with no
  Kāra declaration (`Vec.push`, `String.push_str`) is shown as the library
  reference states it, and enum variants and `println` are covered too:
  1,710 of 1,896 calls sampled across the corpus apps get a signature.
  Inlay hints show the inferred type of a `let` written without one and the
  inferred effects of a private function without a `with` clause; both
  come from the check the last edit already ran. In VS Code,
  `kara.inlayHints.types` is on and `kara.inlayHints.effects` off by
  default: the corpus apps carry 37 effect hints per thousand lines, most
  of them `panics` or `allocates(Heap)`.

- **The editor re-checks only what an edit touched.** On a keystroke inside
  a function body, `kara-lsp` checks that body with the rest of the file's
  bodies emptied (the ones it calls kept, or stood in for by a body with
  the same inferred effects), and keeps the previous diagnostics
  everywhere else. A change to a signature, a declaration, what a body
  names, or a private function's inferred effects checks the whole file,
  as does every open and save. Completion checks only the body under the
  cursor. On `mini_markdown` (14,776 lines) an edit's diagnostics take
  0.1 to 0.2 s rather than 1.7 s, and a completion 0.13 s rather than
  1.5 s; a sweep that edits each of the 472 corpus apps at three points
  finds the incremental answer identical to a full check every time.
  `KARAC_LSP_INCREMENTAL=0` turns both off (B-2026-11-09-33).

- **`Slice.split(pred)`** (and so on `Vec` and arrays): the runs between
  the elements `pred` accepts, which are dropped, with Rust's empty runs
  (`[1, 0, 2, 3, 0].split(|x| x == 0)` is `[[1], [2, 3], []]`), so Rust's
  `line.split(|&ch| ch == '#')` carries over through `karac fix`
  (docs/library/collections.md § Slice; B-2026-11-08-47).

- **A block may declare a constant.** `const MOD: i64 = 1_000_000_007;` as
  the first line of a function body, the way a Rust solution writes it, was
  a parse error advising `r#const`. Its scope is the rest of the block; it
  shadows like a `let`; its initializer names constants only, and naming a
  local is refused with that reason (design.md § Constants,
  B-2026-11-08-60).

### Changed

- karac builds against LLVM 23 (23.1.x; inkwell 0.11, llvm-sys 231), which
  fixes the loop miscompile behind B-2026-12-02-262 and B-2026-12-03-29
  (llvm-project #181171). Building karac with `--features llvm` needs LLVM
  23: `scripts/setup-llvm23.sh` in a container, apt.llvm.org's
  `llvm-23-dev` (`scripts/ci-install-llvm23.sh`), or Homebrew's
  `llvm@23`. The release binaries carry LLVM statically, so nothing
  changes for a user of a release.
- The waits core semantics §11.8 says suspend now carry `suspends`
  instead of `blocks`: a channel `send` and `recv`, `recv_timeout` and
  `send_timeout`, `TaskHandle.join`, `Mutex.lock`, the socket, TLS and
  WebSocket waits (`accept`, `connect`, `read`, `write`, UDP `send` and
  `recv`, a buffered reader or writer over a socket) and the HTTP client's
  requests. A `pub fn` that waits on one may now declare `suspends` alone,
  the promise that it never holds its worker while it waits; it was refused
  E0400 "performs blocks". A declared `blocks` still admits them, so no
  existing declaration has to change, but the fix E0400 suggests for an
  undeclared one now says `suspends`. `sleep`, `std.time.timeout` and
  `TaskGroup.spawn` (whose wait for a slot under `limit` frees only when a
  sibling task finishes) carry `suspends` too, and binding a listener,
  `shutdown_write` and a UDP `connect`, which wait on no peer, carry
  neither verb. File I/O and process waits keep `blocks`
  (B-2026-11-27-10, B-2026-11-27-72).

- A function's effects are listed in the order of their text
  (`allocates(Heap)`, `panics`, `writes(Stderr)`, `writes(Stdout)`) in
  `program_effects`, `public_function_effects` and the list an E0400
  message gives, and the effect checker's diagnostics come in source order.
  Both followed the checker's internal tables, so an unrelated compiler
  change could reorder them for a program it did not touch
  (B-2026-11-23-9).
- `std.path.parent` ends in no `.` component: `parent("a/./b")` is `"a"`
  and `parent("../x/./y")` is `"../x"`, where they were `"a/."` and
  `"../x/."` (review-thread ruling 2026-11-20, B-2026-11-20-52).
- A diagnostic record's `code` is now its most specific code. When the
  message opens with a symbolic code (`error[E_CHAR_AS_NARROW_INT]: ...`),
  that code is `code`, the tag leaves the message, and the kind's numeric
  code moves to a new `parent_code` field, present only when the two
  differ. The `symbol` field that carried the tag is gone. A tool that
  keys on `code` sees new values for these diagnostics; match `code` or
  `parent_code` to accept either (design.md § 17, B-2026-11-16-303).
- A plain `karac build` targets `x86-64-v2` on x86_64 (Linux and macOS),
  `generic` `+v8a,+outline-atomics` on aarch64 Linux and `apple-m1` on
  aarch64 macOS, as design.md § CPU baseline's table says. 0.8.1 defaulted
  to `x86-64-v3` (AVX2) and `+v8.4a`, so a default binary died with SIGILL
  on a pre-Haswell or AVX-less x86 host and on Graviton 2 or a Raspberry
  Pi 4. Name the higher level with `--target-cpu=x86-64-v3`,
  `KARAC_TARGET_CPU`, or `cpu-baseline = "v3"` in `[profile.release]`; the
  bench harnesses now do (B-2026-11-16-201).
- `BufReader.lines()` ends at its first error: it yields the `Err`
  once and then stops, where it returned the same `Err` for ever from a
  stream that keeps failing, so a `for` that only reported the error never
  ended. This departs from Rust on purpose; the reader itself still reads
  (B-2026-11-16-209).
- The HTTP client's 3xx answers and timeout follow docs/library/io.md §
  HTTP client on both backends. A 3xx it does not follow (a 300, a 304, a
  redirect with no `Location`) is an `Err` that keeps the response, where
  it was an `Ok` (B-2026-11-15-134). A sixth redirect is not followed: the
  `Err` keeps that 3xx response and says `<asked-for url>: too many
  redirects`, where it had no response and named the last `Location`
  (B-2026-11-15-135). A `timeout` below 1 ms makes `send` an `Err`,
  `<url>: timeout must be at least 1 ms`, without connecting, where
  `timeout(0)` or a negative one meant no limit (B-2026-11-15-136).
- Both backends send `User-Agent: kara/<version>` unless the request sets
  its own, and `Accept: */*` unless it sets one, and neither asks for or
  decodes compression (docs/library/io.md § HTTP client, B-2026-11-14-49).
  `karac run` sent `ureq`'s `User-Agent`, `Accept-Encoding: gzip` and
  gunzipped the body; a built program sent neither header. A
  `Content-Encoding` the server sends anyway now reaches `bytes()` as sent
  on both.

- With a width and no align, an f-string hole holding anything but a
  number (`String`, `Str`, `char`, `bool`, a user type's `Display`) is
  left-aligned, as in Rust and Python: `f"[{s:6}]"` with `s = "hi"` prints
  `[hi    ]`, where it printed `[    hi]`. Numbers stay right-aligned, and
  an explicit `<`, `>` or `^` is unchanged (design.md §3 Format specifiers,
  B-2026-11-14-42). No kata or app in the corpus changes output.

- `s.push_str(x.repeat(n))` and `s += x.repeat(n)`, with `x` a literal or
  an owned `String` other than `s`, append the copies to `s` in place,
  where they built a `String` of the repeat and freed it once appended
  (B-2026-11-12-15). Kata 1138's bench runs in 0.22 s where it took
  0.83 s; Rust's, which builds the repeat, takes 0.60 s.
- An open literal is fixed by its uses whatever order they come in. A
  comparison beside a type that widens into the default (`i < n` with
  `n: i32`) fixes nothing and no longer settles the literal at `i64` where it
  stands, so `let i = 0; if i < n { take_i32(i) }` is accepted as
  `take_i32(i); if i < n {..}` was (B-2026-11-14-1). A value stored into an
  element of an open fill joins its literal, so `let mut t = Vec.filled(3, 0);
  t[1] = 4; let r: i32 = t[1];` is accepted as the other order was, and a
  stored `i32` fixes the fill as `x = nums[0]` fixes a binding, so
  `dist[i] = time[i] * 2` makes `Vec.filled(n, 0)` a `Vec[i32]` with no
  suffix (B-2026-11-12-12). A literal no use fixes still ends at `i64`.
- `for i in (a..b).step_by(k)` over `i64` (and `..=`) is a counting loop,
  where it called the library's `IterStepBy.next` per item, through a
  `first` flag, `advance_by` and two `Option`s (B-2026-11-12-17). Kata
  1144's bench runs in 0.47 s where it took 0.58 s, beside 0.45 s for the
  same loop written with `while` and 0.46 s for Rust's.
- `partition_point` is the halving binary search Rust's is: `base` moves
  to `mid` or stays through a select marked unpredictable, which stays a
  `cmov` on x86, where it branched on every step and mispredicted half of
  them on a random target (B-2026-11-13-34). Kata 1150 runs in 0.35 s
  where it took 0.73 s; Rust's takes 0.37 s.
- `==` and `!=` on two `Vec`s or slices of integers, `bool` or `char`
  compare lengths and then the bytes in one `memcmp`, as `Str` equality
  does; they compared one element per step (B-2026-11-13-33). Kata 1147's
  arm over `text.bytes()` runs in 0.60 s where it took 1.19 s.
- `==` and `!=` between a `Slice[T]`, a `Vec[T]` and an `Array[T, N]`
  compare elements in either order, as Rust's do (design.md § Slices,
  Comparison; B-2026-11-13-17). `a == s` and `v == a` were refused (the
  first with an `.as_slice()` fix) while `s == a` was accepted, and an
  `Array` against a `Slice` of another length is `false`. An ordering
  comparison (`v < s`) still takes `.as_slice()`.
- An unsuffixed integer literal past `i128::MAX` takes `u128` from its
  context, as any unsuffixed literal takes its type:
  `let h: u128 = 170141183460469231731687303715884105728;`, a `u128`
  argument, element or operand, and `let a = <it>; let b: u128 = a;` are
  accepted, where the parser refused them all ("add the `u128` suffix").
  Anywhere else it is out of range for the type it gets, `i64` by default
  (B-2026-11-13-28).
- An attributed block-like statement ends without `;`, as it does without
  the attribute: `#[allow(unused_mut)] { let mut x = 1; println(x); }` and
  `#[allow(x)] if c { .. }` were parse errors (B-2026-11-13-27).
- `set_read_timeout` on a socket a `Network` fake opened returns `Ok(())`
  and changes nothing, since a fake's read never waits; it was
  `Err(Unsupported)`, so a client that sets a timeout could not be tested
  against a fake as it ships. Below 1 ms it is still `InvalidInput`, and
  once the override has ended a compiled program's call is
  `ProviderUnavailable` as the interpreter's was (B-2026-11-09-73).
- **`is_ok()` and `is_err()` on an `Option` are deprecated.** They are
  `Result` methods that an `Option` accepted as `is_some()` and
  `is_none()`; `karac check` now warns (`deprecated`), `karac fix`
  rewrites them, and they become an error at the next minor release, as
  `vec!` and `mut` on a plain field do (docs/library/core-types.md;
  B-2026-11-09-21).

- `Json.deserialize(text: Str)` takes a view, so a line of `text.lines()`
  or a slice reads without `.to_string()`; a `String` still passes
  (B-2026-11-08-79).
- **Fill, align and width pad any value.** `{x:>8}` and `{x:+}` on a float,
  `{flag:>6}` on a `bool` and `{c:^3}` on a `char` were refused ("a float
  format spec needs a precision", "format specifiers apply to int, float,
  and string values only"). A float without `.precision` now pads its
  `Display` text (`{nan:>5}` is `  NaN`, an `f32` its own shortest digits);
  `+` and `0` stay numbers-only, `type` integers-only and `.precision`
  floats-only, each still an error at the hole (design.md §3 Format
  specifiers; B-2026-11-08-74).

- **`Map`, `SortedMap`, `Set` and `SortedSet` compare with `==`.** Two
  maps are equal when they hold the same keys with equal values, two sets
  when they hold the same elements, whatever the insertion or iteration
  order; a struct holding one can derive `PartialEq` (and `Eq`)
  (docs/library/collections.md § Common traits; B-2026-11-08-82). They
  were refused, with a hint to derive `PartialEq` on the library type; a
  refusal on a library or built-in type no longer suggests a derive.
- **`contains` and `binary_search` on a sequence of `String` or `Vec[T]`
  take the element's view.** `["inc", "dec"].contains(cmd)` with `cmd: Str`,
  `names.contains(s)` on a `Vec[String]` and `rows.contains(w[1..3])` on a
  `Vec[Vec[i64]]` check and allocate nothing, as a table's lookups already
  did (docs/library/collections.md, "Lookup by view"; B-2026-11-08-55).
  They were refused, and `karac fix` added a `.to_string()`.
- **`None` orders before every `Some(x)`.** `sort()` on a `Vec[Option[T]]`,
  `<`, `cmp`, `min`/`max`, `SortedSet`/`SortedMap` keys and `PriorityQueue`
  now put `None` first, as Rust, Haskell and OCaml do
  (docs/library/core-types.md § Ordering). 0.8.1 put `None` last, after its
  declaration order (B-2026-11-08-24). `Ok(x) < Err(e)` is unchanged.
- **`karac fix` moves every `usize` to `i64` together.** When a program
  mixes `usize` with `i64`, the casts (`e[1] as usize`) and `usize.MAX`
  are rewritten along with the written `usize` types, so the fix no longer
  leaves a value it did not retype feeding one it did (B-2026-11-08-49).

- **An operator fixes a binding's literal beside a type that does not widen
  into `i64`** (design.md §8 Literals). `let k = 2; i - k` with `i: u64`,
  and Rust's `let mut k = 1; while k * k <= n` over a `usize`, were refused
  as mixing `u64` (or `usize`, `i128`, `u128`) with `i64`; the literal now
  takes that type. Beside a type that widens (`u8` through `i32`) it keeps
  `i64`, as before (B-2026-11-08-18).
- **A number literal takes the type a later use gives it** (design.md § Type
  inference). `let x = 5; take_i32(x);` makes `x` an `i32`, the literals
  pushed onto a `Vec.new()` take the element type of the parameter it is
  later handed to, and `let a = 255; let b: u8 = a;` is a `u8` literal. A
  literal nothing fixes still defaults to `i64` / `f64` at the end of its
  body. Programs 0.8.1 refused as a narrowing now run; a literal that does
  not fit the type it is fixed to is now refused at the literal
  (`let a = 300; let b: u8 = a;`), and arithmetic in the narrower type traps
  on overflow there (B-2026-11-07-3).
- **An unannotated collection filled from references to a `Copy` type holds
  the values** (design.md §8). `let mut m = Map.new(); for x in nums.iter()
  { m.insert(x, 1) }` builds a `Map[i64, i64]`, as do `push`, `entry` and a
  literal element such as `[x, x]`; 0.8.1 refused `push` and `insert` there
  because the loop's per-item copy was lent past its iteration, and compiled
  `entry` with a reference slot fed a value. A written `Map[ref i64, V]` or
  `Vec[ref i64]` keeps its references (B-2026-11-08-19).

### Wrong behaviour fixed

- `F64` and `F32` order by IEEE totalOrder wherever they sit, as design.md
  says: a sort of `Vec[(F64, i64)]`, of a struct deriving `Ord` over an
  `F64`, or of `Vec[Option[F64]]`, `sort_by_key` on an `F64` key, and a
  `SortedSet` or `SortedMap` key all put `-0.0` before `0.0`. They compared
  the float by value, so the zeros tied and the next part decided, and a
  compiled `SortedMap[F64, _]` took `-0.0` and `0.0` as one key. The
  interpreter's `F64.from` now takes every NaN as the canonical one, which
  sorts after `+Infinity` (B-2026-12-03-17).
- `Json.deserialize` no longer overflows the stack on a value nested a
  million deep under a key the type does not have (the interpreter's
  stack; a compiled program's twenty million deep): the skip is a loop.
  Nesting past 127 arrays and objects, which `Json.parse` refuses, is now
  refused by `Json.deserialize` too, wherever it is, with parse's
  `recursion limit exceeded` at the container that opens the 128th level
  (B-2026-12-03-54).
- A container of a `#[derive(Serialize, Deserialize)] distinct type`
  (`Vec[Id]`, `Option[Id]`, `Array[Map[String, Id], 2]`) passed to
  `Json.serialize` or `Json.deserialize` runs: `karac check` took it, and
  `__mir-run` refused it as not implementing `Serialize` (B-2026-12-03-55).
- A program with its own type or trait named like a library resource
  (`struct Network`, `trait Channel`, `struct Pipe`) runs: the library's
  clauses named it in the program's scope, and `__mir-run` refused the
  program with "'Network' is not an effect resource (it is a struct)". A
  library clause's names now resolve in the library's own scope. And a
  method call whose receiver did not type-check is no longer charged a
  library method of that name: `.next()` on a set built from an undefined
  name was charged a channel receive, and `karac fix` wrote `with
  receives(Channel) suspends` into the program (B-2026-12-03-2).
- The MIR effect table follows the library docs: `File.seek` reads the file
  (it wrote it), a receiver's `into_iter` and `recv_blocking` send nothing,
  `TaskGroup.spawn` suspends the spawner while it waits for a slot, and
  `TlsStream.connect` suspends as `TcpStream.connect` does (B-2026-12-03-2).
- A loop like `while j < n and k < m { ...; j += 1 }` whose `k` never
  reaches `m` stops at `j == n` in a `karac build` binary too; at -O2 and
  -O3 it could run past the end of a Vec and crash. LLVM 22's loop
  simplification folded the `j < n` test away, misled by the exit of `j`'s
  overflow check (llvm-project #181171, fixed in LLVM 23). karac now drops
  that check where it is provably dead, a `+ 1` on a counter just tested
  below its bound, including when the test is either arm of an `and`
  (B-2026-12-02-262).
- The same fault in the loop shapes that fix missed: `while j <= n and k < m`,
  a test of `j` in a three-arm `and`, and `loop { if j >= n or k >= m {
  break } ... }` stop at their bound at -O2 and -O3 too. karac now finds
  the counter's test on every path through the loop, in any arm of an
  `and` or `or`, and under `j <= n` it narrows the step's overflow check to
  `n == MAX`, where `j + 1` still traps (B-2026-12-03-29).
- `x.max(y)` and `x.min(y)` on `f64` and `f32` return `self` on a tie,
  `0.0` against `-0.0` included, and the other operand when `self` is NaN,
  as library/core-types.md says, on every backend and at every optimization
  level. `karac run --interp` returned the second argument on the zero
  pair, a build at -O0 the first, a build at -O2 `0.0` both ways, and a
  literal pair could fold differently from the same values at runtime
  (B-2026-12-03-27).
- `Clock.monotonic_ns()` and `Clock.wall_ns()` are charged `reads(Clock)`,
  as `Clock.now()` is; a public function reading the clock through them
  checked with no clause (B-2026-12-02-225). A receiver iterator's `next`
  (`rx.into_iter()` then `it.next()`) is charged `receives(Channel)
  suspends`, as `recv` is (B-2026-12-02-226).
- Four library helpers in `std.net`'s WebSocket and HTTP server code no
  longer name a network direction their bodies never use, and the `par`
  check's table charges a UDP or TLS bind and a TLS accept as their
  clauses say rather than with `blocks`. `scripts/effect-audit.py`
  compares every library clause with its body and with that table.
- `skip(n)` with a negative `n` drops nothing all the way through, as
  iterators.md says: its `len` counted `-n` extra items, and `nth` or
  `step_by` through it came out `-n` items early (B-2026-12-02-7).
- `Map.retain` and `Set.retain` with a predicate that waits (takes a
  `Mutex` lock, receives from a channel) run; the MIR validator refused the
  program, because a `Map` that names no hasher and one that names the
  default were two types to it, as they are not to the type checker
  (B-2026-12-02-2).
- A closure assigned to an existing function-typed local
  (`f = || s.len()`) borrows the places declared before `f`, so using `s`
  afterwards runs; it took every capture by move and the program stopped
  in the MIR move check after `karac check` passed. Places declared after
  `f` die first and are still taken by value, and a local that is then
  returned or stored still moves its captures (core-semantics §9.1, §9.3;
  B-2026-11-27-67).
- A reference local may be reassigned while a borrow through it
  (`let x = ref r.f`, `mut ref r.f`) is live, as core-semantics §5.3 says;
  it was refused E0516. The earlier referent stays borrowed until the
  borrow's last use (B-2026-11-27-49).
- Three programs the check accepted no longer stop before they run. A
  `for` over an `Array` in a function that suspends (its body reads a
  socket) failed with "index is held across a suspension point"
  (B-2026-11-27-44). `Some(ref v)`, with `v: Vec[u8]`, passed to an
  `Option[Slice[u8]]` built invalid MIR, "field 0 of Option has the wrong
  type" (B-2026-11-27-45). A `mut ref self` call on a struct with a `ref`
  field, given `Str` or `Slice` arguments it has no field to keep, was
  refused as if it kept them (E0509, E0516; B-2026-11-27-43).

- `Ok(Array.from_fn(n, f))` and `Some(..)` where a `Result[Array[T, N],
  E]` or `Option[Array[T, N]]` is wanted take the length from the slot, as
  the same call does as a tail or at an annotated `let`; it was refused
  "Array.from_fn needs the array's length". `Some(Vec.from_fn(n, |i| 7))`
  into an `Option[Vec[i32]]` takes its element type the same way. A
  run-time `n` that is not the length still stops the program
  (B-2026-11-26-83).
- A type-qualified call on a type with `const` parameters binds them from
  the receiver: `Buf[i64, 3].fill(7)` over `fn fill(x: T) -> Array[T, N]`
  is an `Array[i64, 3]`, and `Buf[i64, M]` inside `impl[const M: i64]`
  resolves. The const argument was dropped, so the first was refused as
  `Array[i64, N]` and the second as "no method" (B-2026-11-27-9).
- `log.text_backend` quotes a message that holds a control character, as
  it quotes such a field value, so each record stays one line: a message
  with a line end in it was written raw, splitting the record and letting
  user text forge a second one (`INFO  first` then `ERROR forged ...`).
  Messages without one are written as before (B-2026-11-27-14).
- `p.read_volatile()` and `p.write_volatile(v)` on a raw pointer (and the
  library's `volatile_read` / `volatile_write`) compile to volatile loads
  and stores. They were plain ones, so the optimizer was free to keep only
  the last of three writes to one register or to drop a read whose value it
  already knew (B-2026-11-26-97).
- A `ref` binding of a `Vector` (`let g = ref v[0];` on a
  `Vec[Vector[i64, 4]]`, `let r = ref w;`) works as a method receiver:
  `g.reduce_sum()` runs as `v[0].reduce_sum()` does. It checked with
  nothing reported and stopped at lowering (B-2026-11-26-77).
- A let-bound closure that returns a `collect()` with `return`
  (`|x| { return v.iter().map(|y| y + x).collect(); }`) takes the target
  from the closure's uses, as one whose body ends in the `collect()`
  already did (B-2026-11-09-40). It stopped at lowering with
  `UnsolvedParam("C")` (B-2026-11-26-77).
- Compiled integer `Vector[T, N]` lane division follows the spec
  (deferred.md § Portable SIMD): `MIN / -1` on a signed lane wraps to
  `MIN` and `MIN % -1` gives 0, where `karac run` printed `784 1` and
  `karac build` `0 0` for `i8` lanes (LLVM leaves `sdiv` / `srem` of `MIN`
  by -1 undefined); and a lane divided by zero, with `/` or `%`, panics
  with `division by zero` as scalar division does (B-2026-11-26-87).
- The HTTP server accepts a header value holding obs-text (a byte from
  0x80 to 0xFF that is not UTF-8, such as a Latin-1 filename), as RFC 9110
  §5.5 allows: the handler reads it decoded with U+FFFD for each invalid
  sequence, as it reads a body. It answered `400 Bad Request`. Names, the
  method and the target stay ASCII (B-2026-11-26-94, found by
  conformance/http_server_fuzz.py against h11).
- A compiled `extern "C"` call passes a struct that goes on the stack, after
  the argument registers are used up, with its fields: the call site now
  carries `byval` as the declaration does, where the optimizer dropped the
  copy's contents and C read zeros (B-2026-11-27-62). The interpreter's
  slot for a struct returned by value from C is 16-aligned, where an
  `i128` field's aligned store could fault (B-2026-11-27-53).
- The HTTP server answers `400 Bad Request` and closes the connection for a
  line of spaces or tabs before the request line (` \r\n`, `\r \n`): RFC
  9112 §2.2 lets a server skip only empty lines there, and a peer that
  reads the line differently would frame the request differently. It
  skipped such lines. Empty lines are still skipped (B-2026-11-27-8).
- A `match` whose moving arm assigns the scrutinee again, beside an arm
  whose pattern is a unit variant (`None`, `E.Y`) or a constant, leaves
  the scrutinee usable after it (core-semantics §3.4, §4.6). The
  unit-variant arm was counted as binding a part, so a later use was
  E0500 "may have been moved" (B-2026-11-26-76).

- A trait impl on a const-generic fixed array resolves: `impl[T: Tally,
  const N: i64] Tally for Array[T, N]` is found for `a.tally()` on an
  `Array[i64, 3]`, through a `T: Tally` bound and on a nested
  `Array[Array[i64, 2], 2]`, with `T` and `N` read off the receiver. It was
  refused E0236 "no method 'tally' on type 'Array'", and `impl[const N:
  i64] .. for Array[i64, N]` passed `karac check` and then failed "call of
  unknown function" on every backend (B-2026-11-26-68). A method whose
  signature names an impl's `const N` (`-> Array[T, N]`, or `-> Buf[T, N]`
  for a struct's) now infers it from the receiver instead of asking for
  an annotation.
- A function type held in a `let`'s annotated `Vec`, `Map`, `Option`,
  tuple or nested `Vec` borrows its bare parameters, as a `Fn(T)`
  parameter does: `let fs: Vec[Fn(String) -> i64] = [nf]; fs[0](s);
  println(s)` is accepted and runs. `karac check` refused the later use of
  `s` as moved (B-2026-11-25-42) and the interpreter failed with "deref of
  non-reference Box" (B-2026-11-25-41). A closure literal in an annotated
  tuple slot now takes its parameter types from the slot.
- A closure that moves a field path two or more levels deep, or escapes
  with one (held in a `Vec`, a struct field or an `Option`, or an escaping
  `MutFn`), takes only that path: `|| o.a.q.len()` pushed into a
  `Vec[Fn() -> i64]` leaves `o.a.b.x` usable, as design.md § Disjoint
  capture says. A tuple path (`t.0.1.1`) splits the same way. These
  passed `karac check` and then stopped with MIR's internal "move check:
  use of _1.0.0.x" on every backend (B-2026-11-25-39).
- A provider's methods run with the bindings in scope where it was bound,
  never its own binding and never a nearer one of the same resource (core
  semantics §14.3, §14.4). A fake `Stderr` whose `write` prints with
  `eprintln`, or a tee that forwards to the stream it fakes, reaches the
  binding outside it; a `Stdout` fake bound inside a `Stderr` fake prints
  through that fake even when another `Stderr` binding is nearer the call.
  Such programs passed `karac check` and every backend refused them with an
  internal borrow-check error, as did two fakes of each other's streams bound
  one after the other, never nested. A function takes a hidden
  parameter for each provider binding its calls can reach. A program with no
  override compiles as before. Such bindings nest at most 16 deep: the 17th, and
  a recursion that binds a tee on every round, are refused with
  `E_PROVIDER_NEST` (`E0425`) (B-2026-11-25-50).
- `Some`, `Ok` and `Err` named as a function value (`r.map(Some)`) passed
  `karac check` and then failed to build ("no body for `Some`"). They are
  now refused as any variant constructor named as a value is, with the
  closure as the fix (B-2026-11-26-66).

- `for (t, vs) in ref self.attrs { return Some(vs) }` in a method returning
  `Option[ref Vec[String]]` was refused with E0509, as if `vs` borrowed a
  local; the loop borrows the receiver's own field (B-2026-11-26-61).

- `karac run` and `karac run --interp` now answer `has_debug_metadata()`
  from the package's `[profile.dev] runtime_debug_metadata`, on by default,
  as `karac build` does. `karac run` used to answer true whatever the
  profile said, and the interpreter always answered false
  (B-2026-11-25-24).
- A conflicting access to a `shared` field through another handle is now
  recorded in the panic record with kind `borrow_conflict`, not
  `explicit`, on compiled programs and the interpreter (B-2026-11-25-25).
- A `pub fn` over a file or a connection can declare the resource rooted
  at the parameter, as design.md § Value-rooted resources and io.md say:
  `with writes(f)` on an `f: ref File`, `receives(c)` / `sends(c)` on a
  `c: ref TcpStream`. It was refused with E0400 asking for
  `writes(FileSystem)`. The front-end checker counts it as the class it
  charges the body's operations to; the MIR pass keys them by the value.
  A socket or TLS read is now `receives(Network)` only and a write
  `sends(Network)` only; both carried both (B-2026-11-25-35).
- `karac query effects` shows the parameter a clause named for an effect
  it counts as a class: `with sends(tx)` is
  `{"verb":"sends","resource":"Channel","roots":["tx"]}` in the declared
  and the inferred list, and `with writes(f)` on a `File` the same with
  `"roots":["f"]`. A private function with no clause still shows the class
  alone (B-2026-11-25-35).
- `a.ref_eq(b)` on two `frozen` handles was refused as an escape; it is
  the compiler's identity test, which keeps neither handle, and is
  accepted (B-2026-11-24-50). The refusal of a struct literal of another
  package's `#[non_exhaustive]` type names that package's constructor
  function (`lib.options(...)`) rather than a guessed `Options.new(...)`
  (B-2026-11-24-51), and two `freeze` refusals say what was refused: a
  frozen `let` is called a binding, not a parameter, and a `freeze` of a
  call that shares a handle gets one error, not two (B-2026-11-24-53).

- Two impls of one trait for one type whose trait arguments unify
  (`impl[R] Mul2[R] for i64` and `impl Mul2[Col] for i64`) checked clean
  and one silently answered for both, in one file and across packages.
  They overlap (design.md § Coherence) and are refused at the later impl,
  naming both impls' trait arguments; headers that would need a type to
  hold itself (`Ext[T] for V[T]` beside `Ext[ref U] for V[U]`) do not
  overlap (B-2026-11-24-18).
- A trait default body that declares `let x: T;` and assigns it later runs
  for every impl that inherits it. Once two impls inherited it, the program
  was refused with E0516 "the capture of `x` is not lowered yet", for a
  generic trait and a plain one alike; one impl alone ran
  (B-2026-11-23-11).
- `dedup` and a slice's `contains` compare elements by the program's own
  `eq`. The interpreter's `Vec.dedup` compared structurally, so with an `eq`
  that treats 1 and 11 as equal `karac run --interp` kept 3 of
  `[1, 11, 2, 2]` where the built binary kept 2. On both backends a
  slice's `contains` ignored the `eq`, and a `dedup` over tuples or
  `Option`s whose parts have a hand-written `eq`, or a slice's search for
  one, compared the parts structurally (B-2026-11-23-18).
- `String.from` named as a value (`words.iter().map(String.from)`, Rust's
  `.map(String::from)`) checks and runs for a `Str`, a borrowed or owned
  `String` or a `char`: it was typed as taking a `char` whatever its use
  passed, and refused as "this path is not lowered yet". `String.from_utf8`
  and `String.from_utf8_lossy` as values work too, and another library
  function named as a value that is not lowered says which closure to write.
  `karac run --interp` reads a borrowed `String` in `String.from(t)`; it
  refused it while the compiled program copied it (B-2026-11-20-151).
- `with_provider[R](p, || Ok(v))` checked against a `Result` (a function's
  tail, an annotated `let`, or the operand of `?` in a function returning
  `Result[_, E]`) takes the `Err` side its closure leaves open from there.
  Every such call was refused with "a type that failed to check is not
  lowered yet" (E0516), a valid program and the provider-escape case alike,
  where the escape now gets E0600 alone. A closure whose payload disagrees
  with the slot (`|| Ok("s")` for a `Result[i64, String]`) is an E0200 at
  its tail (B-2026-11-23-20).

- A built-in type's method named as a value checks and runs, as design.md
  § Function values gives every method: `.map(i64.abs)`,
  `.map(Str.to_string)`, `.map(String.len)`, `.filter(char.is_alphabetic)`,
  `let f: Fn(i64) -> i64 = i64.abs`. `i64.abs` was "no associated
  constant", `Str.to_string` and `String.len` "no associated function", and
  `String.trim` checked and then failed to build. The value behaves as the
  function of that signature written by hand, and `String.len(s)` calls it.
  It covers `abs`, `to_string`, the float roundings and `sqrt`, a string's
  `len`, `is_empty`, `trim` and case conversions, and `char`'s
  classifications and ASCII case; another is still refused by the checker
  (B-2026-11-24-7).
- `import std.io.{File as F};` and the like bind the alias, as design.md
  § Imports gives `as`: a library global (a type, a generic type, a trait or
  a function, from `std.io`, `std.sync`, `std.hash`, `std.net` and the other
  global modules) imported under another name is used by that name, in a
  single file and in a package's modules. It was refused with E0113,
  "cannot be renamed yet". The import is refused only where the file gives
  the alias's name to something else too (an item, a generic parameter, a
  second import); that help names the choices and carries no edit
  (B-2026-11-23-14).
- A qualified receiver may name a `dyn` type: `Option[dyn Shape].size_of()`
  and `Vec[dyn Shape].new()` parse. The brackets were read as an index and
  `dyn` refused as a reserved keyword (B-2026-11-24-17).
- `Show.is_null(p)` on a raw pointer calls `Show`'s `is_null`, as a UFCS
  call that names a trait does on any type: the pointer's own methods come
  first only for `p.is_null()` (design.md §9 Raw pointers). The checker
  typed the call as the pointer's `bool` and both backends called the
  pointer's own method (B-2026-11-24-21).
- `T.Add.Output` in a type is refused where it is written: "there is no
  qualified spelling of an associated type", naming `T.Output` and a bound
  `Add[Output = A]` instead (design.md §9 Associated types). The signature
  was accepted and the call then refused with an internal lowering error,
  E0516 (B-2026-11-24-22).
- In a trait default body that two impls inherit, a method call that leaves
  out a defaulted argument takes its own callee's default. Every copy of the
  body took the default of the method the last impl's copy calls: with
  `LoudIn.go(self; k: i64 = 10)` and `QuietIn.go(self; k: i64 = 200)`,
  `self.inner().go()` returned 201 for both impls (11 and 201 expected), and
  when the two methods left out a different number of defaults the program
  was refused with E0516 (B-2026-11-23-8).
- A built-in type's method is no longer charged the effects of a trait
  default method of the same name. `s.find(" ")` on a `String` took the
  effects of every trait default named `find` in the program, so a
  `#[no_effect(writes(Stderr))]` function calling it was refused once any
  trait had a default `find` that writes Stderr. A call the type checker
  resolves to a concrete type's method reaches a trait's default only when
  the type has an impl of that trait (B-2026-11-23-5).
- A closure that hands back a `Copy` item `iter()` lent it returns the
  value: `[a, b, c].iter().filter_map(|child| child)` over `Option[i64]`s
  checks and runs, as `|x| x` over `i64`s and a fn's tail already did. The
  closure's body was accepted and the call then refused as a whole
  (`expected 'Fn(ref Option[i64]) -> Option[_]'`) (B-2026-11-18-94).
- A `#[derive(Serialize)]` on any type no longer changes the effects check
  reports for the rest of the file. With a derive present, the passes after
  the type check read the library's bodies, which they read for no other
  program, so a function returning `s.split(",").map(..).collect()` was
  found to perform `panics` in a file with a derive and not without, and
  three corpus apps reported `receives(Channel)` with no channel in them
  (B-2026-11-22-40).
- A lookup on a `Map`, `SortedMap`, `Set` or `SortedSet` whose keys are
  references (`m[1]`, `m.get(k)`, `get_or`, `get_mut`, `contains_key`,
  `remove`, `s.contains(k)` on a `Map[ref i64, V]` or a `Set[ref i64]`)
  crashed the compiled program, reading the key's value as an address; the
  interpreter answered right. The key is lent for the call, and a key that
  dies before the map (a loop's `let key = i`) is no longer refused as kept
  by `get_mut` or `remove` (B-2026-11-23-3).
- An empty `[]` inside a tuple or a `Some` / `Ok` / `Err` payload takes its
  element type from a sibling element of the list it is in, or from the slot
  through `.to_vec()`: `let xs: Vec[(i64, Vec[i64])] = [(1, [1, 2]), (2,
  [])].to_vec();` and `let a = [(2, []), (1, [1, 2])];` check and run. With
  neither (`let t = (2, []);`) it is reported where it is written, with the
  `Vec.new()` fix a bare `let v = [];` has. All three stopped at the
  internal "a type that failed to check is not lowered yet"
  (B-2026-11-21-49).
- `ptr.mut(place)` / `ptr.const(place)` of an element, field or tuple part
  whose declared type is a reference point at the slot: `ptr.mut(xs[1])` on
  a `mut Slice[ref i32]` is a `*mut ref i32`, as it is at `T = ref i32` in a
  generic function. It was typed `*mut i32`, a pointer to what a shared
  reference refers to (B-2026-11-22-50).
- A `fold` with a bare literal seed takes the number type the call is
  checked against through an adapter chain too:
  `nums.into_iter().skip(1).fold(0, |a, b| a | b)` in an `i32` tail is an
  `i32` fold, as it was with no `skip`. The check of an adapter's own
  argument cleared the expectation, so the seed kept `i64` and the fold was
  refused as a narrowing; the same holds for any library method whose result
  type its expectation fixes (B-2026-11-18-90).
- A shared reference satisfies `Copy`, as core-semantics §1.1 lists it: a
  `T: Copy` bound takes `ref String`, and a tuple or `Option` holding one,
  so `fn swap2[T: Copy](xs: mut Slice[T])` is called with a `Vec[ref
  String]`, and `#[derive(Copy)]` takes a struct with a `ref` field. The
  bound and the derive refused them (E0200) though moves and the compiled
  program already copied them; `mut ref T` is still not `Copy`
  (B-2026-11-22-51).
- `karac check` in a package runs under the manifest's `[package].profile`
  and `[profile]` table, as `karac build` and `karac run` do: it was checked
  under the default profile, so a profile-gated error (`v.push(1)` under
  `panic_on_alloc_failure = false`, E0264) passed check and failed the
  build. A member file's check prints the errors of the whole-package
  passes; it printed their count alone (B-2026-11-21-77).
- A path dependency is read at the `version` its own `kara.toml` declares, so
  `util = { path = "util", version = ">=1.0" }` resolves against a `util` at
  1.5.0; every path dependency was the candidate `0.0.0` and the requirement
  failed with E_DEPENDENCY_VERSION_CONFLICT. The conflict's note names the
  requiring package, `package `app` requires ...`, where it printed
  `app/kara.toml`, a path no file has (B-2026-11-21-78).
- `v[i] = r` on a `Vec[ref T]`, `VecDeque[ref T]` or `mut Slice[ref T]`
  replaces the reference, and a `PriorityQueue[ref T]` builds and runs: both
  were refused as not lowered. `refs.extend(words.iter())` on a `Vec[ref T]` or
  `VecDeque[ref T]` is accepted; it was refused as moving the items out
  (B-2026-11-20-40).
- A `#[repr(C)]` struct aligned to 16 bytes (one with an `i128` or `u128`
  field) passed to or returned from an `extern "C"` function by value: the
  compiled program made its copy at 8-byte alignment, so C read a
  misplaced stack copy or faulted storing its result (B-2026-11-22-53).
- The interpreter passes an `extern "C"` call's seventh integer argument,
  ninth float one and 16-byte-aligned struct on the stack, as compiled
  code does; it refused them. An `i128` / `u128` argument or result crosses
  whole; the interpreter passed its low 64 bits (B-2026-11-22-54).
- `karac run` and `karac test` link the libraries `kara.toml`'s `[link]`
  table names, as `karac build` does; a program that called into one
  failed with `Symbols not found` (B-2026-11-22-55).
- A type parameter named only in another parameter's bound
  (`fn count[T, S: Source[T]](s: S)`) is solved from the argument's impl;
  every call was refused (B-2026-11-20-111).
- A negative const argument (`Small[-3]` for `const S: i8`, `A[-5]` for an
  `i128` parameter) is accepted and read with its sign (B-2026-11-20-113).
- `Self` in a trait's default associated fn called on a primitive
  (`i64.again()`) is the primitive (B-2026-11-20-114).
- `Pod` can be named as a bound and implemented with an empty impl, which
  is checked field by field (B-2026-11-20-117).
- `.into()` as the argument to a bare parameter takes the parameter's
  type as its target (B-2026-11-20-126).

- `sort_by`, `sort_by_key` and `retain` on a `Vec[ref T]` hand the closure
  each element's reference. Compiled, they handed it the address of the slot
  holding the reference, so `v.sort_by(|a, b| b[1].cmp(a[1]))` on a
  `Vec[ref Vec[i32]]` stopped on an index out of bounds under `karac run`,
  left the vector unsorted under `karac build` and read past a stack slot
  under ASan; the MIR interpreter was right (B-2026-11-21-6).
- `*p.0` on an item lent by `.iter()`, as an adaptor's closure parameter
  (`t.iter().map(|p| *p.0)`) or a `for` loop's item (`for p in t.iter()`,
  `for p in t`), runs as `karac check` accepts it: the part is read
  through the same borrow. `karac run`, `karac build` and the MIR
  interpreter refused it with "unary '*' requires 'ref T'"
  (B-2026-11-20-63).
- A list literal whose later element leaves a type slot open after an
  earlier one decided it is accepted: `[Err(1), Ok(5), Err(0)]` and `[Ok(5),
  Err(0), Err(1)]` are a `Vec[Result[i64, i64]]`. The third element was
  refused as "expected `Result[i64, i64]`, found `Result[T, i64]`", though
  `[Err(1), Ok(5)]` was accepted (B-2026-11-21-4).
- A `Map[K, V, H]` or `Set[T, H]` with a user `BuildHasher` keeps its keys
  through `extend`, `retain`, `get_mut`, `Map.from` / `Set.from` and
  `collect`. Those methods are library source written over the default
  hasher, so they hashed with SipHash while `get` and `insert` ran the
  table's own hasher: `get` missed keys the table held, and `karac run` and
  `karac build` printed different answers. They are now written over any
  hasher, and `Map.from(..)` / `collect()` into a `Map[K, V,
  FxBuildHasher]` builds that table (collections.md § Hashing,
  B-2026-11-21-3).
- A fixed `Array[T, N]` reads like a `Slice` (collections.md § Array):
  `first`, `get` and `last` on an array of numbers return `Option[ref T]`,
  as on every other element type, and `is_sorted` works on an array of
  `String`s or tuples, which was refused (B-2026-11-21-2).

- A channel whose two ends are dropped on different pool workers at the
  same moment no longer reads freed memory. The end that was not last read
  the channel's drop glue after releasing its lock, while the other end
  could already be freeing it; ThreadSanitizer reported it in every one-shot
  channel waitlist kata (1114 to 1117, 1188) and nowhere else in the corpus
  sweep. The glue is now read under the lock (B-2026-11-20-31).
- `Json.serialize` writes a float as `Json.stringify` and serde_json do
  (`1e-7`, `0.00001`), not as Kāra's own text (`1e-07`, `1e-05`), and an
  `f32` by its own shortest digits (`0.1`, not `0.10000000149011612`),
  in a log field too (B-2026-11-20-25).
- A field `#[serde(skip)]` (or `skip_serializing` / `skip_deserializing`)
  leaves off the wire needs neither trait in that direction, as in serde:
  a cache, a handle or a lock can be skipped. It was refused as not
  implementing `Serialize`. Read back, it takes its `default: expr` or its
  type's `Default`, and a type without one is refused naming the field
  (B-2026-11-20-27).
- A value `Json.deserialize` reads and the type refuses (an integer out of
  an `i8`..`u32` range, a string that is not one `char`) names the field
  and the place, `u: 256 is out of range for u8 at line 1 column 39`, and a
  field missing from a nested struct names that struct, `inner: missing
  field `small``. A `Deserializer` gains `deserialize_invalid` and
  `deserialize_missing`, with defaults (B-2026-11-20-23).
- design.md's listing of `Serializer` and `Deserializer` is the traits as
  the library declares them: it showed methods that do not exist and other
  signatures (B-2026-11-20-30).
- `Str` implements `Serialize`, as log.md lists it: a view split out of
  a line is logged or serialized as its text. A program's own trait impl
  on `Str` now resolves, directly and through a bound; its methods were
  never found (B-2026-11-20-26).
- An inherent associated function and a trait's function of the same name
  resolve as design.md says, whichever impl block comes first: `T.name()`
  is the inherent one and `Trait.name(..)` the trait's. Lookup took the
  first impl in source order, so moving an impl changed which function a
  call reached. `e.m()` reaches a trait's `m(self)` past an inherent `fn
  m()` with no `self`, which is not a method; it was called with the
  receiver as its argument, or refused. A bound's impl function with type
  parameters of its own (`T.build(s)` under `T: Build`, `fn build[S:
  Source](s: mut ref S) -> Self`) is called in a generic body even where
  the type has an inherent `build` too (B-2026-11-20-65).

- A closure literal whose tail is a written `ref` of a `Copy` value,
  passed where the callee leaves the return type open (`ap[T](f: Fn() ->
  T)` called as `ap(|| ref v)`, or `g.spawn(|| ref v)`), gives a `ref`, as
  a let-bound closure or a non-`Copy` value already did. `T` was solved as
  the value type while the closure still returned the reference, so
  `karac run` printed the reference's address, and a join into a `ref
  i64` that outlived the value stopped on invalid MIR instead of being
  refused by the borrow check. Where the slot is the value type (`let f:
  Fn() -> i64 = || ref v`), the closure returns the value: a compiled
  build returned the address (B-2026-11-19-130).
- A literal argument to a method called through a `dyn` value or a
  bounded type parameter takes the parameter's types, as one to a plain
  function does: `e.tp(("abc", 0.5))` with `fn tp(self, t: (Str, f32))`
  was refused "expected '(Str, f32)', found '(String, f64)'", and a tuple
  whose parts the parameter writes is passed in the slot's types on the
  compiled backends (B-2026-11-20-3).
- A number literal in a `let`'s tuple beside a typed part (`let mut best =
  (0, keys[0]);`) stays open for a later use to fix, as one in an
  all-literal tuple does: `if press > best { best = press; }` with an
  `(i32, u8)` press checks, and a comparison of two tuples that both hold
  open literals fixes each from the other. It was E0200 "expected '(i64,
  u8)', found '(i32, u8)'" (B-2026-11-19-41).
- A list of tuples that mix numbers with other parts (`[("append", 2)]`)
  holds its numbers open too, so `r.iter().map(|(n, v)| (n.to_string(),
  v)).collect()` into `Vec[(String, i32)]` checks, and so does Rust's
  `*v` there: a read through a view of an open number is that number. Both
  were refused as an `i64` to `i32` narrowing (B-2026-11-18-72).
- The bitwise and shift operators `& | ^ << >>` and unary `~` work on a
  type parameter bounded by their trait (`fn f[T: BitAnd[Output = T]](a:
  own T, b: own T) -> T { a & b }`, `T: Shl[i64, Output = T]`, `T:
  Not[Output = T]`) and call the bound's impl, as `+ - * / %` on `T: Add`
  already did (design.md § Operator traits). They were refused
  "bitwise operator requires integer type, found 'T'"; that message now
  names the bound a parameter needs (B-2026-11-19-125).
- A `ref T` operand of a `T: Copy` (or `T: Numeric`) parameter reads as the
  `T` under an arithmetic or bitwise operator (core semantics §5.10), so
  `for x in v.iter() { s = s + x; }` checks on a generic `T: Add[Output =
  T] + Copy` as it does on `i64`. It was refused "found 'T' and 'ref T'"
  (B-2026-11-19-129).
- An escaping closure that reads only a `Copy` field of a binding
  (`hs.push(|| v.id)`, `H { f: || v.id }`) copies that field (core
  semantics §9.1), so the binding stays usable and drops at its own
  scope's end, also when its type has a `Drop` body. A `Drop` type was
  moved whole, so a later `v.id` was refused by `karac check` (E0514) and
  by the MIR move check; for a type without one, `karac check` said `v`
  was moved (E0500) while the MIR lanes captured the field alone and ran.
  Taking a non-`Copy` field out of a `Drop` type now moves the whole
  binding in `karac check` too, as MIR already did: it was accepted, then
  refused by the MIR move check (B-2026-11-19-97).
- A function value lent to a generic `mut ref F` parameter
  (`fn twice[F: MutFn() -> i64](f: mut ref F) -> i64 { f() + f() }`
  called as `twice(mut g)`), and a named function's value lent to a
  concrete `mut ref Fn() -> i64` one (`let mut h = five; call(mut h)`),
  is called through. The instance called the reference itself as a
  function: a compiled build overflowed the stack or segfaulted, and the
  interpreter refused it as "not a function value" (B-2026-11-19-71).
- A function-typed parameter can be handed to a lazy adaptor or another
  function-typed slot (core semantics §9.3: passed on to a non-escaping
  use). `fn cnt(v: ref Vec[i64], f: Fn(ref i64) -> bool) -> i64 {
  v.iter().filter(f).count() }` was E0516 'cannot be stored as a function
  value'; the borrowed `f` now goes in as `|x| f(x)` would, at the one
  point where a function value is erased, so `filter`, `map`, `any`, a
  parameter forwarded again and a named function behind it all take it.
  A generic `f: F` with a function-trait bound is handed to `retain`,
  `sort_by` and `sort_by_key` as the concrete `f: Fn(..)` is; it was
  refused 'cannot give away parameter `f`' (B-2026-11-19-103).
- A reference to a function value can be handed to a lazy adaptor
  (core semantics §9.6: a `ref` is called as an `Fn`, a `mut ref` as a
  `MutFn`). `fn cnt(v: ref Vec[i64], f: mut ref MutFn(ref i64) -> bool)
  -> i64 { v.iter().filter(f).count() }` was refused 'trait bound `FnV:
  MutFn` is not satisfied'; a type parameter with a function-trait bound
  is now solved as the function the reference reaches, and the adaptor
  holds `|x| f(x)` over it, so the closure keeps its writes and an adaptor
  that outlives it is refused at the caller. A `mut ref` for an `Fn` bound
  stays refused (B-2026-11-19-106).
- A reference to a function value can be handed to a parameter typed as a
  plain function type too: the eager iterator methods (`any`, `all`,
  `fold`, `find`) and a user function's `Fn` or `own MutFn` parameter.
  `fn has(v: ref Vec[i64], f: mut ref MutFn(i64) -> bool) -> bool {
  v.iter().cloned().any(f) }` was refused "expected 'Fn(i64) -> bool',
  found 'mut ref Fn(i64) -> bool'". The kind is checked as for any other
  function value (§9.6, E0518): a `MutFn` for an `Fn` parameter or bound,
  and a `MutFn` held by a shared `ref` for any function parameter, are
  refused, the second with a `mut ref` fix (B-2026-11-19-141).
- A closure literal passed to a generic bare `F` parameter (`fn
  call[F: Fn() -> i64](f: F)`, `call(|| r.id)`) borrows what it captures,
  as one passed to a bare `f: Fn() -> i64` does: a bare parameter is a
  borrow and the callee can only call it (core semantics §9.1, §9.3). It
  moved every capture in on every lane, so a captured `Drop` value was
  dropped at the end of the call statement, a later use of it was refused
  by the move check after `karac check` had accepted it, and a counter a
  `MutFn` closure wrote was a copy, reading 0 after two calls
  (B-2026-11-19-72).
- A `TaskGroup` task takes a `for` binding, a `while let` or `if let`
  binding, or a `match` arm's binding by move, as it takes a `let` in a
  loop body: each drops before a group declared ahead of it (core
  semantics §9.1, §9.5). `for s in names.into_iter() {
  hs.push(group.spawn(|| show(s))); }` was refused with E0516 at the
  loop, the task holding a borrow of `s` (B-2026-11-19-107).
- A `par for` that calls a method of a `dyn` parameter or local whose
  type declares its effects has those effects: the type's `with` clause
  narrowed to the method's own, or, with no clause on the type, the
  trait method's clause, a ceiling every concrete method stays within
  (design.md § `dyn Trait`). Two iterations calling `t.g(x)` on `t: dyn
  T + CrossTask with ()` were refused as conflicting on `calls(p2.g)`
  (B-2026-11-19-108).
- A `par for` that calls a method of a `dyn` parameter whose type
  declares no effects is checked with the value each caller passes, as a
  generic parameter's is in each instance (design.md § `dyn Trait`: a
  parameter that does not escape has the effects of the value passed).
  `fn v(xs: Vec[i64], t: ref dyn T + CrossTask) -> Vec[i64] { par for x
  in xs.iter() { t.g(x) } }` was refused as conflicting on `calls(p2.g)`
  while the same function generic over `[P: T + CrossTask]` passed; it now
  passes when every caller's value has a pure `g`, and a caller passing
  one whose `g` writes a resource is refused, the message naming the
  caller and its line. A function reached as a value is still refused,
  since its callers cannot be listed (B-2026-11-19-109).
- Two `par` branches, or two iterations of a `par for`, that call a
  generic function-typed parameter have the effects of the function value
  each caller passes (core semantics §12): `fn both[F: Fn() -> i64](f: F)
  -> i64 { let (a, b) = par { f(), f() }; a + b }` called as `both(|| k)`
  was refused as conflicting on `unknown (a call through a value)`. A
  closure that captures a function value and calls it now has the effects
  of what it captured, so the branch is checked with each caller's value,
  through a generic that forwards it too, and a caller passing one that
  prints is refused, naming the caller (B-2026-11-19-94).
- A `par for` at the end of a function's block, with no semicolon, is the
  function's value, as a `for` is in a value position (core semantics
  §11.4): `fn doubled(xs: Vec[i64]) -> Vec[i64] { par for x in xs.iter()
  { x * 2 } }` was refused with E0213, the loop read as a statement
  (B-2026-11-19-110).
- With `trait Tr[X = Self]`, `dyn Tr[i64]` is accepted (its `X` is the
  written `i64`, not `Self`), and under `T: Tr + Tr[i64]` the UFCS call
  `Tr[i64].m(t, 1)` runs the `Tr[i64]` impl. Both were refused, the second
  as ambiguous with a suggestion to write the very call it refused
  (B-2026-11-19-98).
- `karac fix`'s rewrite of Rust's `binary_search`, `binary_search_by` and
  `binary_search_by_key` names the LAST of several equal elements in
  `Ok`, as rustc's implementation and Kāra's own `binary_search` do: it
  searches once for the end of the equal run, `partition_point(|y| y <=
  v)`. It took the first, so a carried program over repeated keys
  answered differently (kata 1235's search arm, 278 of 2000 differential
  cases). A `match` or `if let` that never reads `Ok`'s index (`Ok(_)`)
  keeps the insertion-point search, `partition_point(|y| y < v)`, and
  `Ok(i) => i - 1, Err(i) => i - 1` is now `{ let i = ..; i - 1 }`
  (B-2026-11-19-32).
- On `--target=wasm_wasi`, a `Pool` whose factory or health check is a
  closure no longer traps `table index is out of bounds` when it drops
  after use: the runtime read the closure's environment and drop glue from
  the wrong offsets on a 32-bit target (B-2026-11-19-73).
- A call under a bound that writes no arguments (`T: Combine`, with
  `trait Combine[Rhs = Self]`) runs and types through the impl at the
  trait's defaults. With both `impl Combine[i64] for M` and `impl Combine
  for M`, the call ran whichever impl came first, reading an `M` as the
  `i64` in compiled code, and `T.Output` was read from whichever came last
  (B-2026-11-19-66).
- `karac __mir-run` and the REPL call a closure that reaches `Vec.retain`,
  `sort_by` or `sort_by_key` through a parameter (`fn keep(v: mut ref
  Vec[i64], f: Fn(ref i64) -> bool) { v.retain(f); }`). The MIR interpreter
  stopped with `cannot call Ref(..)`, while `karac build` and the ASan lane
  ran it (B-2026-11-19-99).
- A list literal handed to a generic `Array` parameter builds that `Array`,
  as it does for a concrete one, and an open length is solved from it:
  `first([7, 8])` with `fn first[T: Copy, const N: i64](arr: Array[T, N])`
  and `g([7, 8])` with `fn g[T](a: Array[T, 2])` were refused "expected
  'Array[T, N]', found 'Vec[i64]'" (design.md § List literals,
  B-2026-11-19-69).
- A compiled program on more than one worker no longer stops now and then
  with a false "deadlock: every task waits on a channel" when a task's last
  `Sender` drops while its receiver is being polled: the drop counted its
  change before the sender count fell, so the receiver could park on a
  channel already closed (B-2026-11-19-64).
- A call through `dyn Trait` to an impl method that takes a parameter or
  its receiver in a weaker mode than the trait (§4.7: borrowed where the
  trait says `own`, a shared borrow or a value where it says `mut ref`)
  gets the impl the argument as it takes it. A built program read the
  owned value as a borrow (`784` for a 3-byte `String`'s length, a
  pointer for an `i64`) or crashed, and the interpreter stopped with
  "deref of non-reference"; the table now holds a shim in the trait's
  convention (B-2026-11-19-126).
- A named value moved through a generic bound into an impl that borrows it
  (the trait takes `own`) drops at the end of the call's statement, as the
  moved receiver already did (§4.7, §7.4): `let v = e.eat(r);
  println("after");` printed `after` before `r`'s `Drop`, which ran at the
  end of the function (B-2026-11-19-127).
- A closure literal handed through a generic call (`keep(|| s.len())` with
  `fn keep[F: Fn() -> i64](f: own F) -> F`), bound by a `let` and then
  returned, captures by move as the same call returned directly does
  (core semantics §9.3): it was refused E0509, "the result borrows `s`"
  (B-2026-11-20-5).
- `for x in iter` over an owned parameter `iter: own I` with `I:
  Iterator` binds `x` as `I.Item`, the item `iter.next()` returns. It bound
  the iterator's own type `I`, so `t + x` under `where I.Item: Add[Output
  = I.Item]` was refused with "expected 'I.Item', found 'I'". An
  associated function of a projection, `I.Item.default()` under `where
  I.Item: Default` or `I.Item.zero()` under a user trait's bound, is called
  through that bound at each instance; it failed in lowering with E0516 "a
  type that failed to check is not lowered yet", and a projection no bound
  gives the function is now refused naming the bound to add
  (B-2026-11-19-15).
- `karac check` no longer refuses a method of an impl at concrete type
  arguments (`impl Pr[bool]` of `struct Pr[T] { x: T }`, or `impl Score
  for Pr[bool]`) that nothing calls yet: its body was checked with its
  fields at the struct's parameter `T`, so `self.x` was a move of a
  non-`Copy` value (E0516) and `if self.x` a view stored where its borrow
  is not kept (E0509), until a call anywhere made both go away
  (B-2026-11-19-1).
- `karac fmt` keeps a supertrait bound's arguments: `trait PartialOrd[Rhs =
  Self]: PartialEq[Rhs]` was written back as `: PartialEq`, a different
  trait (B-2026-11-19-48). A comment ending an attribute's line
  (`#[derive(Copy)] // why`) goes on its own line above the attribute; it
  moved onto the end of the item before, and two such comments in a row did
  not format to a fixed point (B-2026-11-19-47).
- `.into()` converts a `Str` (or a string literal) to a `String`, the
  `impl From[Str] for String` design.md §9 lists: `let t: String =
  s.into()` and `Err("op".into())` were refused with "no `impl From[Str]
  for String`". A library method's parameter fixes the target as a user
  method's does: `v.push("mn".into())` on a `Vec[String]`, and
  `insert`, `push_back` and `push_front`, check (B-2026-11-19-4).
- `v[a..b] = other` takes a `Vec`, an array or a list literal on the
  right, read as a slice and not moved (design.md §9 Index and
  IndexMut): `v[1..3] = [7, 8]` was refused "expected 'Slice[i64]',
  found 'Vec[i64]'" (B-2026-11-19-5).
- A list literal under a `SortedSet[T]` builds a `SortedSet`, as under a
  `Set[T]`: `let s: SortedSet[i64] = [3, 1, 2]` was refused
  (B-2026-11-19-10).
- `#[allow(deprecated)]` on an impl, a function or a method covers its own
  header: `impl Old` and `fn mk() -> Old` under the allow warned at the
  deprecated `Old` (design.md §17 Lint levels, B-2026-11-19-20).
- An early exit in a `par {}` branch cancels a later branch that is just
  going to sleep, on a program run on more than one worker. Between a
  worker taking back its task's state after a poll and putting the task
  to sleep, a cancel from another worker found the task in neither place,
  and the cancelled branch slept its whole sleep and ran on: of 400 rounds
  of a branch that returns beside one that sleeps, 16 to 63 sleepers woke
  and printed, by lane (B-2026-11-19-45).
- A `par` branch that always returns (`{ return 9; }`), bound into an
  annotated tuple (`let (a, b): (i64, i64) = par { { return 9; }, 2 }`),
  takes the annotation's element type, as an element of a sequential
  tuple does. It checked clean and then failed MIR validation on every
  lane (B-2026-11-19-24).
- `dyn Shape` in a signature above `trait Shape` names the trait, as a
  `[S: Shape]` bound there does: it was refused "`dyn Shape`: `Shape` is
  not a trait", since the trait table was filled in one walk in source
  order (B-2026-11-19-37).
- A closure in an assignment's method chain ends with the statement, as
  one under a `let` does: after `n = xs.iter().filter(|v|
  seen.contains(v)).count();`, any later move of `seen` was refused with
  E0500 "moved inside a loop", with no loop needed, and `karac fix`
  cloned `seen` at the move (B-2026-11-19-36).
- Two traits' same-named methods on one type are checked apart: each
  impl against its own trait's ceiling, and a UFCS call is charged only
  the trait it names, as design.md §9's "Effects of an ambiguous call"
  says. `impl Reader for C` (`reads(Db)`) was refused for the
  `Writer` impl's `writes(Db)`. And `Trait.m(x)` checked against an
  expected type (a function's tail, `return`, an annotated `let`) ran:
  it stopped with "call of unknown function S.go" (B-2026-11-19-14).
- Storing a closure into a field whose type carries an effect clause
  performs none of the closure's effects: `pub fn mk() ->
  EventBus[with writes(OrderDb)] { EventBus { handlers: [|e| record(e)]
  } }` no longer needs a `with writes(OrderDb)` of its own; the bus's
  type states it. A function that also calls through the bus is still
  charged the closures it stores, since a call through a bus whose
  clause names an effect variable (`EventBus[with E]`) is not charged
  the clause (B-2026-11-19-22, B-2026-11-19-38).
- A closure that writes a capture and then moves it out,
  `group.spawn(|| { agent.serve(); agent })`, takes the capture by move as
  core semantics §9.1 says: `karac check` passed it and `run` and `build`
  refused it as a move out of a borrowed place (B-2026-11-19-85).
- `#![allow(...)]`, `#![warn(...)]`, `#![deny(...)]` and `#![expect(...)]`
  before a file's first item set a lint's level for every item in the
  file, the module-level position of design.md §17; they parsed and did
  nothing. An item's own attribute overrides the file's (B-2026-11-19-52).
- `#[allow(deprecated)]` on a struct, a struct field, an enum, a variant or
  a type alias covers the deprecated types it names; the field types and
  payloads still warned (B-2026-11-19-49).
- `karac check` reports `warning[malformed_diagnostic_attribute]` for a
  `#[diagnostic::on_unimplemented]` off a trait, with an unknown field or
  placeholder, or repeated, and for a misplaced
  `#[diagnostic::do_not_recommend]`; the lint existed but nothing ran it.
  An allow on the bearing item or the file suppresses it (B-2026-11-19-51).
- `karac check` counts `.raw()` on an owned non-`Copy` distinct value as a
  move of the wrapper, as design.md § Distinct Types says: a later use
  checked clean and was refused only by `run` and `build`, with no source
  position. The error names both places, and its help says the `.raw()`
  gave the wrapper up (offering `n.clone().raw()` when the wrapper has a
  `.clone()`) instead of advising an `own` that is not there
  (B-2026-11-18-17).
- `w.n.raw()` through a bare parameter `w` is a borrow of the base, as
  `n.raw()` of a bare `n` is; it was refused as a move out of a borrowed
  place (B-2026-11-18-58).
- A match on a distinct type over a finite base is exhaustive when its arms
  cover the base's constructors: `Flag(true)` and `Flag(false)` on a
  `distinct type Flag = bool`, or each variant on a distinct enum, were
  E0205 non-exhaustive. A missing case is named with its wrapper,
  `Flag(false)` (B-2026-11-18-18).
- `#[derive(Serialize, Deserialize)]` on a distinct type writes and reads
  its base: `UserId(7)` is `7` on the wire, and a struct field of that type
  is the base's value. The derive was accepted and generated nothing, so a
  field of the type failed at run and `Json.serialize(UserId(7))` was
  "`UserId` does not implement Serialize" (design.md §9, B-2026-11-18-21).
- A local whose type a later use decides is `Copy` when the solved type
  is: `let mut x = None; x = Some(5); (x, x)`, a `[None; 3]` array, and a
  `scan` state seeded with `[None; 4]` were refused as a use after a move,
  and `karac fix` added a needless `.clone()` (B-2026-11-17-109).
- `a += b` (and `-=`, `*=`, `/=`, `%=`) on a `#[derive(Arithmetic)]` distinct
  type runs, on a local, a field, an element or through a `mut ref`; it
  passed `karac check` and then both backends refused it, and through a
  `mut ref` it was refused at check (B-2026-11-18-16).
- A generic struct's parameter left open inside a generic call in one of
  its fields (`Holder { values: Mutex.new(VecDeque.new()) }`,
  `Bag { items: Some(Vec.new()) }`) is solved by a later use, as it is for
  a field holding the value directly; it stopped with E0516 "an expression
  whose type does not lower" (B-2026-11-17-133).
- A literal used as a `for` range's bound, or printed, is not settled to
  `i64` there; it defaults only at the end of the body, as design.md §8
  says, so `let n = 100; for a in 0..n { println(a); } take_i32(n)` makes
  `n` an `i32`, where the call was refused as a narrowing (B-2026-11-18-13).
- An inline list indexed where its result's type is known takes that type:
  `let c: i32 = [0, 45, 90][k]` makes the list a `Vec[i32]`, as binding the
  list first does, where it was refused as a narrowing from `i64`
  (B-2026-11-18-12). So does a list of lists, bound or inline
  (`let g = [[1, 2], [3, 4]]; let c: i32 = g[1][0]`, B-2026-11-18-34), and
  an indexed inline list as an `if` branch takes the other branch's type
  (`if b { [0, 45, 90][k] } else { x }` with `x: i32`, B-2026-11-18-35).
- A literal lent to a `ref` or `mut ref` parameter is fixed by it, as any
  argument fixes a literal (design.md §8): `let mut best = 0;
  bump(mut best); best` with `bump(x: mut ref i32)` is an `i32`, where it
  was refused as an `i64` (B-2026-11-17-130).
- `Json.deserialize`'s errors for a sequence of the wrong length (`{"Tup":[1]}`
  into a two-field tuple variant, `[1,2,3]` into a pair) say where:
  `too few values in a variant's payload at line 1 column 10`, at the `]`
  that ended it early, as serde_json places it, or at the first value past
  the end (B-2026-11-17-74).
- Slice and array patterns follow design.md's binding rules: over a `Vec`
  or a `Slice` an element binding is a view and leaves the vector whole
  (`match v { [s, ..] => .. }` then `v.len()` compiles); a pattern over an
  owned `Array[D, N]` destructures it like a tuple, moving the bound
  elements out and dropping the rest at the array's scope end; a named rest
  over an owned array of non-`Copy` elements takes them into its
  `Array[D, K]` (B-2026-11-17-30).
- `match x {}` on a `Never` value is exhaustive and accepted
  (B-2026-11-17-31).
- `VecDeque.with_capacity(-5)` makes an empty deque, as
  `Vec.with_capacity(-5)` does; it aborted (B-2026-11-17-4).
- On `wasm_wasi` the default hasher's key is random per process (WASI
  `random_get`) and `KARAC_HASH_SEED` pins it, giving the order the same pin
  gives natively; every wasm run used one fixed key and ignored the pin.
  Natively the key now comes from `/dev/urandom` on Unix (B-2026-11-17-64).
- `karac run --example NAME` runs a project example (`examples/NAME/` with
  its own `kara.toml`) as its package, the way `karac run` does in that
  directory; it compiled `src/main.kara` alone, so 6 of the repository's 9
  project examples failed on a type from a sibling module (B-2026-11-16-282).
- `impl From[VarError] for IoError` no longer disappears beside the
  library's `From[NetError]`: `?` on `env.var` and on a socket in one
  function returning `IoError` compiles, as io.md promises (B-2026-11-17-7).
- A program's own `struct Option` or `struct Result` no longer breaks the
  library code built with it: `karac run` and `karac build` failed with an
  internal typecheck error on a `Some(..)` pattern (B-2026-11-17-37).
- `Json.deserialize` reads JSON's grammar as `Json.parse` does. A
  surrogate-pair escape (`"\ud83d\ude00"`, what Python's `json.dumps`
  writes for an emoji) reads as its one character where it was refused
  (B-2026-11-17-40). A leading zero (`[01]`), a bare fraction (`.5`), a raw
  control character in a string, `1e400` (read as infinity and written
  back as `null`), `-0` into an integer and an integer map key that is not
  the integer alone (`"01"`, `" 1"`) are refused where they were accepted
  (B-2026-11-17-41). A derived `Serialize` on a struct variant with a
  field named `s` builds (B-2026-11-17-42). `Json.serialize` writes `\b`
  and `\f` as `stringify` does, `Json.parse` puts an error at a BOM or
  other multi-byte character in column 1 past what it read, as serde_json
  does, and a bare variant name for a variant with a payload says which
  shape it expected (B-2026-11-17-43).
- `env.set` with an empty name, an `=` in the name or a NUL in either
  argument panics with `env.set: invalid variable name or value`; it
  aborted karac itself under `karac run`, and a built program died by
  SIGSEGV with its buffered output lost (B-2026-11-17-59).
- `<` on a type whose derived ordering reaches itself
  (`enum Tree { Leaf(i64), Node(Vec[Tree]) }`) overflowed the stack in
  `karac check` and every backend (B-2026-11-16-326).
- A NaN deciding a derived ordering made `<=` and `>=` true for structs,
  float tuples and `Vec`s; every comparison is now false, as `partial_cmp`
  is `None` (B-2026-11-16-327).
- `fn f() -> impl Iterator[Item = i64] { 0..3 }` was refused; the binding
  now types the witness's literals (`Item = i32` makes them `i32`)
  (B-2026-11-16-328).
- The escapes design.md §3 lists are accepted: `\'` in a string, f-string,
  `"""` string or C-string, and `\"` in a character literal, were
  `Unknown escape sequence` (B-2026-11-16-336).
- `karac fmt` keeps an FFI export's `extern "C"`, an effect's partition key
  (`writes(Db[id])`) and a loop's attributes (`#[par_order_free]`), which it
  dropped, changing the program; and it writes a C-string's non-ASCII text
  as written rather than as `\xHH` bytes (B-2026-11-16-344 to -271).
- One mistake, one error: combined string prefixes (`rf"…"`), `c'a'` and
  `r"""…"""` get a focused error; a missing `=>` in a match arm, an
  `else` with no `if`, a block missing its `}` before the next item, an
  unterminated block comment and a misplaced `//!` no longer cascade into
  further or misleading errors; a token spanning lines is reported
  where it starts; and the rename advice for `r#Async` is `r#async`, not
  the reserved `async` (B-2026-11-16-337, -262, -266, -267).
- `impl PartialEq[i64] for M { fn eq(self, other: i64) }` checks (a bare
  `Copy` parameter is no stronger than the trait's `ref Rhs`), and `m == 3`
  calls it with the value; the interpreter evaluated it as false
  (B-2026-11-17-20).

- A compiled program that printed to standard output and then announced
  its port under `KARAC_ANNOUNCE_PORT` wrote `BOUND_PORT=<n>` to stderr
  while its stdout still held what it had printed, so a harness that waited
  for the port and then read stdout saw nothing; io.md § Buffering says
  stdout is written out before anything goes to stderr (B-2026-11-16-208).
- The HTTP server answers an HTTP/1.0 request whose connection it keeps
  (`Connection: keep-alive`) with `connection: keep-alive`. The response
  said nothing, and a 1.0 client reads such a response as the last on its
  connection (B-2026-11-16-210).
- A local hides an import only inside its own scope. In a package, a
  parameter, `let`, `for`, `match` or closure binding with an imported
  name (an alias, a module, or a name two modules declare) erased the
  import from the whole file: `import a.load as ld;` beside
  `fn other(ld: i64)` made `ld()` in `main` an undefined name. The import
  now stays bound wherever no such local is in scope, and the local stays
  the local where it is (B-2026-11-16-6).
- An array literal whose elements are arrays or `Vec`s, passed where a
  `Slice[Slice[T]]` goes (`pdu([[5], be16(n)])`), views each element as a
  call argument does: it passed `karac check` and stopped at "invalid MIR:
  array element of the wrong type" (B-2026-11-16-171).
- The playground's checker, which runs without the library, accepts a
  trait default method that calls `self.req()` in an impl for one
  instantiation of a generic type (`impl Tr for Pr[i64]`), as `karac check`
  does; it erased `self` to `Pr` and reported `no method 'req' on type 'Pr'`
  (B-2026-11-15-156).
- A plain `break` or `continue` inside a labeled block (`'b: { .. }`)
  belongs to the innermost loop around it, as design.md § Loops and labels
  says; it was taken as leaving the block, and a `break` there failed every
  backend with an invalid-MIR error (B-2026-11-15-91).
- A ThreadSanitizer build (`__mir-llvm-tsan`) of a program that uses
  `Regex` links the TSan build of the regex archive,
  `libkarac_runtime_tsan_regex.a` (recipe in CLAUDE.md), or is refused
  with that recipe; it failed with a raw `undefined reference to
  karac_regex_mir` (B-2026-11-15-92).
- **A trait's default method dispatches through the trait, for the impl
  it runs in.** With `impl Tr for Pr[i64]` and `impl Tr for Pr[bool]`, a
  default `def1` calling `self.req()` called `Pr[bool]`'s `req` for every
  receiver, `Pr[i64]` and unrelated types alike, and the interpreter
  failed at run time. And a default `def2` calling `self.def1()` took the
  type's inherent `def1` over the trait's. Inside a default body `Self` is
  known only through the trait, so `self.m()` now resolves as it does in
  a generic function: the trait's method (or a supertrait's), of the
  receiver's own impl. A direct call still takes an inherent method.
- A `///` doc comment before a method's receiver (`self`, `ref self`,
  `mut ref self`, `own self`) is ignored, as design.md §3 says: it was a
  parse error calling `self` (or `ref`) a reserved keyword
  (B-2026-11-15-24). A doc comment on the parameter after the receiver
  still documents that parameter.
- `karac build --target=x86_64-unknown-linux-musl` (any `*-linux-musl`)
  makes a fully static musl binary, linking with `KARAC_LINKER`, a musl gcc
  on PATH, or clang over the musl `rustup target add` installs; with none it
  is refused with that recipe. It linked against the host's glibc into a
  binary with musl's interpreter that printed "Built" and could not run
  (B-2026-11-15-51).
- `check`'s note on items checked by no target no longer names one of a
  pair of `#[target]` twins, each of which its own target's pass checked
  (B-2026-11-15-56).
- A built program's HTTP `Response.body()`, `HttpError.body()` and a
  server's `Request.body()` of a body that is not UTF-8 is the body decoded
  with each invalid sequence replaced by U+FFFD, as under `karac run`. It
  was a `String` holding the raw bytes, and `body().chars()` aborted the
  program (B-2026-11-15-8). `Response.bytes()` returns the body as it was
  sent, which is how a program reads a binary or compressed body.
- A tuple literal of owned places passed for a tuple parameter with `ref`
  elements lends each place: `g((a[0], b[0]))` for `p: (ref i64, ref i64)`,
  and a closure's `|(x, y): (ref i64, ref i64)|`, passed check and then
  stopped the interpreter with "deref of non-reference" and crashed the
  compiled program (B-2026-11-15-22).
- On `--target=wasm_wasi`, stdout is written line by line, so a trap (such
  as the host's stack limit) keeps the lines printed before it; it lost
  all of them (B-2026-11-15-23).
- `karac run` sends an HTTP request through the same client a built program
  links, so the two agree on what a response is. A body cut short (fewer
  bytes than its `Content-Length`, a chunked body with no last chunk, a
  timeout mid-body) is an `Err` under `run` too, where it was a 200 holding
  the bytes that came (B-2026-11-14-47). A `100 Continue` ahead of the answer
  is skipped, where `run` returned the 100 with the real response as its body
  (B-2026-11-14-48).

- A redirect's `Location` is resolved as RFC 3986 says, on both backends:
  `?page=2` keeps the current path (it went to `/?page=2`), and `.` and
  `..` segments are removed, so `../login` from `/a/b/c` is `/a/login`;
  the compiled client sent `/a/b/../login` as written (B-2026-11-14-46).
- On `--target=wasm_wasi`, a call through a `dyn Trait` value reached the
  right method: the vtable's slot offsets assumed 8-byte pointers, so every
  dyn call read past its slot and trapped (B-2026-11-15-3).
- On `--target=wasm_wasi`, `a.iter().zip(b.iter()).map(...)` reads both
  references: a pair of pointers was passed as a `{ptr, ptr}` register pair
  where the MIR layout holds two 8-byte words, so the closure read zeros
  (B-2026-11-15-4).
- A wasm_wasi program that calls `std.log` links: the runtime's
  `karac_mir_log_dispatch` took its size as `usize` where the module passes
  `i64`, which wasm-ld rejects as a signature mismatch (B-2026-11-15-5).
- On `--target=wasm_wasi`, `CString.to_str()` keeps its length: the runtime
  wrote the borrowed `Str` view as two pointer-width words where the module
  reads two 8-byte words, so the view read as empty (B-2026-11-15-6).
- `VecDeque.truncate` drops the removed elements front to back, from
  index `len` on, as collections.md says and as `clear`, `retain` and
  `Vec.truncate` do; it dropped them back to front (B-2026-11-15-7).
- `x`, `X`, `o` and `b` print a negative integer narrower than 64 bits as
  its two's complement at its own width, as Rust does: `-1i8` under `x` is
  `ff` and `-2i32` is `fffffffe`, where both MIR backends printed the 64-bit
  pattern (B-2026-11-14-41).

- An index evaluates its base before its index when the base is a literal,
  as it already did for a call or a name (design.md §8.1): with `p(n)`
  printing `e{n}`, `[p(1), p(2)][p(0)]` prints `e1 e2 e0`, where it printed
  `e0 e1 e2`, and so do a `vec!` and a struct literal's field. The value was
  right; the order of output, a panic or a drop was not (B-2026-11-14-22).
- A type parameter bounded by two instances of one generic trait
  (`X: Conv[String] + Conv[f64]`) can call either: `Conv[f64].conv(x)` was
  typed by the first bound and refused with "expected 'f64', found
  'String'". A bare `x.conv()` there is ambiguous and names both
  (B-2026-11-13-47).
- The interpreter sends an array handed by value, such as a byte string
  literal in `sock.send_to(b"STOP", to)`; it stopped with "expected a
  sequence", where the compiled build sent it (B-2026-11-14-27).
- `SendError` prints "channel full" / "channel closed" through `f"{e}"`,
  `e.to_string()` and a `?` into `AnyError` on both MIR backends, as
  concurrency.md says; it printed the derived `Full(2)` / `Closed(3)`
  (B-2026-11-14-30).
- A closure that captures a struct by move and uses it only through its
  fields moves just those fields, as a borrowing capture borrows just its
  fields (core semantics §3.6, §9.1; B-2026-11-14-20). It moved the whole value: a
  later use of another field (`let f = || eat(s.a); eat(s.b);`) passed
  check and failed every run with the compiler's internal move check, and
  a returned `|| s.a.n` kept `s.b` and `s.c` alive until the closure
  dropped. A struct with a `Drop` body still moves whole.
- `parse` reports the `ParseError` its documentation gives at the edges.
  A whitespace-only input is `Empty`, as `""` is (it was `InvalidDigit`
  for an integer and `Invalid` for a float), and whitespace around a
  number no longer changes the error, so `u8.parse(" -1 ")` is
  `Underflow`. `u8.parse("-0")` and `"-00"` are `InvalidDigit`, not
  `Invalid`, which an integer never reports (B-2026-11-13-21).
- A view literal built in place at an `own` parameter moves in with what
  it borrows: `pick([t.as_str()])` with `fn pick(other: own Vec[Str])` and
  `pickv(V { s: t.as_str() })` were refused as "a reference to a temporary
  outlives its statement", though the result borrows `t`, not the literal
  (core-semantics §5.3; B-2026-11-13-81).
- A loop over `s.split(..)` may move `s` on a `return` inside it again:
  since the split iterator keeps its own `String` pattern
  (B-2026-11-13-43), its drop after the return read as a use of `s`, so
  `return Err(path)` was E0516 (apps/graph/doc_tree). A struct or enum
  with no `Drop` body of its own now reads a borrow at its drop only where
  a part's drop does (B-2026-11-13-82).
- A compiled program that ends through a foreign `exit()` writes what it
  printed first: standard output to a pipe or a file was buffered and
  lost, though the interpreter printed it (B-2026-11-13-75).
- A type written with no arguments takes its parameters' defaults when it
  has one for each: `let a: Holder = Holder { v: 3 }` with
  `struct Holder[T = i64]` was refused as `Holder` against `Holder[i64]`
  (design.md § Default generic arguments, B-2026-11-13-78).

- Workspace members share one `kara.lock` and one `dist/`, at the workspace
  root (B-2026-11-13-60). The lock is solved once over every member's
  dependencies, so two members agree on a dependency's version. Each member
  used to resolve alone and write its own `kara.lock` and `dist/`, so a member
  allowing `demo_dep = "1.0"` locked 1.5.0 while a sibling capped below 1.2
  locked 1.0.0. `karac update` in a member refreshes the root's lock, `karac
  clean` in a member removes the shared `dist/`, and `karac doc` writes a
  member's pages to `dist/doc/<member>`.
- `karac check src/x_test.kara` in a package reports the package's test
  files' errors (B-2026-11-13-42). The named test file was left out of the
  package check, so it printed "All checks passed." and exited 0. `karac fix`
  of a test file now fixes its imports.
- A where clause that bounds a projection by an operator trait gives it the
  operator: design.md §9's own `total`, `where I.Item: Add[Output =
  I.Item]` with `acc = acc + x`, was refused on every lane with "type
  'I.Item' does not implement trait Add" (also `Mul`, `Sub`, `+=`). A bare
  `where I.Item: Add` names no `Output`, which `karac fix` adds, as for
  `T: Add` (B-2026-11-13-48).
- An error on an imported name in a package's `_test.kara` names that file,
  not its sibling's (B-2026-11-13-40), and `karac fix` of a mistyped module
  in an import of a package's non-entry module rewrites the module name. It
  wrote the fix at the start of the file: `import db.conx.x;` became
  `db.conndb.conx.x;`.
- `s.split(p)`, `s.splitn(n, p)`, `s.match_indices(p)` and `s.matches(p)`
  return an iterator that borrows `s` only (core semantics §5.4), but the
  iterator kept a view of the pattern too, so dropping the pattern before
  walking it (`let it = { let p = sep(); s.split(p.as_str()) };`) read
  freed memory in a built binary. The iterators now keep their own copy of
  the pattern (B-2026-11-13-43).
- A top-level `const` names its value as an array or vector length:
  `Array[i64, SIZE]` with `const SIZE: i64 = 3;` was kept as an opaque name,
  so `[0; 3]` was refused as a mismatch with its own declared type
  (B-2026-11-13-22).
- On the MIR interpreter (`karac repl`, comptime), `i128.MIN.abs()` traps as
  integer overflow instead of returning `i128.MIN`, and `i128.abs_diff` returns
  the whole `u128` distance (`i128.MIN.abs_diff(3)` is `2^127 + 3`) instead of
  wrapping through `i128` (B-2026-11-13-24). The compiled backend was right.
- A `Slice` compared with an `Array` (or a `Vec`) of the same element
  type, `pkt[236..240] != COOKIE`, was never equal in compiled code: the
  right side was read as a slice. The interpreter was right. Compiled code
  now compares both sides as slices (B-2026-11-13-16).
- A program built for macOS keeps a frame record in every function, as
  Apple's arm64 and x86_64 ABIs require (arm64 leaf functions may skip
  theirs, as rustc's and clang's do). Compiled code saved `x29` / `rbp`
  without pointing it at its own record, so `sample`, Instruments and crash
  reports walked past every Kāra frame. `KARAC_MIR_FRAME_POINTER=0` leaves
  the records out (B-2026-11-12-10).
- A tuple, array, `Vec`, `Option` or derived-`Ord` struct holding a value
  with a hand-written `Ord` sorts, searches and keys a sorted table by that
  `Ord`, as its derived `cmp` does. `sort`, `sort_by_key`, `binary_search`,
  `is_sorted`, `SortedMap` and `SortedSet` compared the holder's fields
  directly instead, so `v.sort_by_key(|x| (Down { v: x }, 0))` sorted
  ascending under a descending `Down`, on `karac run` and in compiled
  builds alike (B-2026-11-11-60).
- A generic `a.cmp(b)` under `T: Ord` instantiated at `String` compiles; it
  was refused as "not lowered yet" (B-2026-11-10-41).
- A compiled `Pool.acquire` no longer stalls for its whole timeout when a
  value is free. On a multi-worker executor, another task could take the
  value between the call's readiness check and the call itself, and the
  losing call then slept its worker thread for the timeout (about one run in
  ten of two tasks trading one value); it now waits again. Two tasks that
  each find room no longer both create a value past `max_connections`
  (B-2026-11-11-47).
- `Semaphore.acquire` on an exhausted semaphore waits in its task for
  another task's `release`, up to its timeout, instead of failing with
  `Timeout` at once, and `release` is no longer capped at the starting
  count, so `Semaphore.new(0)` signals between tasks. Outside a task an
  exhausted `acquire` waits its whole timeout, as `Pool.acquire` does
  (B-2026-11-11-34).
- A compiled program whose tasks wait with a timeout (`Semaphore.acquire`,
  `Pool.acquire`) no longer sometimes waits that whole timeout at a group's
  end after its tasks have finished. The main thread, which alone resumes the
  code after the group, could sleep to the timeout while another worker ran
  the remaining tasks: kata 1115's differential took 62 s instead of 3 s in
  about one run in twenty (B-2026-11-11-66).
- A program that calls the HTTP client (`Client`, `http.get`, `http.post`)
  from more than one task no longer races on the client's event loop. One
  runtime was shared by every calling thread, and ThreadSanitizer reported
  races in its socket bookkeeping; each thread now has its own, and each
  request closes its connection before it returns (B-2026-11-11-1).
- A `Str` view of a parameter passed through a closure combinator and
  returned (`s.split_once("=").map(|p| p.0).unwrap_or(s)`,
  `.and_then(|t| t.strip_suffix(q))`) is accepted: the borrow check
  counted the closure, lent to `map`, as something the result borrowed,
  and refused it with E0509. A closure that lends one of the function's own
  locals into the result is still refused (B-2026-11-09-98).
- **A closure handed to a bare `f: F` parameter with `F: Fn(i64) -> i64`
  takes the bound's signature.** A bare parameter borrows, so its slot is
  `ref F`, and the bound was looked up only for a plain `F`: a closure whose
  body fixes nothing about its parameter (`ap(1, |x| x)`, `|x| { println("a");
  x }`) passed `karac check` and then stopped every backend with an invalid
  `ap[Fn(()) -> ()]`, and `|x| { let y = x; y }` was refused. A named
  function handed to such a parameter also solves what only the bound
  mentions: `app(double, 4)` over `F: Fn(i64) -> U` is a `U = i64`
  (B-2026-11-09-39).
- A closure called where it is written whose body ends in `collect()`
  (`let s: Set[i64] = (|v: ref Vec[i64]| v.iter().collect())(a);`) builds
  what the call's context decides, where it stopped at lowering with
  `UnknownParam("C")` (B-2026-11-10-18).
- `v.iter().fold(None, |acc: Option[i64], x| Some(x))` was refused with
  `Option[ref i64]`: the annotation on `acc` did not settle `fold`'s
  accumulator type before the tail was checked. It now does, and the tail
  `Some(x)` reads `x` as its value, as `let o: Option[i64] = Some(x);`
  does, printing `Some(3)` (B-2026-11-09-36).
- `let f = |x, n| x + n; println(f(1, 2));` was refused at the operator,
  "type '?T0' does not implement trait Add", before the call that types
  `x` and `n` was seen. An operator on closure parameters nothing has
  typed yet now waits for the later use design.md § Closures lets type
  them, and prints 3; a parameter no use types gets the closure message,
  "cannot infer closure parameter type", alone (B-2026-11-10-8).
- `while let Some(x) = it.find(|x| x < 5) { .. }` over `v.iter()`, and
  the same with `Peekable.next_if` or a `find` in a `for` body, was refused
  E0516: the iterator, given `mut ref`, was taken to keep the reference to
  the closure passed to it, so the next iteration's closure conflicted. A
  value whose type has no place for a closure now keeps only what the
  closure holds (B-2026-11-10-24).
- A tuple literal's numbers were fixed as `i64` where they were written:
  `let t = (0, 0); let (d, u) = t; take_i32(d)` and a Dijkstra that
  pushes `(0, 0)` into a `PriorityQueue` and returns the popped distance
  from an `i32` function were refused as narrowing. A tuple of literals is
  literals now, open in a `let` and in a push until a use fixes them, as a
  bare literal is (B-2026-11-10-40).
- `let x = if c { 1 } else { 0 }; take_i32(x)` was refused as narrowing,
  as were a `match` and a block of literals bound the same way and kata
  1118's `let feb = if leap { 29 } else { 28 }` returned from an `i32`
  function. A join of literals is a literal now, in a `let` and as a list
  element, open until a use fixes it. Beside a type that widens into the
  default (`rods[i] |= bit` over `[u8; 10]`) it keeps `i64`, as a bare
  literal does, and the refusal now names the binding and offers its
  annotation (B-2026-11-10-49).
- `let bit = 4; rods[i] |= bit` over a `u8` array was refused as narrowing
  an `i64`, and `karac fix` declared `bit: u8`. A compound assignment
  into a target whose type is fixed is an assignment to it, so an open
  literal operand takes the target's type, as `rods[i] = bit` does (kata
  2103). `let mut b = 0; b += y` is unchanged: there the target is the
  open binding.
- An unknown method in a `let` initializer,
  `let lines: Vec[Str] = text.trim_end_matches('\n').split("\n").collect();`,
  was followed by "a reference to a temporary outlives its statement" at
  the same span. A value already refused inside is not reported again for
  its temporaries (B-2026-11-10-48).
- Rust's `let local = [127u8, 0, 0, 1];` passed to an `Array[u8, 4]`
  parameter was refused at each use with no fix. Each refusal now says
  the binding is a `Vec` because a list literal with no expected type is
  one, and when it only ever holds that literal of the parameter's length
  `karac fix` declares it `local: Array[u8, 4]` (B-2026-11-10-47).
- Rust's `use std::iter::Peekable; use std::str::Chars;` with a parameter
  `&mut Peekable<Chars>` stopped `karac fix` at `std.iter has no item
  Peekable` and `unknown module std.str`. An import of `std::iter`'s or
  `std::str`'s prelude types is deleted like a collections one, `Chars`
  and `CharIndices` are renamed `StrChars` and `StrCharIndices`, and
  `Peekable[StrChars]` is refused with its item filled in,
  `Peekable[StrChars, char]`, as the fix. docs/library/iterators.md now
  gives `peekable`'s result as `Peekable[Self, Self.Item]`
  (B-2026-11-10-35).
- An `if` or `match` of literals as an element of a list or tuple literal
  was typed `i64` where it was written, so `let v: Vec[i32] = [1, if b
  { 2 } else { 3 }];` and `let t: (i32, i32) = (1, if b { 2 } else { 3 });`
  were refused as narrowing. Such an element is a literal now, typed by its
  slot, with every branch range-checked (B-2026-11-11-38).
- `let v: Vec[i32] = [0].into_iter().chain([1, 2].into_iter()).collect();`
  was refused as `C: FromIterator[i64]`. A list literal iterated where it
  is written keeps its number literals open, as a `let` of one does, for
  the chain's end to fix. The same chain with a `scan` on one side built a
  `Vec[i32]` from `i64` items when the `scan`'s state literal had settled
  first (garbage compiled, an AddressSanitizer abort); it is refused now,
  with the `scan` state's `0i32` fix offered through the `chain`
  (B-2026-11-11-41).
- `for x in it` over an owned parameter `it: own I` with `I:
  Iterator[Item = i64]` typed `x` as `I`, so `x.abs()` and `let y: i64 = x`
  were refused. It yields the bound's item now. A `T` that only the bound's
  equation names (`fn show[T: Display, I: Iterator[Item = T]](it: own I)`)
  is solved at the call from the iterator's item, where it was refused as
  `I.Item = T` not satisfied (B-2026-11-13-18).
- A `par for` whose body's value is a tuple, written in place or returned
  by a call, was refused with the internal "an expression with no recorded
  type is not lowered yet" (B-2026-11-13-4).
- A `par` or `par for` calling an un-annotated `let f = mk();` was refused
  as a conflict through "`unknown (a call through a value)`" even when
  `mk`'s return type declares `with ()`. The `let` takes that clause now,
  as an annotated one does (B-2026-11-13-19).
- A list literal compared with `==` or `!=` was typed `Vec` on its own, so
  `m != [75u8, 82u8, 69u8, 67u8]` with `m: Array[u8, 4]` was refused as
  "cannot compare 'Array[u8, 4]' and 'Vec[u8]'", as were `s == [1, 2]`
  with `s: Set[i64]` and `v == [1, 2]` with `v: Vec[i32]`. The other
  operand is the literal's expected type, as it is for a number literal,
  in either order (design.md § Collection literals, B-2026-11-13-2).
- `self` in a generic `impl[R] Wrap[R]` was typed `Wrap` without its
  arguments, so `helper(self)` with `fn helper[R](w: ref Wrap[R])` was
  refused "expected 'Wrap[R]', found 'Wrap'", and in a library `impl[R]
  BufReader[R]` a call of the native `read` on `self` was refused by the MIR
  builder as having no resolved callee. As a generic call's argument and as
  a method's receiver, `self` is now the impl's `Wrap[R]`
  (B-2026-11-11-62).
- A `scan` whose state starts at an unsuffixed literal settled the state
  to `i64` at the closure's first read of it, so kata 1118's Rust shape
  `[0].into_iter().chain(lengths.iter().scan(0, |total, d| { let total =
  total + d; Some((total, total)) })).collect()` into a `Vec[i32]`, with
  `lengths` a literal list, was refused. A literal at a generic parameter
  now stays open when the call's result carries that parameter as a type
  argument (the `IterScan` a `scan` returns), through the closure and any
  further adapters, until the `collect` fixes the state, the items and
  `lengths` together (design.md §8 Literals, B-2026-11-11-61). Beside items
  of an already fixed type, the state keeps the default as before, with
  its `0i32` fix.
- LeetCode's `class H2O` written `struct H2O` is Const class (CN-1, CN-4)
  and was refused with only "consider renaming to `H2o`". A private
  `struct` or `enum` with such a name now gets that rename as one fix over
  every use of the name in the file, withheld when an f-string's hole
  names it (B-2026-11-11-35).
- `karac run` read a reset TCP connection as an end of stream (`Ok(0)`),
  and a connected `UdpSocket`'s `recv` after its datagram was refused
  waited out its read timeout (`TimedOut`). The interpreter peeks a socket
  to learn when a waiting read can go on, and the peek took the socket's
  pending error; the read now reports it, `os error 104` and `connection
  refused`, as a compiled build does (B-2026-11-10-15).
- `let v: Vec[Str] = ["a", "b"].to_vec();` was refused as a reference to
  a temporary (the array literal) outliving its statement, in the check
  and again in MIR borrowck; the `Vec` copies the elements and carries
  only what they borrow (B-2026-11-09-50).
- `let v = it.collect();` whose target a later use decides, such as
  passing `v` to a `Vec[T]` parameter, checked clean and then stopped at
  lowering with "the method call `.collect` with no resolved callee"; it now
  builds the parameter's type, and an item type that collection cannot hold
  is the same `FromIterator` error an annotated binding gets
  (B-2026-11-09-56).
- A closure whose body ends in `collect()` builds what its uses decide
  (`take(to32(a))` with `take(v: Vec[i32])`), where it stopped at lowering
  with `UnsolvedParam("C")` (B-2026-11-09-40).
- A program's own `struct Entry` (a cache's entry) kept none of its own
  methods: every call on it went to the map entry's dispatch and was
  "no method ... on type 'Entry'". Only the map entry's `or_insert`,
  `or_insert_with`, `and_modify` and `or_default` go there now
  (B-2026-11-09-93).
- Under a `FileSystem` override, a compiled `File.open`, `File.create` or
  `OpenOptions.open` of a `String` path built at run time handed the
  fake's `open` a garbage path (the `String`'s address read as a `Str`),
  so a state file saved through a fake was not found again; a literal
  path worked (B-2026-11-09-71).
- An HTTP request past its `timeout` failed in `karac run` with ureq's
  "Network Error: Network Error: Error encountered in the status line:
  timed out reading response", without the URL; it now says
  `<url>: request timed out after <ms> ms`, as a compiled program does
  (B-2026-11-09-69).
- A `let` inside a block no longer outlives it for the `let mut` rule: `let
  mut q = 7; if c { let q = 3; } q = 8;` was refused as a write to the inner,
  immutable `q` (B-2026-11-09-99).
- String literals in `[..].to_vec()` take the `Str` a `Vec[Str]` (or
  `Vec[(Str, T)]`) parameter wants; `total(["a", "b"].to_vec())` was
  refused as a `Vec[String]` (B-2026-11-09-49).
- Eleven library error types did not implement `Display` and `Error`
  (design.md §10 says every one does): `Utf8Error`, `NulError`,
  `NetError` (and its alias `TcpError`), `TlsError`, `HttpError`, `RegexError`,
  `CliError`, `ChannelError`, `SemaphoreError`, `DiscriminantError` and
  `AlreadySetError`. `String.from_utf8(b)?` in a function returning
  `Result[T, AnyError]` was refused, and `f"{e}"` printed the variant's
  name. Each now reads as a short phrase (`invalid UTF-8 byte`, `os error
  5`) (B-2026-11-09-54).
- A program that declares its own `Response` to send headers (io.md §
  HTTP server) gets it back from the HTTP client too, and the compiled
  client wrote only the library's two fields there: the program's
  `headers` was left unwritten and its drop freed a garbage pointer
  (`free(): invalid pointer` or a segfault, where the interpreter printed
  the right answer), and a declaration in another field order read the
  status from the body. Both backends now fill the fields by name, and
  `headers` holds the response's headers (B-2026-11-09-34).
- `Clone.clone(x)` is the call `x.clone()` (design.md § Method
  Resolution). `karac check` typed it as an error without a diagnostic, and
  `karac run` and `build` then refused the program with "a type that failed
  to check is not lowered yet" (B-2026-11-09-32).
- Raw pointers reach a non-`Copy` element: `ptr.mut(xs[i])` takes its
  address without moving it, `p.read()` copies the bits out and `p.write(v)`
  stores without dropping, as design.md § Raw pointers now says. The first
  was refused as a move out of the collection, the second as a move out of
  a borrowed place, and the MIR interpreter stopped at the third
  (B-2026-11-09-20).
- `T.from(x)` under `T: From[X]` and `T.try_from(x)` under `T: TryFrom[X]`
  call the instance's conversion: the library's `From` and `TryFrom` now
  declare `from` and `try_from` as design.md § Conversion traits writes
  them, and were refused with "a type that failed to check is not lowered
  yet". `impl From for Out { fn from(a: A) }` still reads as `From[A]`
  (B-2026-11-09-4).
- Inside `fn fresh[T: Default]() -> T { T.default() }`, `T` is the
  instance's type also where the program declares a `struct T`: the call
  went to the struct's `default` at every instance, so `let u: U = fresh()`
  built a `T` (B-2026-11-09-3). A local of the name wins the same way: the
  library derives' own `comptime T: Type` parameter made `#[derive(Serialize,
  Deserialize)]` on a program's `struct T` fail with an internal error, and
  `Json.deserialize` read any type as the program's `T` (B-2026-11-08-78).
- `#[derive(Serialize, Deserialize)]` writes a tuple field or payload as a
  sequence, `[1,true]` in JSON, and reads it back from one of exactly its
  length (design.md § Serialize and Deserialize). It passed `karac check`
  and failed every run lane in MIR; a tuple inside another type
  (`Vec[(A, B)]`) is now refused at check, naming the field
  (B-2026-11-08-78).
- A missing field in `Json.deserialize` is named by its key in the input,
  `missing field `userName`` for a field renamed `userName`, not by its Kāra
  name (B-2026-11-08-80).
- A binding moved inside a `let … else` else block and moved again after
  the `let … else` is accepted: the else block diverges, so the two moves
  are on different paths. It was refused as a use after move, and `karac
  fix` wrote a needless `.clone()` at the later move (B-2026-11-09-16).
- The element literal of `let cnt = [0; 26];` and `let ans = Vec.filled(n,
  0);` is fixed by where the collection goes, as a scalar's is (design.md
  §8 Literals): returned as an `Array[i32, 26]`, or handed to a
  `mut ref Vec[i32]` parameter, it is an `i32`. Both were refused as
  `Array[i64, 26]` / `Vec[i64]`. Where an operator left the element at
  `i64` first, returning the collection whole names the binding and
  `karac fix` writes the literal `0i32`, as for an element read
  (B-2026-11-08-57).
- A constant computed from another constant matches as a pattern:
  `const BB: i64 = AA + 1;` then `match x { BB => .. }` was refused with
  "this range pattern bound is not lowered yet", though a constant in a
  pattern is its value (design.md § Pattern matching, B-2026-11-08-63).
- **A method returning `Self` in an impl of a `shared struct` is the
  handle type at its call.** `let y: Node = Node.new(2);` was refused
  "expected 'Node', found 'Node'" (B-2026-11-08-70).

- **A slice local may be bound to its own sub-slice.** `rest = rest[1..]`
  on a `Slice[T]` local was refused with E0516, as if the sub-slice
  borrowed the local; it borrows what the slice borrows, as the `Str` twin
  already did (core semantics §5.2; B-2026-11-08-66). A body that writes
  through a `mut Slice` keeps the stricter reading.
- **`entry(k).or_insert(v)` stores `v` at the map's value type.** A
  literal default on a map whose value is narrower than `i64`
  (`cnt.entry(p).or_insert(0)` over a `Map[(i32, i32), i32]`) was built as
  an `i64`, and the compiled program wrote 8 bytes into the 4-byte value:
  AddressSanitizer's stack-buffer-overflow. The interpreter's answer was
  right (B-2026-11-08-69).
- **A negated float literal is an `f32` method's argument.**
  `h.copysign(-1.0)`, `pow`, `hypot` and `atan2` on an `f32` refused the
  `-1.0` as an `f64`; a bare `1.0` was accepted (B-2026-11-07-18).
- **Parsing or splitting a borrowed string inside a `par {}` branch is
  accepted.** The effect checker did not know the text library's natives
  (`str` methods), read them as an unknown effect, and refused the branches
  as conflicting (B-2026-11-07-36).
- **A string literal inside `Some(..)`, `Ok(..)`, `Err(..)` or a tuple
  compares with an `Option[Str]`** (or a `Result` or tuple of `Str`):
  `name == Some("bob")` was refused with a type mismatch (B-2026-11-07-54).
- **A method called straight on a constant reads it at its declared type.**
  With `const CC: u8 = 200;`, `CC.leading_zeros()` gave 56 (the `i64`
  count) and a `u64` or `i128` constant past `i64` printed through
  `to_string()` as a negative number; `let v = CC;` and `println(CC)` were
  already right (B-2026-11-07-56).
- **A later use fixes a const parameter only the result names** (design.md
  § Const generic parameters). `let b = zeros(); let c: Array[i64, 4] = b;`
  over `fn zeros[const N: i64]() -> Array[i64, N]` was refused at the first
  `let`; an argument, a struct field or the caller's own `Array[i64, M]`
  fixes it too. One nothing fixes is refused at the call once the body has
  been checked (B-2026-11-07-9).
- **A value assigned to a binding, or a generic call's argument, fixes the
  binding's literal.** `let mut b = 0; b = y;` and `max(b, y)` with
  `y: i32` made `b` an `i64`, and a function returning `i32` then refused
  it as a narrowing (B-2026-11-07-57).
- **A binding used as an element of a number collection literal takes its
  element type.** `let p = 0; let v: Vec[i32] = [p, 1];` and
  `out.push([prev, pos])` into a `Vec[Vec[i32]]` made `p` and `prev` an
  `i64` and refused them as a narrowing (B-2026-11-08-21).
- **A borrowed number passed for a wider parameter is read, then widened.**
  `take(x)` with `x: ref u8` from a slice iterator and `take(x: i64)`
  passed the reference's address in a compiled program and stopped the
  interpreter on `Add on Int and Ref`; it now adds the value
  (B-2026-11-08-31).
- **A number, `char` or `bool` literal inside `Some(..)`, `Ok(..)` or a
  tuple compares with the other side's element type.** `m.get(k) ==
  Some(3)` over a `Map[String, i64]`, `v.first() == Some('a')`, and
  `o == Some(4)` with `o: Option[i32]` were refused as mismatches; only a
  string literal was promoted (B-2026-11-08-22).
- **A part destructured out of a slice read no longer holds the slice
  borrowed.** `let (at, _) = v[i..j].iter().enumerate().min_by_key(..).unwrap();
  v.remove(at);` was refused as a mutation of `v` while borrowed, though
  `at` is an owned `i64`; a part that is still a borrow keeps the slice
  borrowed as before (B-2026-11-08-12).
- **`split_whitespace()` and `split(sep)` walk from both ends**, so
  `s.split_whitespace().rev()` gives the words last first and
  `s.split(",").rev()` the forward pieces in reverse; both were refused with
  "no method 'rev'" (B-2026-11-08-15).
- **A literal argument of a generic call takes the type of its result.**
  `v.iter().skip(1).fold(0, |x, _| x + 1)` returned as an `i32` was refused
  as an `i64`, while `v.iter().fold(0, ..)` was accepted (B-2026-11-08-44).
- **An `isize` or `usize` operand beside a wider type compiles.**
  `fn f(i: isize, k: i64) -> i64 { i - k }` passed `karac check` and then
  failed with "invalid MIR: binary operands of different types isize and
  i64"; the `isize` now widens, as does a `usize` beside a `u64`
  (B-2026-11-08-48).
- **`collect()` into a `Result[C, E]` types a closure's `Ok(..)`.**
  `let m: Result[Vec[i64], String] = xs.iter().map(|p| Ok(p.len())).collect();`
  was refused as "cannot infer type parameter 'E'", with advice to annotate
  a binding the closure does not have; the collect's `E` now reaches it
  (B-2026-11-08-23).
- **A package that declares several `[build] targets` is checked per target
  by the check a one-target package gets.** `s.split(" ").count()` was
  refused there as "no method 'count' on type 'Vec'", findings came without
  snippets and repeated under each target; now a finding every target makes
  is reported once under "all targets", as for a file (B-2026-11-08-38).
- **The playground runs exactly what `karac check` accepts.**
  `karac::run_playground` ran its own older checks, so a bare `for` that
  moves its elements out ran there (E0515 on the command line and in the
  editor), and an atomic operation without the deprecated `MemoryOrdering`
  argument was refused. The book's chapter 14 atomics example drops the
  orderings (B-2026-11-08-40).
- **A `collect()` passed to a `mut ref` parameter is lent as a
  temporary.** `total(mut v.iter().map(f).collect())` was handed over as if
  the collection were the reference: the interpreter stopped on `deref of
  non-reference` and a compiled binary segfaulted. The collection now lives
  to the end of the statement and is dropped there (core-semantics §5.5,
  B-2026-11-08-43).
- **A generic trait implemented twice is called by naming its arguments.**
  With `impl Conv[String] for N` and `impl Conv[f64] for N`,
  `Conv[String].conv(n)` was refused ("no method 'conv' on `Conv[…]`", plus
  a spurious move of `n`), and the ambiguity diagnostic for `n.conv()`
  suggested `Conv.conv(N)` twice, a form that is itself ambiguous. The
  qualified form now picks that instance's impl, and the diagnostic lists
  `Conv[String].conv(N)` and `Conv[f64].conv(N)` (design.md §9 UFCS,
  B-2026-11-08-77).
- **`karac run --interp prog | head -1` stops when `head` does**, with
  status 141, as the JIT and a built binary do (io.md): the interpreter
  ignored the closed pipe, ran every remaining iteration and exited 0
  (B-2026-11-08-28).
- **`IoError` and `VarError` display as phrases** (io.md § Errors):
  `f"lgrep: nope: {e}"` prints `lgrep: nope: not found`, not `NotFound`, and
  `fn main() -> Result[(), IoError]` exits with `Error: not found`.
  `VarError` reads `environment variable not found`. Both now derive
  `Debug`, so `dbg(IoError.NotFound)` shows the variant where it was refused.
  `AllocError`'s exit from `main` printed its variant too and now prints its
  phrase (B-2026-11-08-30).
- **A map's inserted literals take the types a later use gives them**, as a
  `Vec`'s pushes do: `let mut d = SortedMap.new(); d.insert(1, 2);
  m(d);` into `d: SortedMap[i32, i64]` was refused as 'found
  SortedMap[i64, i64]' (design.md §8, B-2026-11-08-42).
- **A closure returning `Some((Vec.new(), x))` solves the callee's type
  parameters.** `step(v, |seen| Some((Vec.new(), seen.len())))` over
  `g: Fn(S) -> Option[(S, O)]`, and the same `scan` state reset, were refused
  as "cannot infer type parameter 'O'" (B-2026-11-08-58).
- **A type that implements both `Iterable` and `IntoIterator` is borrowed
  by a bare `for`**, as `Vec` is (design.md § `Iterator` and `Iterable`): it
  was refused as "implements `IntoIterator` but not `Iterator`"
  (B-2026-11-08-76).
- **A range of bare literals takes the type its use gives it.**
  `fn f() -> Vec[i32] { (1..=5).collect() }`, and the same through
  `filter` and `map`, into a `Set[u8]` or an `i32` sum, were refused as
  "`C: FromIterator[i64]` is not satisfied"; the range now stays open until
  the collect fixes it, as a lone literal does (design.md § Type inference,
  B-2026-11-08-86). A lookup's needle fixes a literal as any argument does,
  so `seen.contains(x)` on a `Set[i32]` or a `Vec[i32]` takes an
  unannotated `let x = 3` (or a range's item) as `i32`.
- **A list literal's numbers take the type its binding's use gives them.**
  `let mut v = [0, 0]; g(mut v)` into `mut ref Vec[i32]`, and `[0, 7]` into a
  `Vec[i32]` argument, were refused as 'found Vec[i64]' (design.md §8,
  B-2026-11-08-88).

- A view of a constant lent as a place (`for (d, name) in MX.iter()`, a
  `Str` kept from it or from a function given it) borrows nothing, as core
  semantics §5.3 says: the constant lives in a static rather than in a
  temporary of the statement, which such a view was refused for outliving
  (B-2026-11-15-14). A binding of a loop item destructured through its
  `Option` (`for (n, _) in arr.iter()`, then `kept.push(n)`) no longer keeps
  the loop's item borrowed, as one bound from a reference held directly did
  not (B-2026-11-15-15).
- The interpreter's UDP `recv_from` on Windows: a datagram longer than the
  1-byte readiness peek is ready (Winsock reports `WSAEMSGSIZE` where Linux
  truncates), so the receive reads it instead of failing.
- `Err("unknown fid".into())`, `Ok(..)` and `Some(..)` of a `.into()` take
  the conversion from their slot, as a `let` annotation does, and
  `"text".into()` takes an `impl From[Str]` (Rust's `From<&str>`); both were
  refused as having no target (B-2026-11-15-72).
- `Mutex[T]` has `into_inner(own self) -> T`, and both backends lower it for
  any `T`: the LLVM backend crashed on a struct, and the interpreter refused
  the mutex passed by value (B-2026-11-15-75).
- An iterator chain over an `Array` constant returned from a function
  (`MX.iter().filter(..).map(|m| (m.1, m.2)).collect()`) borrows nothing:
  `MX.iter()` parses as a path call, which built the constant in a temporary
  that the result was then refused for borrowing. A `ref self` method now
  lends the constant from its static (B-2026-11-15-120).
- kara-lsp: signature help inside `println(..)` showed the buffer's first
  function (B-2026-11-15-121), and now also works on a call inside an
  f-string's `{..}` (B-2026-11-15-125). Renaming a struct field renames its
  accesses (`p.x`, `self.x`) and its literal and pattern fields, where a
  shorthand `P { x }` becomes `P { z: x }`, and renaming a local a shorthand
  names writes `P { x: w }` (B-2026-11-15-122). Rename refuses a keyword or a
  non-name with an error that says why (B-2026-11-15-123). References give
  the name alone, not a struct literal's or a declaration's whole range
  (B-2026-11-15-124).
- A `filter` predicate's capture no longer counts as borrowed by what the
  chain collects: `self.options.iter().filter(|(n, _)| *n == num).map(..)
  .collect()` returned as `Vec[ref Vec[u8]]` was refused as borrowing the
  parameter `num` (B-2026-11-15-154). A function erased to `Fn(..) -> bool`
  hands back none of its captures, so a result with no place for a closure
  does not hold them; the adaptor itself still does.

### Performance

- A `match` on an enum's variants compiles to one jump table. Each arm,
  and each alternative of an or-pattern, used to test the discriminant on
  its own, and LLVM merged that chain only in part: rv32's `execute` tested
  its first four ops one by one, then two ranges for its or-pattern arms,
  and only then jumped through a table, and its `alu` stayed out of line.
  The emulator's 120M-instruction bench ran in 1.28 s rather than 1.46 s
  (median of 7, plain build), with 15% fewer instructions
  (B-2026-12-03-13).
- `karac check` no longer slows with the cube of the number of borrowing
  loops in one function. 800 blocks that each run a
  `for (i, m) in s.match_indices(",")` loop took 36 s and now take 0.7 s
  (3200 take 4.5 s). The borrow check's dataflow visits blocks in reverse
  postorder, so each loop settles before the code after it is visited, and
  the move check keeps its initialization states as bits (B-2026-11-27-71).
- A loop that moves a vector's elements one place along from a place the
  same vector was just indexed at (`let x = p[at]; let mut i = at; while
  i > 0 { p[i] = p[i - 1]; i -= 1; }`) checks no index against the length
  inside the loop, and compiles to one `memmove`: kata 1409's bench went
  from 0.088 s to 0.054 s (B-2026-11-26-79).
- A compiled `SortedMap` or `SortedSet` with `i64` keys past 16 KiB of
  entries finds a key about twice as fast and inserts a new one about 1.5
  times as fast. Its searches halve with a select rather than a branch,
  which mispredicted on about half the steps, and each inner node keeps
  its children's first keys in place rather than reading them from each
  child's leftmost leaf. A run of rising or falling keys takes a branch at
  each node's ends first. Inserting 10^5 random keys 100 times takes 1.0 s,
  down from 1.5 s, level with Rust's `BTreeMap`; a program of 10^7 lookups takes 0.55 s,
  down from 1.3 s; and 4 million rising keys take 0.09 s, down from
  0.14 s (B-2026-11-25-31).
- A compiled `rotate_left` / `rotate_right` on a `Vec`, a part of one or
  an array moves each element once: the short side goes through a buffer
  and the rest moves with one `memmove`, as Rust's rotate does, where the
  library's three reversals of bounds-checked swaps moved each element
  about four times. Kata 1409's bench (`p[..=at].rotate_right(1)` per
  query) runs in 0.055 s, down from 0.124 s, against Rust's 0.038 s
  (B-2026-11-26-7).
- A compiled `SortedMap` or `SortedSet` past 16 KiB of entries inserts a
  key about 1.7 times as fast. An insert of a key a lookup has just
  missed (`m.insert(k, v)`, `*m.entry(k).or_insert(0) += 1`) takes the
  place in the tree that the lookup found rather than search again,
  `entry(k).or_insert` reads the new entry by the index the insert hands
  back rather than look it up a third time, and `i64` keys are compared
  in place with no call per comparison. 100 rounds of 10^5 random keys
  take 1.5 s rather than 2.6 s with `insert` and 1.6 s rather than 3.6 s
  with `entry(k).or_insert(0)`, against 1.0 s for Rust's `BTreeMap`; kata
  1296's bench runs 1.2 times Rust rather than 2 (B-2026-11-24-41).
- `v.windows(k)` and `v.chunks(k)` on a `Vec` or a `Slice`, walked where
  they are written (`.into_iter()` straight after the call, or a `for` over
  it), cut each run as it is reached instead of collecting a
  `Vec[Slice[T]]` first, and each window's length is then plainly `k`, so
  `w[0]` and `w[1]` are not bounds-checked. Kata 1752's bench runs 0.80G
  instructions rather than 1.96G, under Rust's 0.86G; the same count as a
  `for` loop is 1.02G rather than 1.82G. A stored `windows(k)` is still
  the `Vec` (B-2026-11-20-109).
- `v.into_iter()` no longer copies the vector into a second one on its
  first `next`: it walks a cursor over the vector it took, as Rust's
  `vec::IntoIter` does, reading each element out in place, so the first
  `next` costs what any other does. Kata 1752's bench
  (`nums.windows(2).into_iter().filter(..).count()` over 500,000 arrays)
  runs 1.96G instructions rather than 3.35G, about 165 ms rather than 260,
  the same as the chain over `.iter()`. `drain(..)` and a `Map` or `Set`'s
  `into_iter` take the same path (B-2026-11-24-32, B-2026-11-20-109).
- On the MIR interpreter (`karac repl`, comptime, `--interp`), an insert
  into a `SortedMap` or `SortedSet` no longer shifts every later entry: the
  table keeps its key order in a chunked index of slots. 10^5 inserts in
  falling order take 1.6 s rather than 15 s (kata 2364), and 4×10^5 random
  inserts 4.3 s rather than 313 s; iteration and drops stay in key order
  (B-2026-11-21-50).
- On the MIR interpreter, `String.bytes()` keeps one snapshot per String,
  reused while the text is unchanged and freed with the String. Each call
  used to copy the text into a snapshot that only a sweep between calls
  back into Kāra could free, so work done inside `map` closures grew
  without bound: kata 2416's iter arm was killed past 5 GB and now runs in
  76 MB (B-2026-11-21-51).
- An `Atomic` or `Mutex` field that is not `mut`, in a `sync` or `shared`
  struct, no longer takes a run-time borrow flag: its methods take a
  borrowed `self`, so the flag could never trip, and each access through a
  handle paid an acquire and a release. A loop bumping a `sync` struct's
  `Atomic` 30M times (locking its `Mutex` every eighth) runs in about 810 ms
  rather than 970; `karac explain` shows the fields unflagged
  (B-2026-11-24-27).
- `karac check` of a program with a comptime-backed derive (`Serialize`,
  `Deserialize`) is a third faster: the library's bodies are
  type-checked once, in the derive's evaluation, where they were checked
  three times. A three-line file with one derive: 671 ms to 432 ms; the
  `flag_eval` app: 1062 ms to 727 ms. In an editor, a re-check after an edit
  that changes no type skips the evaluation (about half of what remains): a
  library derive's answer for a type is kept for the process
  (B-2026-11-22-40).
- A `substring` or `s[a..b]` whose `String` is only lent and dropped, such as
  `w.push_str("abcde".substring(k, k + 1))`, views the bytes of its text
  rather than copying them, when that text is a constant, a shared reference
  argument, or a local nothing changes while the cut is live: the row's
  500,500-word loop went from 93 to 38 ms and 3.35M to 601k allocations
  (B-2026-11-21-7). `KARAC_MIR_CUT_VIEW=0` copies every cut.

- A recursive call whose argument a branch decides (`visit(-1)` where a
  child index is -1) is split at that branch and folds once inlined, and a
  `ref` parameter whose bytes a shared borrow freezes (a `Vec` header) is
  marked `readonly`, so a caller's loads survive a recursive call. Kata 404
  runs in 1.05x checked Rust's time on x86, down from 1.30x; over 151 kata
  benches the instruction geomean is 0.994, at worst 1.035x
  (B-2026-11-09-22).
- `karac build`'s auto-parallel cost gate counts a loop of at least a
  million known trips as nested work, and so a call that gives a callee's
  parameter-bounded loop a known count of at least a million: two such
  statements in a row run as tasks. Its verdict is keyed by the function a
  provider copy was made from, which the build lowers, and the tasks carry
  the statements' source positions, so a provider write inside them is
  carried into the task. A program that writes its work as `process(WORK)`
  with `const WORK = 1000000` over three providers ran in order; it now
  runs in 0.018 s rather than 0.049 s, the same as a written `par { }`
  (B-2026-11-17-72). `KARAC_AUTO_PAR=0` builds exactly as before.
- An array literal whose elements are all constants (`const MOVES:
  Array[(i64, i64), 8] = [...]` at its use) is copied from a constant
  global rather than stored element by element, and a loop of at most
  eight trips that reads such a table by its index is unrolled in full
  whatever it calls, so each trip reads constants. A `VecDeque.push_back`
  whose ring is full hands the runtime a copy of the element, so the
  element itself stays in registers on the in-line path. Kata 1197's
  knight-move search went from 1.49x checked Rust's instructions to 1.02x
  (1.03x its wall time on x86); over the 1,215 kata benches, 70 build
  differently, none prints differently, instructions fall by up to 0.69x
  (1197) and 0.78x (808), and the worst is 1.001x
  (B-2026-11-18-39). `KARAC_MIR_CONST_ARRAYS=0` turns the first two off.
- A hashed `Map` or `Set` insert and removal cost fewer instructions: the
  runtime's insert and removal are in line in their entry points, a
  two-word entry is moved out as one value rather than through `memcpy`,
  a removal finds a power-of-two entry's slot by a shift, and growth and
  rebuilds are out of line. Kata 220 went from 11.71G instructions to
  11.11G (B-2026-11-17-134). A removal by a scalar key frees the index
  cell the in-line probe found rather than probing for it again: kata 220
  to 10.30G, 146 0.94x, 340 0.95x, 349 0.96x; of the 1,215 kata benches 9
  build differently, all faster, none printing differently. A table that
  loses and gains scattered keys rebuilds its index once more than a
  sixteenth of its cells are deleted markers: a window of random keys had
  let them fill a third to two thirds of the index, so a lookup that
  missed walked about two groups and its last branch went wrong one time
  in three. Kata 220 runs 0.78 s against 1.08 s (checked Rust 0.86 s,
  single-threaded, x86) and 9.70G instructions; lru_cache 0.92x, lfu_cache
  0.98x; over the 27 kata benches that remove from a `Map` or `Set`, the
  geomean is 0.995x, the worst 1.012x, and none prints differently.
- A read-only walk over a `shared` value's `mut` vector field
  (`for child in node.children.iter()`) in a body that writes nothing
  through a `shared` handle checks the field's borrow flag once instead of
  taking and giving it back in the runtime's table at every node: kata
  1516's subtree search went from 1.89x Rust's wall time to 1.02x
  (B-2026-11-16-241). A handle bound out of a borrowed node's `mut` field
  (`match n.left { Some(c) => .. }`) counts nothing in such a body, and a
  `mut ref` parameter that can hold no handle (a `mut ref i64`) no longer
  keeps every count: kata 298's tree walk now executes Rust's instruction
  count (B-2026-11-16-242).
- A `Map` or `Set` that loses and gains keys in turn (a sliding window)
  stays the same size: an insert fills the slot the latest removal left
  rather than appending, a removal empties its index cell where no probe
  can have passed it, and a rebuilt index keeps as many free cells as live
  ones. Kata 220 went from 1.78x Rust's wall time to 1.51x, 340 from 1.80x
  to 1.59x, 391 from 2.17x to 1.87x (B-2026-11-16-243).
- **`karac run` walks a plain recursive value in linear time.** A boxed
  field's value (`next` in `struct ListNode { val: i64, next:
  Option[ListNode] }`) now sits in a heap slot of its own in the
  interpreter, as it sits in a box in compiled code, so a reference into
  the list no longer grows by a step per node. Following a 16000-node list
  through a `ref` cursor went from 17 s to 0.21 s, and kata 2130's
  solution from 1438 s to 1.06 s (B-2026-11-14-61).
- **`karac run` runs an iterator chain over a range faster.** The
  interpreter steps a `Range` and does `wrapping_add` / `wrapping_sub` /
  `wrapping_mul` in place rather than through a library call, and finds a
  generic method's name in one pass. Kata 2151's iterator arm went from
  101 s to 85 s.
- **`karac run` makes an interpreted call cheaper, and runs more of an
  iterator chain's steps the quick way.** A call builds its frame in a
  reused buffer, looks its decoded body up once, and returns a scalar
  without the general checks; the moves an adaptor's `next` is made of
  (an inner iterator taken out of its `Option` and put back, a payload
  moved out, a `bool as i64`, a reference to a tuple's field) no longer
  take the general step. `fib(27)` runs 18% fewer instructions, kata
  2151's iterator arm went from 81 s to 53 s, and the whole mir-interp
  corpus from 4812 s to 4693 s (B-2026-11-14-62). A value with a field
  held in a box of its own (`next: Option[Node]`) is still built by the
  general step, which boxes it.
- **`(a..b).map(|i| ..).collect()` into a `Vec` runs as the loop it
  stands for.** The closure literal is called on each value of the range
  and its result pushed, so the library's `map` adaptor and `collect` no
  longer run. A pure fill went from about 28 instructions an item to 4.4
  (LLVM now vectorizes it), and a closure that writes a captured variable
  from 30 to 12, against Rust's 13. Kata 1582's bench went from 1.55x
  overflow-checked Rust to parity (0.80 G instructions against Rust's
  0.84 G) (B-2026-11-15-16).
- **`i64.parse(date[5..7]).unwrap()` costs about what a digit loop
  costs.** A number's `Result` is built in line, so the library's error
  path is called only for text that holds none; the inline digit loop
  starts at a constant for each sign, so a constant length unrolls; and
  `s[lo..hi]`'s refused range ends in its panic instead of rejoining the
  view, so `date[5..7]`'s length is the constant 2. Kata 1154's three
  parses a call went from 318 instructions to 155 (checked Rust 125), and
  its bench from 2.4x checked Rust to 1.1x (B-2026-11-14-43).
- **`(a..b).map(|i| ..).collect()` into a `String` pushes each char.**
  When the closure answers a `char`, the collect is the same counting loop
  as into a `Vec`, a wide char pushed as its UTF-8 bytes (B-2026-11-16-7,
  kata 1573).
- **`f64.total_cmp` and `f32.total_cmp` compare in line.** Each side's
  bits are turned into a signed key and compared, NaN canonicalized as
  before, where each comparison was a runtime call. Kata 2208's heap of
  `Reverse[F64]` went from 2.43x checked Rust's instructions to 1.33x
  (B-2026-11-16-8).
- **`"aeiou".contains(c.to_string())` scans bytes.** A one-byte needle in
  a haystack of at most 16 bytes is a byte loop, and a `String` literal
  the compiler hoists out of a loop is a constant global, so LLVM sees its
  length. Kata 2063 went from 3.37x checked Rust's instructions to 1.17x
  (B-2026-11-16-9).
- **`i64.parse` of a word fails without a call.** The runtime is asked
  only when the first byte could start a number (a digit, a sign,
  whitespace or a non-ASCII byte); the errors are the same. Kata 2042's
  token scan went from 2.55x checked Rust's instructions to 1.48x
  (B-2026-11-16-10).
- **`String.from_utf8` of a fresh `Vec` keeps its buffer when it is
  ASCII.** The bytes are checked in line and the `Vec` becomes the
  `String`; other text takes the copying path as before. Kata 2194 went
  from 1.85x checked Rust's instructions to parity (B-2026-11-16-11).
- **A sort comparator with a tie break no longer branches.** `x.cmp(y)`
  on integers picks its variant with selects, where a switch's phi let
  LLVM thread `then`'s choice into a branch on `x > y` inside the merge,
  one the sort mispredicts half the time. Kata 2099's
  `sort_by(|a, b| nums[b].cmp(nums[a]).then(a.cmp(b)))` went from 1.87 s
  to 0.80 s, against checked Rust's 0.85 s (B-2026-11-16-12).
- **A `chars()` walk falls through on an ASCII char.** The ASCII and
  in-range tests of `next` and `next_back` are weighted toward the ASCII
  path, so block placement lays the multi-byte path out of line instead
  of jumping over it on every char. A walk over ASCII text went from
  220 ms to 86 ms (Rust 79 ms), and kata 1573's bench from 1.77 G
  instructions to 1.68 G (B-2026-11-15-2).
- **Collecting a `chain` of integer ranges allocates once.**
  `(1..=end).chain(start..=n).collect()` into a `Vec` of the ranges' type
  fills each range in turn into a vector created at the sum of their
  lengths, as a single range's `collect()` already did. Before, the
  library's `collect` grew the vector by reallocation. Kata 1560's bench
  went from 2.06 G to 1.24 G instructions and from 0.30 s to 0.27 s
  (B-2026-11-14-15).
- **An index into a borrowed receiver's field under a guard checks only
  its sign.** In a `ref self` method, `self.pairs[i]` under
  `while i < self.pairs.len()` no longer tests `i` against the length a
  second time, as an index into a borrowed `Vec` already did, and a guard
  of two compares joined by `and` now bounds both indexes. Kata 1570's
  merge of two sparse vectors went from 1.20 G to 1.05 G instructions and
  from 0.376 s to 0.332 s, against checked Rust's 0.329 s
  (B-2026-11-14-28).
- **A sorted set's or map's `range` finds its bounds by searching the
  tree.** `SortedSet.range` / `range_inclusive` and SortedMap's found where
  a range starts and ends by walking the elements from the front, so a
  range over a large table cost time linear in its size. Each bound is now
  one search on both backends. Kata 1562 (`latest_back`) went from 6.24 G
  to 2.69 G instructions and from 0.82 s to 0.52 s (B-2026-11-14-16).
- **A cleared `Map` or `Set` keeps its index.** `clear()` empties the
  hash index in place, as it already kept the entries' room, so a table
  cleared and refilled no longer rebuilds its index at each doubling of
  every refill. A word-sized entry is also stored with one move. Kata
  1546's bench, a `Set[i64]` cleared about 2.6 million times, went from
  0.99 s to 0.77 s, against checked Rust's `HashSet` at 0.73 s
  (B-2026-11-14-11).
- **A char's `to_string()` that is only lent does not allocate.** When the
  `String` is only borrowed, as in `"aeiou".contains(c.to_string())` (the
  form the char-pattern fix-it writes), a compiled build keeps the char's
  UTF-8 bytes in the function's frame. Kata 2062's bench went from 0.76 s
  to 0.38 s and 2063's from 0.65 s to 0.20 s. A `String` that is returned
  or stored still owns a heap buffer (B-2026-11-10-25).
- **`karac run` of a large program compiles on every core, and no longer
  builds one enormous function.** A program the build splits into codegen
  units is compiled the same way for the JIT, one object per unit on its
  own thread, and the runner links the objects. The JIT's inliner also stops
  folding single-call functions into a caller past 10,000 instructions,
  which turned mini_tldextract's hundred table functions into one function
  of 183,000 instructions that code generation took 67 s over. On the
  4-core container, `karac run` of mini_tldextract went from 92 s to 6.9 s
  (its build: 16 s), mini_pyasn1 from 30 s to 8.8 s and mini_markdown from
  24 s to 11.5 s, no slower than building it. The kata benches are
  unchanged: the budget touches none of their 1,132 programs, and they are
  below the split's size (B-2026-11-10-5).
- **`PriorityQueue` sifts move a hole** instead of swapping a level at a
  time, as Rust's `BinaryHeap` does: the element being sifted is read out
  once, each element it passes moves one level, and a `defer` writes it
  back where it settles, which is also what a `cmp` that panics inside an
  isolating group runs at teardown. On x86 (callgrind) kata 632 went from
  2.59G to 2.16G instructions, 743 from 2.11G to 1.86G, 480 from 4.33G to
  3.93G and 786 from 7.93G to 6.70G (B-2026-11-08-87).

- `v.sort_by(|a, b| b.cmp(a))` (or `a.cmp(b)`, or a function written so)
  over integers, `char`s or `bool`s sorts with the runtime's integer sort,
  reversed for the descending order, instead of a merge sort that calls
  the comparator per pair. The result is the same: such a comparator calls
  nothing, and equal elements are the same bits. Kata 1058's bench went
  from 1.44x to 1.08x Rust's `sort_by` (B-2026-11-06-34).

- `karac check` no longer parses the 22 gated `std` modules (`std.web`,
  `std.pool`, `std.crypto`, ...) a program does not import: each is parsed
  when something asks for it. A check of a 3-line program runs 5% fewer
  instructions (B-2026-11-09-28).

- `<`, `<=`, `>` and `>=` on a tuple of integers, `bool`s and `char`s
  compare element by element instead of building an `Ordering` for each:
  a `PriorityQueue` of tuples sifts with one compare and branch an element
  (kata 632 2.91G to 2.62G instructions, kata 743 2.40G to 2.09G on x86;
  B-2026-11-09-1).
- **`s.chars().last()` reads the last char from the back** instead of
  walking the whole text, on a `String` and on a `Str` view, as Rust's
  `Chars::last` does. Kata 2030's string arm, which reads the top of its
  stack this way, was quadratic; 20000 reads of a 20000-char string went
  from over two minutes under the interpreter to a third of a second
  (B-2026-11-08-81).

- **The overflow-safe midpoint `lo + (hi - lo) / 2` halves with a shift**
  under its `lo < hi` guard, which keeps `hi - lo` positive; the signed
  division's sign fixup is gone. Kata 1064 on x86 went from 260 ms to
  170 ms (B-2026-11-08-1).
- **A field of a `shared` struct that is not `mut` takes no borrow flag.**
  No handle can write it, so a loan of it cannot conflict; each loan took
  and gave back a run-time flag all the same. Kata 1506's read-only walk
  over `children` went from about 270 ms to 160 ms on x86
  (B-2026-11-08-14).
- **A small `Map` or `Set` is one allocation.** The table's header, room
  for its first four entries and their hashes, and its index are allocated
  together; a table that grows moves its entries and hashes to one block,
  and the record of removed slots is allocated only once one is removed.
  A table used to make five allocations for its first entry. Kata 491 on
  x86: 13.06M allocations to 5.59M (Rust: 5.60M), 5.38G instructions to
  4.07G, 0.45 s to 0.35 s (B-2026-11-08-7).
- **A `Map` or `Set` lookup reads eight index cells at a time.** The
  index is now one control byte per cell (the top seven bits of the slot's
  hash) read as a word, then 4-byte slots, kept up to 7/8 full; it was an
  8-byte cell per slot kept at most half full, so a table of 200,000 keys
  had an 8 MB index where it now has about 1.3 MB, and a lookup touches a
  slot and an entry only where the tag matches. Kata 454 on x86: about
  620 ms to 520 ms (Rust 411 ms), branch mispredicts 8.2M to 4.1M; kata
  219: 760 ms to 690 ms (B-2026-11-08-8).
- **`PriorityQueue`'s sift loops work on a slice view of the heap.** The
  vector's pointer and length stay in registers rather than being reloaded
  from the queue every level, and a direction's loop no longer tests it
  each level. A push-and-pop loop over 400,000 `i64`s: 268M instructions
  to 213M; kata 480: 4.92G to 4.36G (B-2026-11-08-10).
- **`skip(k)` and `nth(k)` jump over a `Vec` or a slice.** The skipped
  items are stepped past with `advance_by`, which the `Vec` and slice
  iterators now do by moving their index, as a range already did; a
  `skip(i * n).take(n)` row walk was quadratic. 50,000 rows of
  `v.iter().skip(i).take(1).sum()`: over 120 s to 0.3 s under the
  interpreter (B-2026-11-08-52).

### Diagnostics

- E0235 for a once-callable closure handed to a slot written `MutFn(...)`
  (a parameter, a method parameter, a `let` annotation) names the slot
  `MutFn()`; it said `Fn()`, because the resolved function type carries no
  kind (B-2026-11-27-69).
- E0418, two `par` branches that conflict, says what each branch does the
  way design.md §13 words it: `branch 1 mutably borrows `log`, and branch 2
  reads it`, `both branches have `writes(Stdout)``, and for a `par for`
  `one iteration of the `par for` mutably borrows `out`, and another
  mutably borrows it`. An effect on a value names the program's binding and
  field, `both branches have `sends(tx)`` or `sends(a.tx)`. It said
  `branches 1 and 2 of the `par` conflict: `sends(Channel @ l2)` and
  `sends(Channel @ l2)`` (B-2026-12-02-261).
- E0509 for a generic instance that stores a view where a view may not go
  (core semantics §5.8) is reported at the call that makes the instance, with
  a help line naming the generic body's line (`file:line` in a package). It
  named only the body's line, which did not say which call was at fault
  (B-2026-11-27-52).
- A `const` of type `Slice[u8]` holding a byte-string literal, Rust's
  `const MAGIC: &[u8] = b".."`, is refused at check with a fix to
  `Array[u8, N]`: it passed check and stopped in MIR with "a constant used
  at another type is not lowered yet" (B-2026-11-27-98).
- A closure whose parameter is a tuple pattern, `|(k, _)| k.starts_with(p)`,
  is no longer made `OnceFn`: the capture walk paired each bound name with
  the whole tuple's type (B-2026-11-27-96).
- A use after move of a type whose `.clone()` is its own `impl Clone`
  suggests cloning at the move site, and `karac fix` writes it. It said
  "add `#[derive(Clone)]`" for a program's type that already had the impl,
  and "has no `.clone()`" for a library one.
- An empty list literal `[]` as a method's receiver (`[].len()`,
  `[].iter().map(..).collect()`) whose element type nothing fixes is
  refused by name, as `let mut w = [];` is: "cannot infer the element
  type of the empty list literal `[]`". The check passed with nothing
  reported, and the user saw only the builder's E0516 "a type that failed
  to check is not lowered yet" (B-2026-11-26-75).
- An unlabeled `break` or `continue` inside a closure (a `with_provider`
  body, a plain `||`) aimed at a loop outside it is E0107, by design.md
  § Label scope, as a labeled one already was; one outside any loop is
  E0107 "outside of a loop". Both printed the builder's "this `break` is
  not lowered yet" (B-2026-11-26-77).
- Where the builder meets a type the check gave up on without saying why,
  `karac check` says the gap is the compiler's and asks for a report,
  with the builder's text kept as the internal detail, rather than
  printing "a type that failed to check is not lowered yet" as if it were
  a rule of the language (B-2026-11-26-77).
- E0200 on an untyped `.try_into()` suggests an annotation that parses:
  `let r: Result[Target, String] = v.try_into();` for an integer, whose
  narrowing `try_from` fails with a `String`, and `Result[Target, E]` with
  `E` named as the impl's error type when the candidates disagree. It
  wrote `Result[Target, _]`, which is refused E0001 once copied, since a
  type has no `_` placeholder (B-2026-11-26-72).
- E0400 for a call through a `dyn` value whose type writes no `with`
  clause no longer names the internal `__dyn_every.T.t`: its `blocks`
  finding is the call's every-effect finding like the others, so one
  error names the call, and which effect it names no longer changes from
  run to run (the check walked the set in hash order) (B-2026-11-24-23).
- Two `par` branches that each run a pure `v.iter().map(|x| x * 2).sum()`,
  `.filter(..).count()` or `.filter_map(..)` chain on their own local are
  accepted. The adaptor's call of the closure in its field had every effect,
  so the branches were refused E0418 (`unknown (IterMap[..].next: a call
  through a value)`); it now has the closure's own effects, so a closure
  that prints or writes a place another branch uses is still refused
  (B-2026-11-23-19).
- `h.r = b` and `t.0 = b` into a `ref String` field or tuple part borrow
  `b`, as the literal `Holder { r: b }` and `v[i] = b` do; `b` stays usable
  and is not written, moved or dropped while `h` is used (E0516). The
  assignment passed `karac check` and then stopped the build with `invalid
  MIR: assigning String to _3.0 of type ref String`. A `ref` local still
  takes `r = ref b`. Decided 2026-11-23 (B-2026-11-23-1).
- `m.entry(k)` on a `Map[ref String, V]` or `SortedMap[ref String, V]` lends
  an owned `k`, as `m.insert(k, v)` does: `karac check` no longer reports the
  key as moved (E0500 at its next use, or E0515 with a `.clone()` fix for
  `m.entry(words[i])`), and `m.entry(w.clone())` is refused there as a
  reference to a temporary (B-2026-11-23-12).
- One `karac fix` round no longer writes an edit whose premise another edit
  of the round removes. `let mut list = g.get(a).unwrap_or(Vec.new());
  list.push(b); g[a] = list;` got `.cloned()` in the `let` and `.clone()`
  at `g[a] = list`, the second only because `list` was still a reference;
  it now waits for the next check, which no longer asks for it, so the
  `Vec` is moved, not copied. A `flat_map` closure whose value is
  `opt.unwrap_or(<a temporary>)` gets the two edits that make it check
  (`.cloned()` and `.into_iter()`), where its `.iter()` fix was refused in
  turn with nothing to apply (B-2026-11-21-47).
- `karac fix` mends an E0516 whose borrows a `let` destructured from a
  tuple: after `let (l, r) = segments.floor(x).unwrap();` over a
  `SortedMap[i64, i64]`, each `remove` or `insert` is refused while `l` and
  `r` hold their borrows, and the fix writes `let (l, r) = (*l, *r);` after
  the statement when every held name is a `Copy` value. A part whose copy
  would be a deep clone leaves the pattern for the author (B-2026-11-21-46).
- The same closure over items that are not `Copy`
  (`v.iter().filter_map(|child| child)` over `Option[String]`s, Rust's
  spelling) gets one error at its tail that names the borrow, with
  `.clone()` as its fix where the item is `Clone` and `into_iter()` named
  as the other way out. It was two bare type mismatches with no help
  (B-2026-11-18-94).
- Rust's `let (x, y, z);`, assigned in each branch afterwards, is told at
  once that a destructuring `let` needs a value, with the form to write
  (`let (x, y, z) = if .. { .. } else { .. };`). It was told to add a type
  annotation first, and following that only met the destructuring refusal
  (B-2026-11-18-91).
- The item of `for x in nums.iter()` over `Copy` elements, stored where a
  written `ref` slot wants one, is the reference into `nums`: `q.push(x)` into
  a `PriorityQueue[ref i32]`, `count.entry(x)` on a `Map[ref i64, i64]`,
  `Some(x)`, `Holder { r: x }` and `best = x` into a `ref i32` local are
  accepted and keep `nums` borrowed. They were E0516 (`cannot write to x while
  q still holds a borrow of it`: the loop's own copy was lent), except behind
  `let start = x;`, and `best = x` stopped the build with `invalid MIR`.
  Decided 2026-11-23 (B-2026-11-22-52).
- A local or a place stored into a slot that holds a reference is lent, as
  `v.push(a)` into a `Vec[ref T]` lends `a`: `karac check` no longer reports
  the local as moved (E0500 at its next use) after `fill`, `resize`,
  `Set.insert`, `Map.insert`, `entry(k).or_insert(a)`, `v[i] = a`,
  `Holder { r: a }`, `Some(a)`, a list or a tuple literal, nor an element or a
  field as moved out (E0515, E_INDEX_MOVE_NON_COPY) for `v.push(words[0])` and
  every other such store. Their fix appended `.clone()`, which stored a
  reference to a temporary (B-2026-11-22-49).
- `karac fix` now applies the edit these parse errors' help names, where it
  had only the prose: `with _` is deleted (E0005); `#[track_caller(..)]`,
  `#[gpu(..)]` and `#[cold(..)]` lose their arguments; `#[inline = "never"]`
  becomes `#[inline(never)]`; `#[no_effect = "panics"]` becomes
  `#[no_effect(panics)]`; `#[profile = "embedded"]` and
  `#[profile("embedded")]` become `#[profile(embedded)]`; an attribute on an
  associated type is deleted; a `\0`, `\x00` or `\u{0}` escape in a `c"..."`
  literal is removed; and Rust's `mut b: T` on a required trait method or a
  foreign function loses the `mut`. A local or parameter named by a keyword
  that starts an expression (`let match = 3; println(match);`) is escaped at
  each use as well as where it is bound, so the fixed program checks; the uses
  used to read as the start of a `match` and report the `)` after it
  (B-2026-11-21-73).
- An `https://` fetch refused for its certificate says why in words, not by a
  Rust type: `it does not chain to a trusted root (...)` for a self-signed
  certificate, an unknown root or a missing intermediate (was `UnknownIssuer`),
  `a signature does not verify (...)` (was `BadSignature`), `it is signed with
  an algorithm this client does not accept` (was the OID bytes), a name
  mismatch lists `DNS name other.test` (was `DnsName("other.test")`), expiry is
  a UTC date (was UNIX seconds), a server older than TLS 1.2 says so, and a
  close-delimited body cut off without `close_notify` says that (B-2026-11-22-45).
- `KARAC_HTTP_EXTRA_CA` naming a file with no certificate in it (empty, or a
  key in its place) makes every request an `Err` naming the variable; it used
  to trust nothing extra in silence (B-2026-11-22-46).
- A value of a `union` is refused naming the deferral (`` `U`, a `union` (FFI
  unions are deferred to the systems track: docs/deferred.md § FFI unions), is
  not lowered yet``); it read `no definition for type `U` is not lowered yet`
  (B-2026-11-22-56).
- A constant whose initializer calls something effectful gets a note naming
  the effect at the call (`performs writes(Stdout) here, through shout`)
  (B-2026-11-22-32).
- `#[target(gpu)]` and `#[target(wasm_browser)]` draw a `later_track` warning,
  and `karac check` no longer runs gpu or wasm_browser passes, so a one-file
  program with a gpu-gated item no longer fails check with E0411 on `main`
  (B-2026-11-22-35).
- E0221 says a type "is not `pub`" rather than "private" when it has default
  visibility; module-cycle messages name "(package root)", not "<crate root>";
  a one-file package's diagnostics name `src/main.kara` relative to the
  package; `karac build --help` no longer lists the internal `KARAC_MIR_OPT`
  (B-2026-11-22-33).
- Printing a `Secret[T]` (`println(tok)`, `f"{tok}"`) is refused with the
  reason `dbg` and `==` already gave: `Secret` withholds `Display` on
  purpose (docs/library/secret.md), read it with `.expose()` (B-2026-11-21-24).
- `s + *t`, with `t` a `ref Str` such as an item lent by `.iter()`, gets the
  machine-applicable fix `s + t.to_string()` that `s + t` and `s + ref t`
  already had; it was refused with no fix (B-2026-11-21-16).
- A `struct` or `enum` declared inside a function body, with or without
  attributes, gets the one "Kāra has no nested items" diagnostic a nested
  `fn` gets, and the same fix, which moves it above the item it is in; it
  read as the keyword misused as an identifier (`write r#struct`), with a
  cascade to the body's `}` (B-2026-11-21-5).
- A branch mismatch reads "type mismatch in branches: expected X, found
  Y" with a note listing every branch's type (B-2026-11-21-25).
- The method-ambiguity error lists each candidate's effects
  (B-2026-11-20-116).
- The fix for `#[default]` without `derive(Default)` adds the derive
  (B-2026-11-20-127); a `#[default]` variant with a payload names the
  manual `impl Default` to write (B-2026-11-20-128).
- `derive(Hash)` without `PartialEq` and `Eq` warns with a note naming the
  implied derives (B-2026-11-21-27).
- An overlapping impl says "overlapping impls are not allowed" and gives
  the other impl's line, not "0.8 does not support" (B-2026-11-21-28).
- E0400 names a trait method as `Connection.access`, without the internal
  `#Writer` label (B-2026-11-21-29).
- The const-parameter type refusal lists `i128`, and a failed const bound
  names the predicate as written (B-2026-11-21-31).
- Twenty-four diagnostic codes whose help names one determined edit now
  carry it, so `karac fix` makes it: an irrefutable `if let` becomes a
  block, a `while let` a `loop` and a `let .. else` loses its `else` (W0302,
  E0302 when denied); a doc comment on a statement becomes `//` (W0296,
  E0296 when denied); a bound an alias cannot check is removed (W0293); `n
  as bool` becomes `n != 0` (E_INT_AS_BOOL); `pub fn main` loses its `pub`
  (E_MAIN_SIGNATURE), and a `main` with a `with` clause has it extended by
  the effect it is missing (E0400); a struct literal's `..base` with nothing
  left to copy is dropped (E_STRUCT_LITERAL_SPREAD_UNSUPPORTED); a sync
  type's `mut ref self` receiver becomes bare (E0258); a `OnceCell` field of
  a sync struct becomes `OnceLock` (E_ONCE_CELL_IN_PAR_TYPE), as a
  module-level one does (E_ONCE_CELL_AT_MODULE_SCOPE); `n ?? 0` on an
  unwrapped `n` loses its fallback (E0276); an `errdefer` that never runs
  becomes a `defer` (W0303, E0303); a union gets `#[repr(C)]`
  (E_UNION_REQUIRES_REPR) and loses a `Drop` impl (E_UNION_DROP_FORBIDDEN)
  and a `#[derive(..)]` (E_UNION_DERIVE_FORBIDDEN); `x as R` from a type
  other than the refinement's base becomes `(x as Base) as R`
  (E_REFINEMENT_CAST_SOURCE_MISMATCH); a hand-written `impl Copy` becomes
  `#[derive(Copy, Clone)]` and a hand-written `impl CrossTask` is removed
  (E0108); a `#[default]` variant gets its enum's `#[derive(Default)]`
  (E_DEFAULT_ATTRIBUTE_WITHOUT_DERIVE), and `#[default(..)]` becomes
  `#[default]` (E_MALFORMED_ATTRIBUTE_ARGS); a closure's `mut ref` or `ref`
  prefix that its body contradicts is dropped (E0504); and `frozen` on a
  sync struct's receiver is dropped (E0512). Each carried only its help text
  (B-2026-11-21-72).
- A package's `karac check --output=json` carries what a lone file's does: a
  typecheck record's fix (`replacement` or `fix_diff`, as offsets into its
  own module's file, past the root module too), the fixes `karac fix` makes
  from the help, and the symbolic code a message opens with
  (E_NON_EXHAUSTIVE_CROSS_PACKAGE_PATTERN, not E0243, with E0243 as
  `parent_code`); a warning record has its `code` at all. It carried none of
  them (B-2026-11-21-75).
- The JSON of an import cycle (E0223) carries the suggestion its text
  prints, as a hint, and E_TOOLCHAIN_VERSION_MISMATCH,
  E_OFFLINE_NO_VENDOR_DIR and E_LOCKFILE_IO carry their note and help. A
  lockfile that cannot be written says `failed to write lockfile`, not
  `failed to read lockfile`, and a path dependency's manifest that cannot be
  read for its hash is named as that (B-2026-11-21-79).
- E_RC_BUDGET_EXCEEDED and E0413, which `karac explain` lists as retired, no
  longer fire: the compiler inserts no reference counts, so a
  `#![rc_budget(..)]` is never exceeded and the program's move error stands
  alone, and a panic aborts in every build, so an `extern "C-unwind"` site
  is E0415 under any `[profile] panic`, in `check` and `run` alike
  (B-2026-11-21-76).
- E0127, a binding written outside snake_case (`let Total = 3`), carries the
  rename its help names, of the binding and every use, f-strings included;
  the fix is withheld when a use cannot be placed exactly or the new name is
  already bound or a builtin's (B-2026-11-21-74).
- A `karac-toolchain.toml` whose `version` is a bare number (`version = 0.8`,
  or `version = 0.8.1`, which is not TOML) says `write it as a string`, its
  JSON record names the pin file and carries the edit, and `karac fix`
  applies it, with or without a file argument. It is the one manifest edit
  `karac fix` makes; E_TEST_OUTSIDE_TEST_FILE, whose edit would move a test
  to another file, stays help only (B-2026-11-23-2).
- More diagnostics carry the edit their help names, each withheld where the
  text does not place it exactly. One edit: a reassigned `let x: T;` gets
  `mut` (E0506); a misspelled `break 'label` takes its suggestion as
  `continue` did, and the error sits on the `break`, not on its value
  (E0107); `fn drop[T]` loses a generic list its body does not use
  (E_DROP_SIGNATURE_INVALID); `size_of[T]()` / `align_of[T]()` become
  `T.size_of()` (E0200); `ref_eq(a, b)` on values that are not `shared`
  becomes `a == b` (E0232); an `Fn(..)` slot holding a closure that writes
  becomes `MutFn(..)` (E0518); `for x in v.iter()` that writes `x` iterates
  `.iter_mut()` (E0517); `serde(skip: true)` becomes `serde(skip)`
  (E_UNKNOWN_ATTRIBUTE); the receiving parameter of a `frozen` handle is
  declared `frozen` (E0511); and `-n as i64`, `5u8 as i64` and
  `x as u64 as u64` lose a cast that changes nothing (W0309, W0310).
  Several edits: an argument-position `impl Trait` a trait method or a
  nested type cannot take becomes a generic parameter
  (E_IMPL_TRAIT_IN_TRAIT_METHOD_ARG, E_IMPL_TRAIT_IN_NESTED_POSITION); a
  trait alias or an effect group is written out at each use and deleted
  (E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET, E_DEFERRED_EFFECT_GROUP); a method its
  trait does not declare moves to an inherent `impl` (E0204); a codegen hint
  on an `impl` block moves onto each method
  (E_CODEGEN_HINT_INVALID_POSITION); a sliced temporary is bound to a local
  first (E_SLICE_FROM_TEMPORARY_ESCAPES); a removed `Base64.` / `Hex.` /
  `Url.encode` call becomes its `std.encoding` function with the import
  (E0520); and a foreign import's `ref CStr` or `String` parameter becomes
  `*const u8` with `.as_ptr()` at each call (E_EXTERN_REF_PARAM,
  E_EXTERN_TYPE_NOT_FFI_SAFE) (B-2026-11-21-74).
- `karac check --output=json` carries a warning's multi-edit fix whatever
  its lint: W0298's acronym rename, which `karac fix` applied, was missing
  from the record. A package's parse errors carry their symbolic code
  (with E0001 as `parent_code`) and the parse's fixes, as a lone file's do,
  and its text render names the code once (B-2026-11-21-74).

- `std.random.next_u64()` or `std.uuid.v4()` written inside an f-string
  hole names the import form and is fixed with its import, as it is outside
  a hole; it was refused as `undefined name 'std'` with no fix
  (B-2026-11-20-108).
- The fix-it log.md gives a log field whose value is `Display` but not
  `Serialize` keeps a struct literal on one line inside the interpolation,
  `f"{P { v: 2 }}"`; it was written a field to a line (B-2026-11-20-92).
- A list literal copied whole and used again (`let mut dp = [0, i32.MIN,
  i32.MIN]; .. let mut next = dp; .. dp = next;`, Rust's array idiom) is
  fixed with `dp: Array[i32, 3]` when the list never changes length and is
  only indexed, walked, measured or copied: the fixed array copies as
  Rust's does. It was fixed with `dp.clone()`, a heap allocation per copy
  (about twice as slow on kata 1262's loop). A list that grows, or is
  handed on, keeps the `.clone()` (B-2026-11-20-86).
- `redundant_clone` covers a trait method called through `dyn` or a
  bound on a type parameter: `sea.has_ships(top.clone(), bottom.clone())`
  over `sea: dyn Sea` or `S: Sea` copies both for parameters that only
  borrow, and `karac fix` now drops the clones there as it does for a
  free function or a concrete method (B-2026-11-20-87).
- Rust's list cursor over a bare parameter, `let mut cur = Some(head);
  while let Some(node) = cur { cur = node.next; }`, is refused with the
  parameter named: `cur` and `node` are bound out of `head`, which
  borrows. A body that only reads through the cursor is fixed with
  `cur = node.next.as_ref()`, which keeps `head` borrowed and every caller
  as it is; one that consumes what it reaches (relinking each node, as a
  reversal does) takes `head: own ..`, which moves each node, and each
  caller that reuses its argument gets its `.clone()`. A library's
  `pub fn` keeps its signature either way, with `own` only a note. It
  used to derive `Clone` and copy the rest of the list per step, and the
  store into `cur` stayed refused with a bare mismatch (B-2026-11-20-85).
- A bare `for` element of a bare parameter moved out, `for h in headers {
  out.push(h) }` over `headers: Vec[Header]`, names both borrows and is
  fixed by both, `headers: own Vec[Header]` and `headers.into_iter()`,
  with `own` only a note on a library's `pub fn`. It was a bare
  `expected 'Header', found 'ref Header'` with no fix (B-2026-11-20-136).
- Rust's `eprint!(..)` is repaired to the prelude's `eprint`, an
  f-string when it has format arguments, as `eprintln!` is; it got no
  fix (B-2026-11-20-53).
- `cycle` or `clone` refused on an owning iterator (`v.into_iter()`,
  `opt.into_iter()`) or a view that is not `Clone` (`m.iter()`) says so,
  and points at the views that are; it said the iterator held a closure
  (B-2026-11-20-89).
- `let br = BufReader.new(f); br.read_line(mut s)` is no longer refused with
  E0510 `declared without mut`: `read_line` and `read_to_string` take `ref
  self` (io.md), and the check had read the `buf: mut ref String` after
  `self` as the receiver. A `let mut br` that only reads lines now gets the
  `unused_mut` warning (B-2026-11-20-32).
- `karac fix` annotates a defaulted literal binding pushed into a
  collection and read back by index, through a view of the collection
  (`right[size].push(b)`, then `let ys = ref right[n - k]; .. ys[at]`) or
  directly (`right[i][j]`), as it did for one read back by a `for` loop: a
  narrowing refusal at the read offers `b: i32`. Kata 2035's Rust arm now
  mends fully (B-2026-11-20-11).
- Rust's linked-list cursor step, `tail = mut ref
  tail.as_mut().unwrap().next`, is still refused (a borrow through a call
  result, core semantics §5.1), and the refusal now names the cursor walk
  of §5.3, `while let Some(n) = tail { tail = mut ref n.next; }`; when the
  step is the whole body of a `while tail.is_some()` loop, `karac fix`
  rewrites the loop to it. Kata 2046's Rust arm now mends fully
  (B-2026-11-20-12).
- New lint `vec_per_element` (warn): `let seen = Vec.filled(n, [false,
  false]);` whose rows are only indexed puts a separate heap `Vec` in every
  slot, since a list literal is a `Vec` unless an `Array` is expected
  (design.md § List literals). The warning says so, and `karac fix` writes
  `[false; 2]`, an inline `Array`, when the literal repeats one value; kata
  1654 ran 13x Rust until it did (B-2026-11-19-102).
- An undefined type in an expression's type arguments (`Vec[Qqq].new()`,
  `Option[Qqq].None`, `Mix[Zzz].N(63)`, `Pair[Ppp] { a: 1 }`) is reported
  as an undefined type at the name, with the did-you-mean a type position
  gets; it was the internal 'an expression whose type does not lower
  (Type(UnknownName("Qqq")))' at the enclosing `let` (B-2026-11-19-123).

- A generic `mut ref T` parameter given a `mut` argument at a reference
  `T` (`setv(mut p, q)` with `p`, `q` both `ref String`) is one E0219 that
  names the reason: a borrow of a borrow is the borrow, so the parameter is
  a `ref String` and the callee cannot write it; call it with an owned `T`,
  or reassign `p` directly. It was "parameter expects `ref String` (not a
  mutable borrow)", whose fix removed the `mut`, beside §5.9's "`p` is a
  shared `ref`" (B-2026-11-20-6).
- A move of a place that a closure no `let` names still borrows (`let f =
  keep(|| s.len()); drop_it(s);`, the closure handed to an `own F` and
  kept) is E0500 "cannot move 's' … while a closure still borrows it",
  with a move-site clone as the help. It said "moved inside a loop" in a
  program with no loop (B-2026-11-20-7).
- A unit struct's bare name, `Err(TimedOut)` or `let u = Marker;`, is E0206
  naming the struct, with `TimedOut {}` as its machine fix, in expression and
  pattern position alike. With `std.time.TimedOut` imported, the expression
  was read as the enum variant `RecvTimeoutError.TimedOut` (E0521 and E0279),
  and the pattern as an enum-variant pattern on a non-enum (E0273). The library
  docs now write `Err(TimedOut {})` (B-2026-11-19-60).
- An E0509 for an element of a `let`-bound collection that a bare `for`
  walks (`for next in links { queue.push_back(next) }`: the loop borrows
  each element) has a machine fix when nothing names the collection after
  the loop: `karac fix` walks it with `.into_iter()`, which moves the
  elements out (B-2026-11-19-111).
- An E0516 whose borrow a `TaskGroup` task holds says the borrow lasts
  until the group drops and joins its tasks (core semantics §9.5), and to
  put the group in an inner block that ends first, rather than advising a
  `.clone()` where the value is borrowed, which does not end the borrow
  (B-2026-11-19-112).
- A closure literal handed to a named call that is itself another
  call's argument (`println(twice(|| s.len()))`) ends with its statement,
  as one at the statement's root call does, so a later move of what it
  reads is no longer refused as "moved inside a loop" (B-2026-11-19-113).
- Rust's array `map` on a list literal, `["a", "b"].map(|u| u.to_string())`,
  gets the `.into_iter()` hop as a fix, and the follow-up fixes collect
  it, as a named list's `.map` does. It was E0236 with no fix
  (B-2026-11-19-35).
- A deadlock says what its tasks wait on: two tasks each holding one
  `Mutex` and waiting for the other's were reported as "every task waits
  on a channel that no running task sends to or receives from", naming a
  channel no task waited on. The report now names the kinds of wait (a
  lock, a channel, a task, room in a task group), lists where each task
  other than the root waits (`a lock at main.kara:8:78, ...`), and places
  a root waiting for a `TaskGroup`'s tasks at the group's `let`, where it
  had no place at all; on every backend (B-2026-11-19-31).
- `let EMPTY: Vec[i64] = Vec.new();` at module scope is no longer offered
  a `const` fix that a `const` then refuses (a call is not a constant):
  its help says to build the value in `main` (B-2026-11-18-67).
- A bare parameter of an unbounded type parameter handed to a generic
  `own` parameter (`fn outer[U](y: U) -> U { passthru(y) }`) gets the
  `y: own U` fix, not a `.clone()` that `U` does not have; `.clone()` is
  still mentioned when `U: Clone` (B-2026-11-18-68).
- `karac fix` applies the `lossless_cast`, `redundant_cast` and
  `redundant_clone` fixes in a program with a mutual-recursion group. Those
  fixes wait for a pass with no error, and the group's L0002 note counted
  as one, so 199 corpus programs that check clean kept the warning after
  `karac fix` (B-2026-11-18-65).
- `karac fix` no longer writes `own` on a trait impl method's parameter
  that the trait borrows and then takes it off again (an impl may not take
  more than its trait, E0288), so a file no longer ends in either state
  depending on the pass count. When the trait is the program's own and its
  parameter is bare, the fix writes `own` on the trait's parameter too;
  otherwise no `own` fix is offered there (B-2026-11-18-66).
- `v.split_at_mut(i)` on a `Vec` declared with plain `let` is refused like
  `v.sort()` (E0510, fixed to `let mut`): its halves write through `v`, and
  the program used to check and change `v` anyway. With `let mut v`, the
  unused_mut lint no longer says the `mut` is unneeded (B-2026-11-19-23).
- A struct update `P { b: 3, ..x }` whose base supplies a field of a type
  with its own `Drop` (`a: D`) checks and moves the field whole; it was
  refused as a move out of `D`. Moving fields out of a base whose own type
  has a `Drop` stays refused (B-2026-11-19-7).
- The corpus's compiled lanes (`karac __mir-llvm-run`, `__mir-llvm-asan`,
  `__mir-llvm-tsan`) report a program killed by a signal as `128 + signal`,
  as `karac run` does, rather than a bare 101 that read as a panic: a
  segmentation fault under ThreadSanitizer showed as exit 101 with no
  output (B-2026-11-19-46).
- `std::thread::spawn(|| ..)` inside a function body is fixed to a
  `TaskGroup`: `let group = TaskGroup.new();` before the statement and
  `group.spawn(|| ..)` in place of the path (B-2026-11-19-80). Rust's alternate
  form `{:#04x}` in `format!` and in an `f"..."` hole is written
  `0x{v:02x}`, as Rust's width counts the prefix (B-2026-11-19-81). A
  `use std::ops::Bound;` whose every use is a neighbour lookup,
  `m.range((Bound::Excluded(k), Bound::Unbounded)).next()` and its three
  siblings, is deleted and each lookup becomes `higher(k)`, `ceiling(k)`,
  `lower(k)` or `floor(k)` (B-2026-11-19-82). A `Vec[String]` built from string
  literals and passed where `Slice[Str]` is taken gets `: Vec[Str]` on its
  binding (B-2026-11-19-83).
- A Rust `::` path in a type (`let set: std::collections::HashSet<char>`,
  a parameter, a return type, a field, `std::cmp::Ordering`) is reported and
  fixed as the same path in an expression is, its module prefix deleted;
  the parse used to stop there with "Expected `=`, found `::`" and no fix
  (B-2026-11-19-34).
- A range of integer literals whose items meet a narrower integer in an
  iterator closure, and are refused far away as `i64`s, now gets the fix that
  suffixes each range's first literal: `(0..1 << n).map(|i| start ^ i)
  .collect()` into a `Vec[i32]` (`0i32..1 << n`), and the three ranges of a
  `flat_map` / `filter_map` chain whose tuples reach a `Set[(i32, i32)]`.
  Both used to stop with no fix (B-2026-11-19-33, B-2026-11-19-29).
- A literal array returned through `.to_vec()` or `.clone()` gets the
  literal-suffix fix the bare binding gets: `let mut best = [0, 0]` filled
  from `for x in 0..=50` and returned as `best.to_vec()` from a
  `Vec[i32]` function had no machine fix, and `karac fix` now writes
  `[0i32, 0]` and then `0i32..=50` (B-2026-11-18-52).
- The fix for a Rust `match` over `binary_search` whose two branches come
  out alike drops the test: it wrote `if .. { i } else { i }` for
  `Ok(i) => i, Err(i) => i` (B-2026-11-19-28), which since
  B-2026-11-19-32 keeps its test, the two sides differing by one.
- Rust's `0f64`, `1f32` and `1_000f64` are one error whose fix writes the
  float (`0.0f64`), since a literal with neither a point nor an exponent is
  an integer (design.md §3), and the parse goes on as that float. The
  lexer left `f64` to the parser as an identifier, whose recovery asked
  for a `;` after each operand, and in `vec![vec![0f64; t + 1]; n + 1]`
  `karac fix` applied them, corrupting the line (B-2026-11-19-27).
- A list of tuple literals walked by a tuple pattern beside an `i32`
  (`let dirs = [(-1, 0), (1, 0)]; for (dx, dy) in dirs.iter() { let (x, y)
  = (king[0] + dx, king[1] + dy); ans.push([x, y]); }`) is offered the
  `i32` suffix on the first literal in each position, through `.iter()`
  and through a tuple `let` as through a plain one. The E0200 narrowing at
  each use had no fix (B-2026-11-19-26).
- `#[deprecated]` on an enum, a trait or a type alias warns at every use, as
  design.md § `#[deprecated]` says: the alias where it is named, the enum at
  its name, each variant constructor and each pattern, and the trait at each
  bound (`T: T1`, `where T: T1`) and `impl T1 for S`. The attribute was
  accepted and ignored on all three. A use warns once, where a signature
  lowered twice warned twice (B-2026-11-18-26). A bound on a struct's,
  enum's or trait's own parameter (`struct W[T: T1]`) warns too
  (B-2026-11-18-41).
- In a package, a top-level `let` in a module file is a module binding, as in
  a lone file with `fn main`: `let my_count` in `src/main.kara` is
  E_MODULE_LET with its `const` fix rather than E0001 "top-level statements
  are not allowed", and a module `let` in any module after the first no
  longer panics `karac check` (subtract with overflow in that fix)
  (B-2026-11-18-15).
- An unannotated `collect()` handed to a generic function's bare `T` that
  nothing else carries (`show(it.collect())` with `fn show[T: Display](x: T)`)
  is refused by `karac check` as E0238, asking for an annotation, where it
  reached the MIR builder as E0516 "does not lower" (B-2026-11-18-14).
- A module-level `let` whose name is not SCREAMING_SNAKE_CASE (`let my_count`
  beside `fn main`) is reported as E_MODULE_LET, whose fix declares it
  `const MY_COUNT` and renames its uses in one edit; it was
  E_MODULE_BINDING_NAMING, whose rename only led to E_MODULE_LET. A module
  `let` computed at run time gets no fix, and its help points at a `fn` that
  `main` calls or an effect resource's provider. E_MODULE_BINDING_NAMING is
  retired (B-2026-11-17-125).
- E0600 on a program-rooted resource (core-semantics §14.7: `Env`, `Clock`,
  the std streams, any resource with a default provider) says the resource
  is overridden by the `with_provider`, and no longer calls it
  provider-rooted. `karac query effects` no longer charges
  `with_provider[R](..)` with `panics` through an index the source does not
  have, and its derivations name an index, `unwrap`, `expect`, `/` or `%`
  and a refinement check in words rather than the internal
  `__builtin_*` names (B-2026-11-17-16).
- A `fold` whose seed a method on the accumulator leaves at `i64`
  (`v.iter().map(|x| 1).fold(0, |a, b| a.max(b))` returned as `i32`) names
  the seed and the literals the `map` yields, and `karac fix` gives each the
  target's suffix (`0i32`, `1i32`); the advice was a truncating `as i32`
  (B-2026-11-17-129).
- `rev` on an iterator that is not double-ended says `rev` needs a
  `DoubleEndedIterator`, and for an open range that it has no back; other
  iterators get the collect-then-reverse rewrite (B-2026-11-17-6).
- E0514 (a moved value with a `Drop` body used again) no longer cites the
  removed RC fallback (B-2026-11-17-31).
- Each typecheck lint has its own code: `W0300`–`W0319`, and the matching
  `E03nn` when `-D` or `#[deny]` makes it an error. They used to share
  `W0295`, `W0291` or `W0299` with unrelated lints; that shared code is
  now the record's `parent_code`, so a tool keyed on it keeps working.
  `karac explain` takes a lint name (`karac explain redundant_clone`) as
  well as either code (B-2026-11-16-299).
- `karac explain --help` no longer says parse, effect and ownership codes
  are uncatalogued; every band is, and the help lists them (B-2026-11-16-300).
- `Make.name()` for a trait's associated function names no type and says
  so, instead of "a type that failed to check is not lowered yet"
  (B-2026-11-16-331).
- A marker trait's body item, a `dyn` parameter's unbound associated type
  and a derive beside a hand impl are each reported once (B-2026-11-16-332).
- A `KARAC_HASH_SEED` that is not a seed, or a `KARAC_THREADS` that is not
  a count of 1 or more, warns once on stderr and the default is used, in
  compiled programs and the interpreter; both were ignored without a word,
  so a mistyped pin lost the reproduction, and `KARAC_THREADS=0` now takes
  the default rather than one worker. design.md no longer promises a
  `KARA_BACKTRACE` variable, which nothing read (B-2026-11-16-288).
- `{n:#x}` names Rust's alternate form `#` as not supported in v1 and
  suggests writing the prefix in the text (`0x{n:x}`); it said
  "unsupported type `#`" (B-2026-11-17-2).
- A text diagnostic's bracket is its catalogue code, the one
  `--output=json` reports: `error[E0221]`, `error[E0400]`, `error[E0500]`,
  where it named the phase (`error[typecheck]`, `error[effect]`,
  `error[ownership]`). A lint-backed diagnostic still names its lint. A
  package's per-module text and JSON take the JSON table whole: it coded
  every type error outside 28 kinds `E0200`, and a type warning with an `E`
  code (B-2026-11-16-221).
- An import of a module that only other platforms' files define
  (`poller_macos.kara` alone, on Linux) is `E0112` naming those platforms
  and their files, as design.md § 4 Missing platforms says, rather than a
  bare unknown module with a "did you mean" (B-2026-11-16-200).
- The pre-v1 `r.read_to_string().unwrap_or(x)` on a child's pipe, whose
  `read_to_string` now appends to a `String` it is given, is one error whose
  fix spells the buffer out: `{ let mut text = String.new(); match
  r.read_to_string(mut text) { Ok(_) => text, Err(_) => x } }`, and
  `.unwrap()` / `.expect(m)` keep their panic. It was "expects 1
  argument(s), found 0" with no fix and an `i64` error at every use of the
  text (B-2026-11-16-203). `ws.recv_text(mut buf)` names `recv()` and the
  `WsMessage` it returns (B-2026-11-16-204).
- A deadlock is reported as a runtime error at the blocked operation's site
  (the `recv`, `join`, `lock` or `select` the root task waits in), on the
  JIT, the MIR interpreter and a built binary alike, and `run --output=json`
  writes its `runtime_errors` record with `"kind":"deadlock"`. It printed a
  bare `error: deadlock: ...` line with no location and no JSON record
  (B-2026-11-16-202).
- An error's `?` frames end with the error: an `Err` the program printed
  or ignored, then dropped at the end of its statement or its binding's
  scope, no longer starts a later error's return trace. A `?` or `return`
  that carries the error on keeps its frames (B-2026-11-16-223).
- Rust ports found by the ntp_server app: `with_provider::<Clock, _>(p, ||
  ..)` becomes `with_provider[Clock](p, || ..)`, and a turbofish after any
  other function name is deleted; it stopped the parse at the `::` with no
  fix (B-2026-11-17-119). `use std::sync::atomic::{AtomicI64, Ordering};`
  becomes `import std.sync.{Atomic};` with every `AtomicI64` in the file
  `Atomic[i64]` (B-2026-11-17-121). `Arc` leaves a `std::sync` import, and
  `Arc<T>` becomes `T`, `Arc::new(x)` becomes `x`, and `Arc::clone(&x)` or a
  clone of an `Arc` binding becomes `ref x`, since a task borrows from the
  scope that made its `TaskGroup` (B-2026-11-17-122). A `u64` handed to
  `Duration.ns` / `us` / `ms` / `secs`, as Rust's `Duration::from_nanos`
  takes it, gets `as i64` (B-2026-11-17-123).
- Rust ports found by the modbus_server app: `use std::io::{Read, Write};`
  (and `BufRead`, `Seek`) is deleted, since Kāra's `read`, `write_all` and
  `read_line` are methods of the handle with no trait to import, and
  `Shutdown` leaves a `std::net` import, the rest of the group kept;
  `stream.shutdown(Shutdown::Write)` becomes `stream.shutdown_write()`
  (B-2026-11-16-170).
- Rust ports found by the coap_server app: `handle.join().unwrap()` on a
  `TaskHandle` drops the `.unwrap()`, since `join` returns the task's result
  itself (B-2026-11-15-150); `it.collect::<Vec<_>>().join(..)` gets the
  `Vec.from_iter(it).join(..)` fix, and `HashSet<_>` / `HashMap<_, _>` name
  `Set` / `Map` (B-2026-11-15-151); `use std::thread;` for a program that
  spawns is deleted rather than kept as an import of a module that does not
  exist, since a `TaskGroup` needs no import (B-2026-11-15-152); and
  `set_read_timeout(Some(Duration::from_millis(n)))` mends to
  `set_read_timeout(Some(n))` (`from_secs(n)` to `n * 1000`, any other
  `Duration` to `.as_ms()`), the milliseconds Kāra's takes
  (B-2026-11-15-153).
- **The `vec![v; n]` deprecation fix no longer writes a refused
  program.** A count cast to `usize`, as in `vec![false; n as usize]`,
  moves into `Vec.filled` as `n as i64`, the length it takes; before, the
  rewrite `Vec.filled(n as usize, false)` was refused, along with every
  other `as usize` in the program. The same holds for a bare `[v; n]`
  where a `Vec` is wanted (B-2026-11-14-13).
- A bare-metal triple (`--target=thumbv7em-none-eabihf`) is refused before
  any pass as not in v1, where the link asked for a runtime archive that
  cannot be built for it, and a triple LLVM does not know gets an "unknown
  target" error in place of a raw `error[mir]: llvm:` line
  (B-2026-11-15-52).
- `#[cfg(...)]` says it is not implemented yet and points at the interim
  `#[target(...)]`, with a fix for `#[cfg(target: "<name>")]`; it read as an
  unknown attribute with a `#[diagnostic::cfg]` hint, and its twin item as a
  duplicate definition (B-2026-11-15-53).
- `[build].targets`, `check --targets` and `check --target` refuse
  `wasm_browser` and `gpu` as not in v1 (design.md § 16), as `karac build`
  does, and list only `native` and `wasm_wasi` as valid (B-2026-11-15-54).
- `karac build --help` says `--no-proxy` fetches git and registry
  dependencies straight from their source; it said they were not in 0.8
  (B-2026-11-15-55).
- **A closure that returns an adaptor over a capture is an `OnceFn`.**
  `(0..2).flat_map(|m| (0..3).map(|c| m + clears[c]))` passed `karac
  check`, then stopped the interpreter and double-freed when compiled: the
  returned `map` closure takes `clears` by move (core semantics §9.3), so
  the outer closure can run once. `check` now refuses it with one error and
  a fix, `let clears = ref clears;` before the statement, and a `let f`
  bound the same way and called twice is refused as an `OnceFn` called
  again (B-2026-11-15-32).
- **Rust's `use std::fmt` line is deleted by `karac fix`.** With a Rust
  `impl fmt::Display` rewritten to Kāra's `to_string`, the `use std::fmt;`
  line (or `use std::fmt::{Display, Formatter, Result};`) became `import
  std.fmt;`, an unknown module with no fix. Kāra's `Display` is in the
  prelude, so the fix now deletes the line and the port runs
  (B-2026-11-15-36).
- **A borrowed `successors` seed is named at the seed.**
  `successors(Some(x), |lap| Some(lap * 2))` with `x` a `ref i64` was
  refused as E0509 on the closure ("the result borrows a temporary value"),
  naming neither the seed nor the item type. The refusal is now at the seed,
  says the item is `ref i64`, and `karac fix` writes `Some(*x)`
  (B-2026-11-15-34).
- **`karac fix` rewrites a `par` block written as statements.** `par {
  a(); b(); }` and `par { let _a = read(c); let _b = read(c); }` were
  refused (core semantics §11.1) with no fix; the fix writes the comma form,
  `par { a(), b() }`, keeping each `let`'s value as its branch. An annotated
  `let` is left to the author (B-2026-11-16-182).
- **A `let` that keeps a view of a temporary gets a fix.** `let req:
  Vec[Str] = line.substring(a, b).split(" ").collect();` is refused (§5.5);
  `karac fix` now binds the temporary first, `let req_src =
  line.substring(a, b);`, and takes the view of that (B-2026-11-16-183).
- The legacy `ExitStatus.code` field gets the fix its message names,
  `code().unwrap_or(-1)` (B-2026-11-16-184).
- `karac fix` rewrites the legacy `Stdio.Piped`, `Stdio.Null` and
  `Stdio.Inherit` to `Stdio.piped()` and the other constructors again. The
  rewrite never fired on a program that did not also spell the constructor
  (B-2026-11-16-186).
- A type from a library module used without its import (`Pool`,
  `PoolError`) gets a fix that adds `import std.pool.{Pool};`
  (B-2026-11-16-187). An undefined type is no longer "fixed" to a primitive
  or a local variable of a similar name: `Pool[Conn]` used to become
  `bool[Conn]` or `pool[Conn]` (B-2026-11-16-191).
- An escaping closure that captures a bare parameter gets the fix that takes
  the parameter `own` (B-2026-11-16-188). `assert_eq` and `assert_ne` on the
  program's own type without `Debug` get `#[derive(Debug)]`
  (B-2026-11-16-189).
- Two imports of one library module, such as `import std.pool.{Pool};` and
  `import std.pool.{PoolError};`, no longer refuse the program with a
  conflicting impl (B-2026-11-16-190).
- Giving away a value bound out of a bare parameter's field (`let job =
  o.job; ... push(job)`) gets the fix that takes the parameter `own`, and
  drops the `ref` an earlier fix wrote on the `let`. Before, `karac fix`
  stopped at "expected 'Job', found 'ref Job'" (B-2026-11-16-206). The
  result of a closure that returns a bare parameter (`let g = || w; g()`)
  gets the same fix (B-2026-11-16-207).
- `partition` over an array literal's `iter()` into a tuple of `Vec`s gets
  the `.cloned()` fix a `Vec` receiver already got (B-2026-11-16-250). Text
  given where bytes are wanted (a `Slice[u8]` parameter, a child process's
  `stdin.write(text)`) gets `.bytes()` (B-2026-11-16-251). A `par` block
  written as statements whose tail computes from its `let`s (`let total =
  par { let a = f(); let b = g(); a + b };`) is rewritten to `let (a, b) =
  par { f(), g() };` and `let total = a + b;` (B-2026-11-16-252).
- **Iterators have `cycle`.** `it.cycle()` yields the items over and over,
  each round from a copy of the iterator taken before its first item, and an
  empty iterator gives an empty cycle (library/iterators.md § `cycle`). It
  needs a `Clone` iterator: the collection and text views, the ranges, and
  `take`, `skip`, `enumerate`, `step_by`, `chain`, `zip`, `rev` and `cloned`
  over one. An adaptor holding a closure is refused with the two rewrites
  (B-2026-11-17-80).
- **An array literal a `map` closure returns into a `Vec` of arrays is
  that array.** `d.iter().map(|e| [e[1], e[0], 1 - e[2]]).collect()` checked
  against a `Vec[Array[i64, 3]]` was refused as `FromIterator[Vec[i64]]`;
  the `collect`'s element now reaches the closure before its body is
  checked, as for `filter_map`'s `Some([..])`, so it checks and runs
  (design.md § List literals, B-2026-11-15-38, B-2026-11-16-181).
- **A value moved in the f-string that shows it is cloned by `karac
  fix`.** `println(f"{v} -> {total(v)}")` with `total` taking `own` is
  E0516, because `{v}` borrows `v` for the whole `println`; the fix now
  writes `total(v.clone())`, where `karac fix` used to stop
  (B-2026-11-15-40).
- **`Option.as_mut()` exists.** The writable twin of `as_ref`
  (`if let Some(x) = o.as_mut() { *x += 1; }`, a linked-list walk with
  `cur = node.next.as_mut()`) was refused as an unknown method
  (B-2026-11-15-33).
- **`isize.abs_diff` returns a `usize`.** It was typed `isize`, so
  `isize.MIN.abs_diff(0)` printed a negative number from a built binary and
  could not go into a `usize` (B-2026-11-15-88).
- **A `usize` takes an unsuffixed literal past `i64.MAX`.**
  `let a: usize = 18446744073709551614` was refused as out of range for
  `i64`; it is now judged by the `usize` range, as the `usize` suffix is, and
  an out-of-range literal names `usize` or `isize` (B-2026-11-15-89).
- **A bit count going into a `u32` is fixed with `as u32`.** A Rust port
  that keeps `count_ones` or `leading_zeros` in a `u32`
  (`ones += x.count_ones()`, `max_bits.max(32 - x.leading_zeros())`) was
  refused twice with no fix-it, because Kāra's bit counts are `i64`. A
  count never exceeds its receiver's width, so `karac fix` now writes
  `as u32` on the call, and the refusal says why (B-2026-11-14-14).
- **A tuple `let` slot read only inside a closure is borrowed, not
  copied.** In `let (small, large) = if .. { (self.values, other.values) }
  else { .. }; small.iter().map(|(i, x)| x * large.get(i)..)`, `karac fix`
  wrote `ref` for `small` but `.clone()` for `large`, copying the larger
  map on every call. A closure passed straight to a call that only reads
  the binding now counts as a read, so both slots get `ref`; a closure
  bound to a name or taking its captures `own` keeps the copy
  (B-2026-11-15-1).
- **Slice arms over a `Vec` are checked length by length**
  (design.md § Pattern exhaustiveness, B-2026-11-15-96). `[_, _]` after
  `[x, ..]`, `[0]` after `[.., _]` and a `_` after `[]` and `[x, ..]` are
  reported unreachable, where they were not. `[.., 0]` after `[0, ..]` is no
  longer reported unreachable: `[1, 0]` reaches it, and `karac fix` deleted
  it (B-2026-11-15-97). A missing case is named by length (`[]`,
  `Some([_, _, ..])`) instead of `_`, and a `Vec` match whose arms cover
  every length without a wildcard (`[]`, `[true, ..]`, `[false, ..]`) is
  exhaustive.
- **A `collect` of narrower integers into a wider collection says how to
  widen them.** `w.bytes().iter().map(|b| b - 96).collect()` into a
  `Vec[i64]` was refused with only `FromIterator[u8]` is not satisfied,
  though a `u8` widens into `i64` without loss. The refusal now says that
  `collect` does not convert its items, and `karac fix` widens them: the
  `map` closure's body becomes `(b - 96) as i64`, or a `.map(|x| x as i64)`
  goes before the `collect` when there is no such body (B-2026-11-14-12).
- A `FileSystem` fake whose handle method uses a resource overridden where
  one of its files is used is refused by the check, naming the method and
  the resource, also when that override is nested inside the `FileSystem`
  one: a `close` that prints, under a nested `with_provider[Stdout]`, used to
  print to the real stdout (core semantics §14.11, B-2026-11-15-18).
- `std.random.next_u64()` says the function is reached through its module,
  `import std.random;` and then `random.next_u64()`, and `karac fix` writes
  the import and the shortened call; it used to suggest `next_u64()`, which
  nothing declares. The same for `std.uuid` and Kāra's other `std` modules
  (B-2026-11-15-19).
- `karac explain` knows 17 more codes, among them `E_INT_AS_BOOL`, `E_SHAPE`,
  `W_DEPENDENCY_YANKED` and the runtime's
  `E_STRING_SLICE_NOT_AT_CHAR_BOUNDARY`. The test that checks every minted
  code is catalogued no longer stops at an out-of-line test module, and
  reads warnings and runtime codes too (B-2026-11-15-20).
- A value computed from a fill's elements, `let l = pre[k + 1] - pre[i]`,
  refused at an `i32` `max` names the fill's literal and `karac fix` writes
  `0i32` there, as it already did for a read of the fill itself
  (B-2026-11-14-17). Literal-bound counters that feed one another
  (`best = best.max(positive)`, `positive = negative + 1`) are typed in one
  `karac fix` round rather than one per round (B-2026-11-14-18).
- Rust lifetimes are fixed away: `&'static str` becomes `Str` and `&'a mut T`
  becomes `mut ref T`, as `&str` and `&mut T` do, and a lifetime in a generic
  list (`struct P<'a>`, `impl<'a>`, `fn f<'a, T>`) is deleted with its comma,
  or with the list when it holds nothing else. The parse used to stop at the
  first one (B-2026-11-14-25).
- A closure whose result is `*n`, with `n` lending a non-`Copy` value
  (`.iter().map(|(_, n)| *n)`), is refused by the check with a fix that writes
  `n.clone()`, or a tuple's parts one by one. Only the build refused it, with
  no fix (B-2026-11-14-26).
- Rust's `*guard` on a lock (`*m.lock() = v`, `take(mut *m.lock())`) is
  refused with a fix that writes the guard's `value` field, since a guard has
  no `Deref` (B-2026-11-15-12).
- A `ref x` over a `String` in a tuple wanted as `(Str, ..)`, which `karac fix`
  writes for Rust's `unwrap_or((&line, ""))`, gets a fix to `x.as_str()`; it
  was refused with no hint (B-2026-11-15-13).
- `const NAMES: Slice[T] = [..]`, which `karac fix` writes for Rust's
  `&[T] = &[..]`, is refused at the declaration with a fix to `Array[T, N]`; a
  `for` loop over it used to fail the build (B-2026-11-15-14).
- Rust's `&` on a call's result or a string (`t += &format!(..)`,
  `&s.to_uppercase()`) is fixed by dropping the `&`. The fix wrote
  `ref f".."`, which is refused, since Kāra has no borrow of a temporary
  (B-2026-11-15-70).
- Rust's `impl fmt::Display for T` (or `std::fmt::Debug`) gets a fix to the
  prelude trait, and a `fn fmt(&self, f: &mut fmt::Formatter)` whose body
  returns `write!(f, ..)` or `f.write_str("..")` is rewritten to
  `fn to_string(self) -> String` (`fmt_debug` for `Debug`). The parse stopped
  at the `::` with no hint (B-2026-11-15-71).
- A `MutexGuard` passed where its value is wanted (`bump(mut g)` for a
  `mut ref S`) or read for a field of its value (`m.lock().count`) gets a fix
  to the guard's `value` field, and `.unwrap()` after `lock()` or
  `into_inner()` is fixed away, since Kāra's `Mutex` has no poisoning
  (B-2026-11-15-73, B-2026-11-15-75).
- Rust's `let (sock, _) = listener.accept()?` gets a fix to `let sock`:
  Kāra's `accept` gives the stream alone (B-2026-11-15-74).
- A slice's `.try_into()`, Rust's conversion to an array for
  `u16.from_le_bytes(..)`, says to write the array from the slice's elements;
  it said only that `Slice` has no `try_into` (B-2026-11-15-76).
- A value read out of a tuple a literal was pushed into
  (`graph[a].push((b, 0))`, then `for (next, color) in graph[n]`) and narrowed
  into an `i32` names that literal, and `karac fix` writes its suffix
  (`0i32`), which types that position of every tuple pushed (kata 1129,
  B-2026-11-12-2).
- An `errdefer` in a function returning neither `Result` nor `Option` is
  `warning[unreachable_errdefer]`: there is no failure exit, so it never
  runs; the help points to `defer` (design.md §10 Rules, B-2026-11-14-19).
- A new `redundant_clone` lint warns on `f(x.clone())` when `f`'s parameter
  is bare and so only borrows `x`, and `karac fix` drops the `.clone()`. It
  stays quiet where the copy is needed: an `own` parameter, a sibling argument
  that names the same value (`f(v.clone(), mut v)`), the method's own receiver,
  a type with a hand-written `Clone`, and a clone that changes the type (a
  string view cloned to a `String`) (B-2026-11-14-3).
- `Array[i64, 26].filled(0)` names the receiver as written, not `Array[…]`,
  and says a fixed array is built with the repeat literal `[0; 26]`, which
  `karac fix` writes when the element and the length are literals or scalar
  names. `Array.filled(n, v)` gets the same pointer (B-2026-11-14-6).
- Rust's `char::from_u32(n)` is rewritten by `karac fix` to
  `char.try_from(n).ok()`, the same `Option`, and a char's
  `c.to_uppercase().collect()` (or `to_lowercase`) to
  `c.to_string().to_uppercase()`, the full mapping Rust collects, since a
  char's own `to_uppercase()` is a `char` here (kata 2129).
- Rust's `VecDeque::from(v)`, `dq.drain(..)`, a `String`'s `remove(i)` and
  `insert(i, c)`, and a slice's or array's `rotate_left` / `rotate_right`
  are refused with the Kāra spelling named, not a bare "no method"
  (B-2026-11-14-63). Rust's `scan` that writes its state through an index
  (`counts[d] += 1`) is rewritten by `karac fix` as a `*acc` write is
  (B-2026-11-14-64).
- `karac fix` carries Rust's `mut x: i32` parameter to `x: i32` and `let mut
  x = x;`, not to `x: own i32` (B-2026-11-14-65).
- A `fold(Map.new(), ..)` or `fold(Set.new(), ..)` over an adaptor
  (`iter().skip(1)`) into an annotated `Map` or `Set` is accepted; the open
  hasher on both sides had kept the closure's type from meeting its slot
  (B-2026-11-14-66).
- A closure's tail that reads a binding whose literal kept its default
  `i64` (`let mut total = 0; .. total += cost; .. total`) beside a `return`
  of a narrower integer (`return i32.MAX`) names the binding, and `karac fix`
  annotates it (`let mut total: i32 = 0`), as at a `fn`'s tail. It was a
  bare "closure returns conflicting types" with no fix once `karac fix` had
  dropped Rust's `-> i32` from the closure (kata 2162).
- Rust's heaps are told apart per constructor, not per name: a `heap`
  shadowed by a second `let mut heap = BinaryHeap::new()`, or one name used
  in two functions, is two heaps, so a plain one and a `Reverse` one each get
  their `PriorityQueue` constructor. The shared name used to make every
  heap in the program unsure, with no fix (kata 2163).
- `.0` on what a `PriorityQueue`'s `pop` or `peek` gives (Rust's
  `heap.pop().unwrap().0` once `Reverse` is gone from the pushes) is refused
  with the fix that deletes it (kata 2163).

- `karac fix` writes five rewrites its messages already named: an unknown
  method's "did you mean 'len'?", `{x:?}` to `{x}`, `-> escaping Fn(..)` to
  `-> Fn(..)`, a nested `fn` that shares its line with other code moved above
  its item, and `Box.new(e)` to `e` inside an f-string hole. `karac fix --help`
  lists what it covers today (B-2026-11-14-8).

- The ownership cycle on a recursive plain enum (`enum Tree { Leaf(i64),
  Node(Tree, Tree) }`) says to declare it `shared enum Tree`, which `karac
  fix` writes, or to wrap the recursive field in `Vec`, as design.md does. It
  offered `Box[T]`, which Kāra does not have, and `ref`. A cycle with no case
  that ends it names `Option[T]` or `Vec[T]` (B-2026-11-14-2).

- `karac explain` knows every symbolic code the compiler mints as a code:
  the package manager's (`E_DEPENDENCY_CYCLE`, `E_PATH_DEP_NOT_FOUND`, the
  `E_LOCKFILE_*`, `E_TOOLCHAIN_*`, `E_PROXY_*` and `E_INSTALL_*` families),
  the ownership checker's (`E_CROSS_BORROW_CONFLICT`,
  `E_SLICE_BORROW_CONFLICT`, …), and the attribute, parser and FFI ones
  such as `E_TEST_BLOCK_NOT_TOP_LEVEL` and `E_EXTERN_REF_PARAM`, and the
  codes a message opens with, which `karac check` prints as its headline
  (`error[E_CHAR_AS_NARROW_INT]: …`). 86 of the first kind were refused as
  unknown and 166 of the second read as a class name, against design.md
  §2's "every code is catalogued"; a test now fails when a new one has no
  entry (B-2026-11-13-20, B-2026-11-14-10).

- A view stored where its borrow is not kept (an escaping closure, a
  `shared` value, a channel) names what it views, "a view of `t.s`",
  rather than "a view of a temporary value", and a view stored in a
  `shared` field prints its type as written, `Option[Str]` rather than
  `Option[str]` (B-2026-11-13-77).

- `karac fix` rewrites `println!` and `format!` whose arguments hold a
  string or char literal with an escape, a brace or a colon, such as
  `text.matches("\r\n").count()` (B-2026-11-13-70). An f-string hole takes
  such a literal as written; the rewrite used to refuse it.
- `s.rsplit(sep)` names `rsplit_once(sep)` and `split(sep).last()`, rather
  than offering `split`, which starts from the other end (B-2026-11-13-71).
- `group.join()` on a `TaskGroup` says that dropping a group joins its
  tasks, and `karac fix` writes `drop(group)` (B-2026-11-13-72).
- A `ref x` over a `String` beside a `Str` or a string-literal branch of an
  `if` or `match`, or against a `Str` annotation, is refused with a fix that
  writes `x.as_str()`: a `ref String` is a `Str` only as a call argument.
  Rust's `if c { ".." } else { &arg }` used to stall the Mend loop at
  `ref arg` (B-2026-11-13-74).
- `unused_mut` honours `#[allow]`, `#[deny]` and `#[expect]` on the `let`
  statement or an enclosing block statement, innermost first, so a
  statement `allow` beats a function `deny`. A statement-level
  `#[expect(unfulfilled_lint_expectation)]` is E_EXPECT_ON_UNFULFILLED and an
  unknown lint name there is `unknown_lint`, as on an item
  (B-2026-11-13-26).
- A run-time value as a const generic argument (`Array[i64, n]` with `n` a
  parameter or local, or `n + 1`) is one error at the argument, "const
  generic argument must be a compile-time constant expression", naming the
  value and pointing to `Vec`. It used to surface later as a type mismatch,
  an "undefined type", or three cascading errors (B-2026-11-13-22).
- Assigning into a field of a value moved as a whole (`eat(p); p.a = 1;`)
  says the value is initialized again only as a whole (core semantics
  § 3.4), and to assign all of it or move only the fields the callee
  needs. The help used to suggest deriving `Clone` and cloning at the
  move, though nothing reads the value, with a `karac fix` edit to match
  (B-2026-11-13-23).

- An E0516 whose borrow lends a `shared` value (`let e2 = e;` over
  `m.get(k)` for a `shared struct Ent`) says that `*r` is a second counted
  handle, which holds no borrow. It no longer offers `.clone()` and "`*r`
  for a `Copy` value", and `karac fix` writes `let e2 = *e;`.
- Rust's slice copy, `dst.copy_from_slice(src)`, used to be refused as
  "no method 'copy_from_slice' on type 'Slice'" with no fix, and a borrow
  error followed at every later use of the buffer. The error now names
  Kāra's spelling, and `karac fix` writes it (design.md § Range indexing;
  B-2026-11-13-15): `pkt[4..8].copy_from_slice(xid)` becomes the range
  assignment `pkt[4..8] = xid` when the element is `Copy`, and any other
  receiver gets `clone_from_slice`.
- `karac fix` mends Rust's pause to `std.time.sleep` (B-2026-11-11-73):
  `use std::thread;` and `use std::thread::sleep;` become
  `import std.time.sleep;`, and `thread::sleep(d)` and
  `std::thread::sleep(d)` become `sleep(d)`. A program that calls the
  full path without an import line gets the import once. A
  `use std::thread;` that a `thread::spawn` also goes through stays, for
  the spawn's own diagnostic.
- `karac fix` carries Rust's `std::cmp::Reverse` over to `std.cmp.Reverse`:
  `use std::cmp::Reverse;` becomes `import std.cmp.Reverse;` (an unimported
  `Reverse` gets the import), `Reverse(x)` becomes `Reverse { value: x }`
  in expressions, `let` and `match` patterns and closure parameters, and
  `r.0` becomes `r.value`. A `Reverse` around a whole heap item is still
  dropped for a smallest-first `PriorityQueue.new()` when every `Reverse`
  in the program can go; when one stays, all do and each heap is
  `PriorityQueue.max_first()` (B-2026-11-10-41, kata 2102).
- A program struct written as Rust's tuple-struct pattern (`let P(x, y) =
  p`, `P(u, _) =>`) gets the struct pattern `P { a: x, b: y }` as its fix,
  in place of "refutable pattern" or "an enum-variant pattern" errors
  (B-2026-11-10-41).
- A bare `File`, child pipe or `TcpStream` parameter handed to
  `BufReader.new` / `BufWriter.new` (`fn serve(conn: TcpStream)`, a Rust
  port's owned parameter) gets the refusal any `own` parameter does, with
  the fix that writes `own`, instead of E0297 "not a `ref TcpStream`"; any
  other borrowed handle is refused by name (B-2026-11-10-33).
- Collecting text into a `String` (`let s: String = parts.map(..).collect()`,
  Rust's `FromIterator<String> for String`) says to collect a `Vec[String]`
  and `join("")` it (B-2026-11-10-34).
- A tuple of borrowed elements moved where owned ones are wanted
  (`out.push((k, v))` in `for (k, v) in headers` over a bare parameter)
  names the borrowed elements, and `karac fix` adds `.clone()` to each, as
  the one-element form already did; bound out of one bare parameter, the
  fix is that parameter's `own` (B-2026-11-09-96).
- `opt != Some(TOKEN)` with an `Option[String]` and a `Str` in the `Some`
  explains that comparison looks through each operand but not inside type
  arguments, and `karac fix` inserts `.as_deref()` on the owned side
  (`opt.as_deref() != Some(TOKEN)`), which neither moves nor allocates; it
  wrote `Some(TOKEN.to_string())` (B-2026-11-09-97, B-2026-11-11-2). An
  `Option[Vec[T]]` against an `Option[Slice[T]]` takes the same fix
  (B-2026-11-11-3).
- A Rust path through a module Kāra's expressions name keeps that module
  in its fix: `std.fs.read_to_string(p)` and `std::fs::read_to_string(p)`
  become `fs.read_to_string(p)`, `std::env::args()` `env.args()` and
  `std::process::exit(0)` `process.exit(0)`, where the fix wrote a bare
  function that does not resolve (B-2026-11-10-16).
- `unused_mut` warns a `let mut` of a `mut ref` binding written only
  through it (a field store, a mutating method, `f(mut r)`), which needs no
  `mut`; a rebind, a `shared` value lent whole as `mut`, and a `let mut`
  that copies a `Copy` value out of a reference keep theirs
  (B-2026-11-10-19).
- `format!` whose argument is an `if`, `match` or block expression gets the
  f-string rewrite as its fix, a block argument in parentheses
  (B-2026-11-10-17).
- A `let v = it.collect();` used as a receiver or an indexed base before
  the use that decides its target is "cannot infer what this `collect`
  builds where it is first used", with the binding's type as a fix, where it
  was "a type that failed to check is not lowered yet" (B-2026-11-09-56).
- Each bad format spec of an f-string is reported at its own hole, not at
  the literal's closing quote (B-2026-11-09-91).
- A field named `private` (or another structural marker) is reported once,
  "`private` cannot name a field: it is a structural marker, which `r#`
  does not escape", in place of "Expected identifier, found `:`" and a
  cascade through the struct literal (B-2026-11-09-92).
- `opt ?? "" == value` names the precedence (`??` binds loosest) with the
  fix `(opt ?? "") == value`, where it gave three mismatches
  (B-2026-11-09-94).
- A `ref Str` where a `String` is wanted gets `.to_string()`, as a `Str`
  does (B-2026-11-09-95).
- A format spec in Python's spelling, `{x:.1f}` or `{name:>8s}`, is named
  ("Kāra has no `f` type, a float's precision alone sets its digits after
  the point; write `.1`") and `karac fix` deletes the letter; it was
  "unsupported type `f`" with no fix (B-2026-11-09-68).
- `karac fix`'s `fn main() -> Result[(), AnyError]` for a `?` in `main`
  also turns each bare `return;` of `main` into `return Ok(());`, so the
  fixed program checks; a closure's `return` stays (B-2026-11-09-67).
- New lint `unused_mut` (warn by default): a `let mut` that nothing
  writes, assigns through or borrows as `mut` is reported, and `karac fix`
  deletes the `mut`. Calling a local `MutFn` closure counts as a write.
  `#[allow(unused_mut)]` on a function or its `impl` block silences it
  (B-2026-11-09-55).
- A library type without a trait is named as the library's: `e.clone()` on
  a `JsonError` says "the library's `JsonError` does not implement
  `Clone`" instead of advising a derive on the library's declaration
  (B-2026-11-09-48).
- Six mistakes Rust habits make in Kāra were diagnosed with no fix that
  `karac fix` applies; each now has one, found by the Rust-ism audit
  (`scripts/mend/rustism_audit.py`) (B-2026-11-09-53):
  - `pub(crate)`, `pub(super)` and `pub(in ..)` are deleted (the default
    is package-wide) and `pub(self)` becomes `private`.
  - An unreachable `match` arm (`_ =>` after every variant) is deleted,
    with its line when it has one to itself.
  - `?` in a `main` returning `()` declares the error the operand carries
    (`Result[(), String]`), `AnyError` when every error is an `Error`, and
    unwraps an `Option` operand or an error that is neither.
  - A tuple struct `struct S(T);` gets named fields (`value`, or `f0`,
    `f1`, ..), and its uses follow: `S(x)` becomes the literal `S { value:
    x }` and `.0` the field. On a `distinct type`, `.0` becomes `.raw()`.
  - `let v = it.collect();`, what `.collect::<Vec<_>>()` leaves once its
    turbofish goes, is annotated `: Vec[T]` with the iterator's item.
  - `impl<T: Add<Output = T>>` is fixed to brackets; an associated-type
    binding inside the list stopped the fix before.
- `text?` on a bare `text: Option[String]` parameter (a borrow, since
  parameters borrow by default) was refused as "'?' operator requires
  `Result` or `Option`, found 'ref Option[String]'", with no fix. It now
  says the `?` would move the `String` out of the borrow and `karac fix`
  writes `text.clone()?`, as for `??`; a borrowed wrapper whose payload
  and error are `Copy` is read and runs (B-2026-11-09-43).
- `Default.default()` is refused as naming no type, with a fix to the
  expected type's own `T.default()` (`let w: W = Default.default();` becomes
  `W.default()`); it was refused as "a type that failed to check is not
  lowered yet" (B-2026-11-09-32).
- A program's inherent impl on a library type that redefines a library
  method (`impl Option[Ordering] { fn is_lt .. }`) draws one error, at the
  program's impl. It also drew a conflicting-impl error placed at the
  library's own impl, past the program's last line, with "in the standard
  library: " repeated six times (B-2026-11-09-29).
- `karac test --help` spells the gate `#[test(requires: [...])]`, as the
  spec does; it said `requires = [...]`, which the parser refuses with a fix
  to the colon.
- A defaulted `i64` literal read back out of a collection it was pushed
  into (`left[k].push(a)`, then `x` of `for x in ref left[k]` as
  `best.min(x + ..)` with `best: i32`) is refused with the same
  `a: i32` annotation `karac fix` applies when the use reads `a` itself; it
  had no edit (kata 2035, B-2026-11-09-15).
- Rust's `binary_search` taken apart as a `Result` says Kāra's returns
  `Option[i64]` and names `partition_point`, and `karac fix` rewrites the
  mechanical shapes: `.unwrap_or_else(|i| i)` to
  `partition_point(|y| y < v)`, another closure body and a `match` or
  `if let` over `Ok(i)`/`Err(i)` to a block that tests the index
  `partition_point` finds. A shape that would evaluate the sequence or
  the value again, or a `Result`-only method, says why it is not
  rewritten (B-2026-11-09-14).

- A `let … else` that destructures an element (`let Json.Array(xs) =
  row[3] else { … };`), or a plain `let` with a struct or variant pattern
  over one, gets the fix `ref row[3]` when its bindings are only read, as
  `let t = row[3];` already did; it was refused with no fix
  (B-2026-11-09-27).
- A call on a type parameter that none of its bounds declares
  (`T.build(n)` under `T: Make`) is refused naming the bounds, where it got
  an internal "a type that failed to check is not lowered yet"
  (B-2026-11-09-4).
- Rust's `scan` closure over a lent state (`|m, x| { *m = (*m).max(x);
  Some(*m) }`) gets one error saying Kāra's closure takes the state by
  value and returns `Some((next_state, item))`, and `karac fix` writes
  `|m, x| { let m = m.max(x); Some((m, m)) }`; it drew six "drop the `*`"
  fixes that left a closure of the wrong type (B-2026-11-08-45).

- `match v.last_mut() { Some(x) if g => body, _ => other }` and
  `if let Some(x) = v.last_mut() { .. }` are rewritten by `karac fix` to
  `if v.len() > 0 and g { .. } else { .. }` through `v[v.len() - 1]`
  (or `v[0]` for `first_mut`) when only `x` reaches the element
  (B-2026-11-08-46).

- A `select` that is a function's tail value no longer draws `must_use`
  warnings on the statements it is rewritten into, and a warning from a
  library body (`recv_timeout`'s) no longer reaches a program's output at a
  line its file does not have; a discarded `select` still warns, once
  (B-2026-11-08-75).

- An undefined `Deque`, `ArrayDeque`, `deque`, `Queue` or `LinkedList` names
  `VecDeque`, and `karac fix` writes it, as `HashMap` names `Map`
  (B-2026-11-08-59).
- **A method that changes a slice in place, called on a local bound from a
  view, names the binding and carries `.to_vec()`.** `let mut b =
  s.bytes(); b.sort()` said only "Slice.sort() requires a mutable slice";
  it now says `let mut` does not make a view writable, and `karac fix`
  writes `s.bytes().to_vec()`, as for `b[0] = 120`, which was reported
  twice and is now reported once (B-2026-11-08-64).

- **`karac fix` carries Rust's `Rc<RefCell<T>>` to a `shared struct`.**
  LeetCode's tree template stopped at "unknown module `std.rc`, did you mean
  `std.io`?". The `use std::rc::Rc;` line's fix now deletes it, declares
  each struct held in an `Rc<RefCell<T>>` a `shared struct` with `mut`
  fields, writes the type as `T` and `Rc::new(RefCell::new(x))` as `x`, and
  drops `.borrow()` / `.borrow_mut()`; `Rc` and `RefCell` elsewhere name
  `shared struct` (B-2026-11-08-65).

- `Ok[i64, String](3)` is refused by `karac check` with the qualified form,
  `Result[i64, String].Ok(..)`: a call takes no type arguments, and the
  brackets were dropped without a word (B-2026-11-08-23).
- **`Json.deserialize` errors name the field, what it wanted and what it
  found, and the line and byte column**, as `Json.parse` does:
  `title: expected a string, found 3 at line 1 column 11`, and
  `expected value at line 2 column 12` where no value starts. They read
  `expected '"' at character 10` before; a service that returns the
  message to its client now tells it which field was wrong
  (B-2026-11-08-27).
- A narrowing refused because a binding's literal kept its default `i64`
  (`let mut b = 0; b += y;` returned as `i32`) names the binding and offers
  its annotation, `let mut b: i32 = 0`, as a machine fix, in place of
  `as i32` at the use (B-2026-11-08-20).
- The same refusal from a literal bound in a tuple (`let mut (l, res) =
  (0, 0)`) or filling an array or vector (`[0; 101]`, `Vec.filled(n, 0)`,
  read back as `v[i]`), and a `min` / `max` argument refused beside such a
  receiver (`res.max(x as i32)`), now offer the literal's suffix, `0i32`
  (B-2026-11-08-53).
- Comparing an `Option[ref T]` with an `Option[T]` whose `T` is not `Copy`
  now offers `.cloned()` as the fix, after the view and `as_slice` fixes
  (B-2026-11-07-54).
- **Another language's first-day words are named, not guessed at.**
  `null` (fixed to `None`), `nil`, `True` / `False` (fixed), Python's
  `range(n)` (fixed to `0..n`) and `def`, Go's `func` (fixed to `fn`),
  `fmt.Println(x)` (fixed to `println(x)`) and `(v, err)` over a `Result`
  each get a message in Kāra's terms. A did-you-mean suggests a value name
  for a value name and, for a name of five letters or fewer, only a
  one-edit neighbour, so `karac fix` no longer rewrites `null` to `Mul` or
  `func main()` to `func; main();` (B-2026-11-07-40).
- **Rust's day-one shapes get the Kāra form, and a fix only where it is the
  one repair.** `std::thread::spawn(..)` names `TaskGroup.spawn` and `par`
  with no fix (the fix used to write a free `spawn`, which the next check
  refused) (B-2026-11-07-41). `Self { x }` in an impl is fixed to the
  type's name, `P { x }`, where `karac fix` used to insert a `;`
  (B-2026-11-07-42). A body whose last statement is `a + b;` of the return
  type is fixed by removing the `;`, and `?` in a `fn main()` returning
  `()` is fixed to `fn main() -> Result[(), AnyError]` ending in `Ok(())`
  (B-2026-11-07-43).
- A dangling borrow return's help (E0509) teaches the borrow-by-default
  spelling, `fn f(x: T) -> ref T { x }`, instead of the `ref T` parameter
  `karac fix` removes.
- A known variant such as `None` in a `match` over a scrutinee that is
  already an error is no longer also reported as a Type-class binding.
- **Three Rust shapes in a program written as Rust get a `karac fix` edit.**
  A `mut arr: Vec<i32>` parameter is fixed to `arr: own Vec[i32]` with
  `let mut arr = arr;` at the top of the body (B-2026-11-08-11).
  `if let Some(&i) = v.last()` is fixed with `.cloned()` on the scrutinee,
  keeping `i` a copy, where the fix used to drop the `&` and make `i` a
  borrow (B-2026-11-08-13). A `usize` size where an `i64` is wanted
  (`Vec.with_capacity(n * 2)` after `let n = x as usize;` over an `f64`) is
  fixed with `as i64`; when the `usize` comes from a cast, type or suffix
  that the same pass fixes to `i64`, the use is left alone
  (B-2026-11-08-16).
- E0411 (a target lacks a resource the call chain uses) cites design.md
  § Effect-driven target gating, the section that states the rule, and
  offers binding a provider only for a resource one can be bound for: not
  `ProcessTable`, `Heap` or the hardware (B-2026-11-08-39).
- A program's own `struct Response { status: i64, body: String, headers:
  Vec[(String, String)] }`, the shape io.md documents for sending headers,
  no longer draws a `prelude_shadow` warning saying the servers' built-in
  paths no longer apply: they serve it (B-2026-11-08-26).
- An error whose message carried its own `error[E_NAME]:` printed two
  headers on one line (`error[typecheck]: f.kara:2:1: error[E_SECRET_TRAIT_FORBIDDEN]: ...`).
  That code is now the one header, `error[E_SECRET_TRAIT_FORBIDDEN]: f.kara:2:1: ...`,
  and `--output=json` gives it as `symbol`, with the message after it
  (B-2026-11-08-41).

### Tooling

- `scripts/effect-audit.py` reads the core library's bodies too (the check
  set them aside before the effect pass, so most were never audited), lists
  the instrument's known misses in `ALLOWED` with a reason each, and
  `--check` exits 1 on any finding (B-2026-12-03-2).
- `karac fix` mends a Rust-shaped package: a
  `Display` built from `write!(f, ..)?` calls becomes a `String` builder;
  `mod x;` lines go; `crate::` and `{self, ..}` imports are rewritten;
  `#[cfg(test)] mod tests { .. }` moves to the file's `_test.kara` with each
  `#[test] fn` a `test "name"` block; `io::Error`, `io::ErrorKind::V`,
  `io::Result[T]`, `fs::read`, `fs::write` of bytes, `OpenOptions::new()`,
  `Path::new(p).exists()`, `e.kind()`, a same-type cast and
  `Metadata.len()` each get a fix. In a package, fixes inside test files are
  found, a rename no longer drops a fix as outside its file, and the files
  are visited again while a round changes any of them, so one run settles
  (B-2026-11-27-90, B-2026-11-27-91, B-2026-11-27-92, B-2026-11-27-93,
  B-2026-11-27-94, B-2026-11-27-97).
- `karac check --output=json` keys `public_function_effects` by each
  function's source path: in a package, a module's `make` is `a.make`, not
  the `make__a` the combined source named it. A standard-library function
  an import brings in is no longer listed: `import std.random` showed
  `next_u64` as the program's own (B-2026-11-25-52).
- `karac fmt` keeps a byte literal in a pattern as written: `b'M' => 0` and
  `b'a'..=b'z'` stayed byte literals in expressions but came out of a pattern
  as `77u8 => 0` and `97u8..=122u8` (B-2026-11-21-48).
- `karac build --target=wasm_*` strips the DWARF sections again, linking
  with wasm-ld's `--strip-debug`: a wasi hello is 65757 B rather than
  964526 B. `KARAC_WASM_KEEP_DEBUG=1`, or `KARAC_DEBUG_INFO`, keeps them
  (B-2026-11-21-18).
- `karac explain operators` no longer quotes the legacy "operator traits
  are stdlib-only" refusal for a user `impl Index`: every operator trait
  takes a user impl, and its rejection 4 now quotes the E0203 missing-method
  error such an impl can still draw (B-2026-11-21-19).
- `KARAC_LLVM_ARGS` forwards raw LLVM `cl::opt` flags to the backend
  again, as clang's `-mllvm` does (`KARAC_LLVM_ARGS=-align-all-functions=8`);
  the v2 backend had dropped it, so a build given it built the default
  (B-2026-11-21-17).
- `karac query monomorphization` counts generic calls inside an f-string
  hole, a struct literal or any other expression; it walked only some
  node kinds and reported 0 for most programs (B-2026-11-21-26).

- `karac migrate shared-to-par` writes code that checks: each use takes the
  field's `lock()` guard (`{ let n_guard = c.n.lock(); *n_guard.value += 1; }`)
  instead of the `lock self.n { }` blocks that did not parse, struct literals
  build `Mutex.new(..)` / `Atomic.new(..)`, methods taking `self` and bindings
  typed through an imported constructor are covered, and atomics drop the
  deprecated ordering argument. `--apply` re-checks the result and restores
  every file when it does not check (B-2026-11-16-285).
- `karac check <file>` and the editor no longer report "expected 'Counter',
  found 'Counter'" in a module that imports a `shared struct` and names it in
  a signature (B-2026-11-17-114).
- The language server answers hover, go-to-definition, completion and
  signature help in a module that imports a sibling module, where every one
  of them answered null: the document is checked as a module of its package,
  and a definition in the sibling module opens that file (B-2026-11-17-71).
- `karac run --output=json` prints one JSON document (B-2026-11-16-283).
- `karac build --output=jsonl` skips `codegen` with its blocking diagnostics
  on a failing build, and `program_effects` is `null` when effect analysis
  reported an error (B-2026-11-16-286).
- `karac fix` exits 1 when the file still has an error it cannot fix;
  `cache key` takes `--pkg x`; `karac debug` renders the panic record
  `run --output=json` prints; the top-level help drops `--sequential` and
  spells `install path=...`; `check --platform=all` / `--targets=all` report
  on stderr as a file's sweep does (B-2026-11-16-287).

- `karac build -O0` to `-O3` choose the optimization level, as design.md
  § 16 says; only `KARAC_OPT_LEVEL` did (B-2026-11-16-218).
- A package's `[build] targets` name what a plain `karac build` builds: each
  of them, in order, into `dist/<target>/`, where only the host was built
  (B-2026-11-16-219).
- `karac run --manifest <path> file.kara` gives the file the dependencies
  of the package that manifest names, as a script inside that package gets
  them (design.md § 4, Finding the package); the manifest was read and its
  dependencies dropped, so `import dep.f;` was an unknown module
  (B-2026-11-16-198).
- `karac build --target-cpu=native` builds for the build host's CPU and
  its features, which `--target-features` then adjusts (design.md § CPU
  baseline); it was refused as an unknown CPU. A wasm or cross build
  refuses it by name. `--target-cpu=help` prints its header once, names
  `native`, and carries the wasm32 registry after the host's
  (B-2026-11-16-199).
- `karac fmt` keeps a `///` before a function's first parameter, or before
  a method's receiver, where it was: it moved it into the function's body,
  where it documents nothing and `karac check` warned that it is discarded
  (B-2026-11-15-26).

- A `let` binding after a `#[derive]`d type had no type on hover: the
  derive's items were spliced in numbered from zero, so the program's own
  nodes after the type were renumbered away from the ids the type checker's
  tables are keyed by. Spliced items now take fresh ids.

- `karac fmt` keeps a comment beside the parameter or call argument it
  follows: such a list is laid out one element per line, where the comment
  used to move into the body or to the end of the statement
  (B-2026-11-07-44).

- `kara-lsp` completion checks the buffer against the library it reaches,
  as `karac check` does, and takes what the rest of the library offers
  from the whole library checked once a process: completion on a 5-line
  buffer went from 120-165 ms to about 32 ms after the first request
  (about 190 ms), with the same entries (B-2026-11-09-28).

---

## 0.8.1 (beta) — 2026-11-07

Fixes only. Several close soundness holes, so programs that were wrongly
accepted by 0.8.0 are now refused, each with a fix-it.

### Programs 0.8.0 accepted that are now refused

- **Branches of different numeric types no longer join.** `if c { a_i32 }
  else { b_i64 }` and a `match` with a `u8` arm beside an `i64` one were
  typed as one of the two; design.md §8's LUB rule 4 gives them no join.
  Annotate the binding (`let v: i64 = if ..`), where each branch widens. A
  branch that is a literal, or an `if` or `match` of literals, still takes
  its sibling's type (B-2026-11-06-15).
- **A bounded struct's literal meets its bound without an annotation.**
  `let p = Pair { a: Q {}, b: Q {} }` with `struct Pair[T: Ord]` (or
  `where T: Ord`) was accepted when `Q` has no `Ord` (B-2026-11-06-15).
- **`Atomic[T]` holds only `bool`, `i32`, `i64`, `u32` and `u64`**
  (library/concurrency.md § Atomics). `Atomic[i8]`, `u8`, `i16`, `u16`,
  `usize`, `isize`, a 128-bit integer and a raw pointer were accepted, and
  `Atomic[i128]` failed to link under AddressSanitizer
  (B-2026-11-07-21).
- **A match on another package's `#[non_exhaustive]` enum needs a wildcard
  arm,** even when it names every variant, and wherever the enum sits in
  the scrutinee (`Err(DecodeError.InvalidLength)`); `karac fix` adds it. A
  user package's types are covered now, not only the standard library's,
  and so are the struct literal and the struct pattern without `..`
  (B-2026-11-07-23).
- **A literal range bound must fit the scrutinee's type,** as a literal
  pattern must: `1i32..=300i32` on an `i8` and `-1..=3` on a `u8` were
  accepted (B-2026-11-06-15).
- **A `String` building method on a `Str`.** `push_str`, `push`, `extend`,
  `clear`, `pop`, `truncate` and `reserve` on a `Str` view (a parameter, a
  literal, a slice) passed `karac check` and then failed on every backend
  with an internal error. They are refused at check with a hint to call
  `.to_string()` for an owned `String` first, as docs/library/strings.md
  says (B-2026-11-06-31).
- **A type nothing in the body fixes.** `let v = Vec.new();` used only for
  `v.len()`, a channel whose element type nothing names, and a closure whose
  parameter is never typed (`let f = |x| x;` never called) are refused at the
  end of the body with "cannot infer type parameter ..." or "cannot infer
  closure parameter type", as design.md § Type inference says
  (B-2026-11-06-15). Annotate the binding or use the value.
- **A multi-segment attribute path outside the compiler's namespaces.**
  `#[tool::name]` was dropped silently; attribute paths have one segment in
  v1, apart from `karac::` (the protobuf derive's `#[karac::proto]` and
  `#[karac::field]`) and `diagnostic::`, and an unknown `karac::` name is
  refused too (design.md § Attributes, B-2026-11-05-17).
- **A derive helper where no derive reads it.** `#[serde(...)]` outside a
  struct, an enum, a field or a variant, and `#[karac::proto]` /
  `#[karac::field]` off a field, were dropped silently; they are
  `E_HELPER_ATTRIBUTE_INVALID_POSITION`.
- **`karac check` borrow-checks functions nothing calls yet, and libraries.**
  The MIR move and borrow checks ran only on what `main` reaches, so a
  library's `pub fn bad() -> Str { let s = ..; s.as_str() }` checked clean
  and was refused at its first caller's build. Every non-generic function of
  the program is now checked, with or without a `main` (B-2026-11-04-56).
- **A function or `dyn` value that crosses a task must say so.** An erased
  `Fn` / `MutFn` / `OnceFn` type, or a `dyn T`, is `CrossTask` only when
  written `Fn(A) -> R + CrossTask` / `dyn T + CrossTask`, and an unmarked one
  may not reach a task or `par` branch even as a view (core-semantics §6.3;
  B-2026-11-01-26, B-2026-11-02-12). `karac fix` adds the marker where the
  type is declared. `Server.serve*` handlers and `std.time.timeout` take
  marked parameters; a closure literal passed directly needs no change.
  A collection of unmarked function values (`Vec[Fn() -> i64]`) cannot be
  passed where the marked form is expected; mark the collection's type, and
  each push is checked (B-2026-11-02-14). The type-mismatch error names the
  missing marker (B-2026-11-02-13).
  The same holds through generic calls, `collect()` and `mem.replace` /
  `mem.swap` (B-2026-11-02-15), and through every generic method,
  associated function and closure result (B-2026-11-02-18).
- **A task spawned inside `with_provider` onto a `TaskGroup` made outside it**
  is refused, since it could outlive the provider (§14.5, B-2026-11-01-27).
- **A task that reads a `Copy` local borrows it** until the group joins, so a
  later write is refused; copy it first, `let c = k;` (§9.1, B-2026-11-01-32).
- **`with_provider` moves its provider**, so a later use is E0500 (§14.4,
  B-2026-11-01-33).
- **`m[key] = key.len()` with a moved key** is E0500 with a hoist fix-it,
  because the key moves before the value runs (§8.2, B-2026-11-01-46).
- **Writing a map's key through `iter_mut()`** (`for (k, v) in
  m.iter_mut() { k.push_str("x"); }`) is refused: `iter_mut()` over a `Map` or
  `SortedMap` yields `(ref K, mut ref V)` (collections.md), and a key changed
  in place breaks the map's hash or order. `remove` and `insert` instead.
  The value binding is now a `mut ref V` for a `Copy` `V` too, so `*v = 9`
  writes it and `v = 9` gets the auto-deref diagnostic (B-2026-11-03-17).
- An or-pattern whose alternatives bind different names (`A(x) | B(y)`)
  is refused (design.md §5 Or-patterns; B-2026-11-04-60).
- `struct Marker;` is refused; a struct with no fields is `struct Marker {}`
  (design.md §5 Structs), which `karac fix` writes (B-2026-11-04-60).
- **Function kinds (design.md §7).** Calling an `OnceFn` local twice is
  E0500, and the error names the capture that makes it `OnceFn`; `|| s`,
  which returns its capture, is one (B-2026-11-04-67). A function value that
  is not a closure literal or a function name (a call's result, an `own` or
  `escaping` parameter) is move-only, so `let h2 = h;` moves `h`. Calling a
  local `MutFn` needs `let mut`, and a bare `OnceFn` parameter cannot be
  called (`own OnceFn`); `karac fix` writes both (B-2026-11-04-69). Passing
  a `MutFn` local to an owned parameter (`own MutFn()` or `escaping`) moves
  it, so `take(f); take(f);` is a use after move (B-2026-11-05-2).
- A UFCS call to a `mut ref self` method marks its receiver,
  `Counter.bump(mut c)`, and `own` is not written beside `escaping`; `karac
  fix` writes both (B-2026-11-04-69).
- **Soundness holes in borrowing and tasks.** Each was accepted and is now
  refused: a `self` method that returns a borrowed argument as its
  result (B-2026-11-02-28); a non-escaping `Fn` parameter captured by a
  returned closure (B-2026-11-02-31); a closure in a let-bound tuple
  treated as non-escaping (B-2026-11-02-39); a `shared` handle entering a
  `par` branch through a local closure (B-2026-11-03-8); a `Map` key
  written through `iter_mut()` (B-2026-11-03-26); a view (`ref T`) sent
  through a channel, which read freed memory at run time
  (B-2026-11-02-27); `Option.take` / `replace` / `get_or_insert` through
  a borrowed place (B-2026-11-07-16).
- **Effects are charged where the spec charges them.** A `?` charges its
  `From` conversion's effects (B-2026-11-04-18); a call charges the
  callee's declared contract, not its body's (B-2026-11-04-26); two `par`
  branches that write the same user-declared resource conflict
  (B-2026-11-04-25); a declared clause is verified on private functions
  and trait default methods (B-2026-11-04-27); a `dyn` value's drop
  charges its drop glue's effects (B-2026-11-01-39);
  `#[no_effect(allocates(Heap))]` sees `to_vec`, `to_string`, f-strings
  and collection literals (B-2026-11-04-28); integer `/`, `%` and
  checked overflow count as `panics` (B-2026-11-04-29).
- **Trait and type rules.** `Copy` beside `Drop` on one type (the drop
  ran once per copy, B-2026-11-06-24); a derive beside a manual impl of
  the same trait, `#[derive(Drop)]`, an impl for `dyn Trait`, `clone(own
  self)` and an unknown associated binding in a bound
  (B-2026-11-06-27); overlapping impls and an inherent impl on a standard
  type (B-2026-11-04-14, -15); `dbg` of a type without `Debug`, and a
  derived `Debug` or `Clone` on a generic type whose arguments lack it
  (B-2026-11-07-11).
- **Names.** `let`, `for`, closure and pattern bindings must be
  value-class (lower case), as parameters already were (E0127); a type or
  constant name may not start with `_` (B-2026-11-06-18).
- **Constants are evaluated at compile time.** An integer, bool or char
  initializer that overflows, divides by zero or shifts out of width is a
  check error: `const SH: i32 = 1 << 40` read as 0, and `i64.MAX + 1` or
  `1 / 0` read 0 or panicked at each use (B-2026-11-06-20). A cycle between constants is an error instead of a
  compiler stack overflow (B-2026-11-06-19), and polymorphic recursion
  is refused instead of hanging the compiler (B-2026-11-06-12).
- A process spawn is refused on `wasm_wasi` by `karac check
  --targets=all` and a two-target build (B-2026-11-05-11).

### Deprecated (errors at the next minor release)

Each still compiles in 0.8.x with a `deprecated` warning and a
`karac fix` edit; the next minor release refuses it.

- **An implied derive.** `Copy` without `Clone`, `Eq` or `PartialOrd`
  without `PartialEq`, `Ord` without `PartialOrd` and `Eq`: the compiler
  fills the missing derive in and warns (W0245); `karac fix` writes it
  (design.md §9, B-2026-11-06-27, tracked by B-2026-11-07-10).
- **An f-string nested inside an f-string's hole.** When the hole is the
  inner f-string alone, `karac fix` writes its text in place
  (design.md §3, B-2026-11-06-18, tracked by B-2026-11-07-32).
- **`mut` on a field of a plain struct or enum.** Mutability belongs to
  the binding; `karac fix` deletes the field's `mut` (design.md §5,
  tracked by B-2026-11-04-79).

### Changed

- **`karac fmt` puts each `impl` and `trait` body in canonical order**
  (design.md § Canonical formatting): associated types first, then functions
  without `self` (constructors such as `new`), then methods, each group
  alphabetical. Doc comments, comments and attributes travel with their
  item. A formatted program whose members were in another order changes at
  its next `karac fmt` (B-2026-11-05-32).
- **Build output paths follow the spec.** In a package, `karac build` writes
  `dist/native/<pkg>` and `karac build --target=wasm_wasi` writes
  `dist/wasm/<pkg>.wasm` (design.md § 16). They were `dist/<pkg>` and
  `dist/<pkg>.wasm`, so a script that runs the built binary needs the new
  path. `karac install` takes the binary from the new place
  (B-2026-11-05-12).
- **`karac check --targets=all` checks the v1 targets**, native and
  wasm_wasi, plus any target an item in the file or package is gated on. It
  also checked wasm_browser and gpu, and gpu refuses any program that
  prints, so hello world failed it (B-2026-11-05-12).
- **`[profile.release]` sets the CPU baseline.** Its `target-cpu`,
  `target-features` and `cpu-baseline` are the manifest rung of each
  precedence chain (design.md § Build profiles); the table was ignored as
  an unknown key. The older `[release]` spelling is still read, with a
  warning, and a key in `[profile.release]` wins (B-2026-11-05-12).
- `karac build --target-cpu=help` and `--target-features=help` print their
  listing on stdout, not stderr (B-2026-11-05-12).
- `karac check --output=json` on a package with several targets prints one
  object, each target's own findings tagged with the target and those on
  every target once under `shared_diagnostics`, as a file check already
  did. It printed one untagged object per target (B-2026-11-05-12).
- **A package reports in the shapes a file does.** `karac check
  --output=jsonl` on a package member, `karac build --output=jsonl` and
  `karac run --output=jsonl` in a package stream `build_start`, phase
  events, `diagnostic` events with ids and `build_complete`, and a member's
  check runs every phase, so an ownership error after a type error is
  reported. `--output=json` is the batch document, with ids and
  `program_effects`. A member check printed bare `type_error` lines and
  stopped at the type checker, and a package build printed its entries with
  no `type` (design.md § 17, B-2026-11-05-26).
- **JSON diagnostics have one fix shape.** Every machine-applicable fix is a
  hint in the spec's form, `hints: [{"description", "diff": {"file", "line",
  "old", "new"}}]`, with the byte-level edits it summarizes as
  `replacement` (one edit) or `fix_diff` (several), on a file and a package
  alike. The `fix_it` object and `fixes` array a 0.8.0 type-check record
  carried beside its `replacement` are gone, so a tool that reads them reads
  `replacement` instead (design.md § 17, B-2026-11-05-30).
- **Comparisons see through `ref`.** `==`, `!=`, `<`, `<=`, `>` and `>=`
  compare the values whether either side is `T`, `ref T` or `mut ref T`,
  for any `T`, and move neither; arithmetic keeps its Copy-only rule
  (design.md § No automatic dereference in operators, B-2026-11-05-1).
- **The Linux tarballs need glibc 2.35, not 2.39.** They are built on
  Ubuntu 22.04 and the release checks every binary's symbol versions, so
  they start on Ubuntu 22.04 and Debian 12, where 0.8.0's did not. RHEL 9
  and Amazon Linux 2023 (glibc 2.34) still build from source
  (B-2026-11-07-48). README's Install section gives the
  download, checksum and PATH steps (B-2026-11-07-49).
- `"hello".substring(-5, 2)` clamps the start to 0 and gives `"he"`, as
  strings.md says; it gave `""` (B-2026-11-03-16).
- `karac fmt` keeps a one-element tuple type's comma (`(i64,)`), which it
  dropped (B-2026-11-05-14).

### Added

- **Every JSON diagnostic carries a `concept` id** naming the spec section
  that specifies it (design.md § 17 Concept ids, 45 ids), and `karac
  explain ownership/move-semantics` names those sections and the codes that
  carry the id. `karac explain src/order.kara.process` reports a function's
  effects, each with the chain of calls that gives it, and each parameter's
  declared mode beside the weakest mode its body needs (B-2026-11-05-28).

- **The empty effect clause `with ()` on a function type.** A field or
  collection element typed `Fn(A) -> R with ()` holds only values whose
  effects are default-permitted (`allocates(Heap)`, `panics`), and a call
  through it has none, so two `par` branches calling stored pure callbacks
  do not conflict (design.md § How a call through a function value gets its
  effects; B-2026-11-03-1). It is a parse error on a `fn` declaration,
  with a fix-it that removes it. Storing a value into a field of an
  unannotated struct local is now checked against the field's clause too.
- **The release bundle builds wasm.** It now ships the wasm runtime archives
  and the wasi-libc they link with under `lib/`, so
  `karac build --target=wasm_wasi` needs only a wasm linker: the `rust-lld`
  of any rustup toolchain (no wasm target needed), or LLVM's `wasm-ld`. A
  karac built from source looks for wasi-libc in three places, in order:
  the bundle, the `rustc` on PATH, then the toolchain karac was built with.
  Before, it looked only at the `rustc` on PATH, so a wasm build outside
  the repository failed unless `RUSTUP_TOOLCHAIN` was pinned
  (B-2026-11-05-12).
- **The five style lints `karac fix` applies** (design.md § `karac fix` and
  `karac explain`, B-2026-11-05-31). Each is a lint (`W0295`) with a
  machine-applicable fix, off in `check`, `build` and `run` and on in
  `karac fix` (`-W NAME` shows one anywhere): `counter_while_loop` turns
  `let mut i = a; while i < b { ..; i += 1; }` into `for i in a..b { .. }`,
  `manual_compound_assign` turns `x = x + e` into `x += e` on a number (and
  on a `String` for `+`),
  `needless_return` turns a function's final `return e;` into `e`,
  `redundant_literal_method` removes `.to_string()` on a string literal and
  `.iter()` on an array literal a `for` iterates, and `redundant_ref_param`
  removes `ref` from a parameter's type. Each stays silent where the rewrite
  would not mean the same (the counter read after the loop, a `continue`, a
  bound the body changes), and `karac lint --list` lists them.
- Script mode's implicit `main` returns `Result`, so a top-level `?`
  works (B-2026-11-04-19). A nested module imports as itself (`import
  db.connection;`, B-2026-11-04-21). A struct pattern with `..` destructures
  a parameter (B-2026-11-04-63). A blanket impl of the program's own trait
  is found (B-2026-11-04-16).
- Library: `Vec.drain(range)` (B-2026-11-04-77), `Vec.rotate_left` /
  `rotate_right` (B-2026-11-06-35), `Slice.iter_mut` (B-2026-11-06-37),
  `.step_by(n).rev()` over a range (B-2026-11-05-35), `RangeTo`,
  `RangeToInclusive` and `RangeFull` as values and types
  (B-2026-11-05-37), `CString.from_bytes` and `CString`'s `to_str` /
  `to_string` (B-2026-11-06-32), `Option.from` / `Result.from`
  (B-2026-11-07-11), and reading or upgrading a `weak T` through a `ref`
  binding (B-2026-11-07-7).
- The debugger contract's runtime records: a JSONL panic event under
  `karac run` and `karac test`, spawn-site ids, parent frames, task effect
  summaries and the peer a task waits on (B-2026-11-05-18, -34, -36).

### Wrong behaviour fixed

- `import std.sync.{RecvTimeoutError, SendTimeoutError}` names the two
  timeout errors; it was refused as `std.sync has no item`
  (B-2026-11-07-21).
- A struct literal of another package's struct may name its `pub` fields
  again: `Opts { port: 1 }` with `pub port` was refused with E0111 since the
  literal check for B-2026-11-04-46 (B-2026-11-07-22).
- **A client that drops its connection never ends a server.** A compiled
  program now ignores `SIGPIPE` from the start, as the interpreter does, so
  an HTTPS client that disconnects without `close_notify` fails only its own
  connection; the server died with signal 13 and refused the next client
  (B-2026-11-07-25).
- **A server reads an absolute-form target as its path.** `GET
  http://example.com/z?k=v` gives `path()` `/z`, and `/` with no path, as
  `Request.new` does (B-2026-11-07-26). A request line or header that does not
  parse is answered `400 Bad Request` without calling the handler, and the
  connection closes (docs/library/io.md).
- **A generic function's `impl Iterator` collects.** `fn evs[T](xs: own
  Vec[T]) -> impl Iterator[Item = T]` then `evs(v).collect()` failed with
  "the method call `.collect` with no resolved callee is not lowered yet"
  on every backend; `count` worked. The witness is now read at the caller's
  type arguments (B-2026-11-06-26).
- **Const generic parameters work in function bodies.** In
  `fn f[const N: i64](a: Array[i64, N])`, `N` is now the instance's value
  (`N`, `N - 1`, `[0; N]`), and a parameter only the return type names is
  solved from the annotation (`let z: Array[i64, 4] = zeros();`). Each
  length is its own instance, so `a.len()`, `a[0]` and `for x in a` compile
  under `karac run` and `karac build`. Before, the instance dropped `N`
  and these failed with `has no layout` or `index into non-array`
  (design.md § Const generic parameters, B-2026-11-06-14, B-2026-11-06-17).
- **A named constant in a pattern compares against its value.** With
  `const LIMIT: i64 = 3`, `match x { LIMIT => .., _ => .. }` bound a new
  `LIMIT` and took that arm for every `x`, on every backend; so did
  `Some(LIMIT)`, a `Str` constant and `if let LIMIT = 5`. A constant now
  matches only its value, an integer type's limit (`i64.MAX`) is accepted
  as one, and a constant with neither an integer or `char` type nor a
  literal value is refused (design.md § Pattern matching, B-2026-11-06-16).
- A type parameter that only a call's result names is solved by a later use
  in the body: `let mut h = PriorityQueue.new(); h.push((3, 1))`, a
  `Bag.new()` from `impl[T] Bag[T]` followed by `b.push(x)`, and
  `fn empty[T]() -> Vec[T]` followed by `v.push(3)` were refused at the `let`
  with "cannot infer type parameter 'T'". One nothing in the body solves is
  still refused, at the call, and the impl's bounds are checked against the
  type the later use fixed (design.md § Type inference, B-2026-11-06-7).
- The same holds for a binding of `None` or `Ok(..)` (`let mut best = None;`
  then `best = Some(x)`), for a call whose result is the bare parameter
  (`let x = make(); let y: i64 = x;`), and for a call inside a generic
  function whose own parameter has the same name (`Bag.new()` inside
  `fn g[T]`, which read the Bag's `T` as `g`'s) (B-2026-11-06-11).
- A comparison or arithmetic operand whose type is still open is fixed by
  the other operand: `x > best.unwrap()` after `let mut best = None;` was
  refused with "cannot compare 'i64' and '?T0'". A bare `collect()` handed to
  a generic collection parameter (`largest(it.collect())` over
  `fn largest[T](v: Vec[T])`) builds that collection of the iterator's items;
  it stopped with an internal "UnknownParam("T") is not lowered yet"
  (design.md § Type inference, B-2026-11-06-13).
- **`let` can destructure a `shared` value.** `let H { xs, n } = h` on a
  `shared struct H` was refused with ``struct pattern `H` used but type is
  `H` `` though `match` accepted it. It now binds a non-`Copy` part as a `ref`
  into the value, as `match` does, and leaves the handle intact (core
  semantics §4.6, B-2026-11-06-10).
- A `for` over an open range `lo..` now overflows when it steps past the
  type's largest value. It used to wrap: `for b in 254u8..` went 254, 255,
  0, 1, and the interpreter refused the loop. `RangeFrom` now gives out the
  type's largest value before overflowing on the next one. It used to
  overflow one value early (design.md § Ranges, B-2026-11-05-20).
- A tuple of integer literals takes its slot's integer types: as a key of a
  narrow-tuple collection (`s.contains((1, 2))` on a `SortedSet[(i32, i32)]`,
  `m.get((1, 2))`, `v.contains(..)`) it was built as `(i64, i64)` and never
  found on compiled code, and `a == (1, 2)` with `a: (i32, i32)` stopped
  with invalid MIR (design.md § Numeric literals, B-2026-11-04-82).
- An assignment whose place starts with a call, or is a `Map` index with a
  `Copy` key, evaluates the place before the value (§8.2; B-2026-11-01-16,
  -28, -29).
- A temporary in a `match` guard drops at the end of the guard (§7,
  B-2026-11-01-30).
- Cancelling a task while it waits inside a `par` no longer leaks
  (B-2026-11-02-1).
- `let x: i64 = None?;` no longer stops `karac run` with invalid MIR
  (B-2026-11-01-31).
- Trait calls resolve through the bound and the named trait (design.md §9).
  `T.label()` under `T: Named` calls `Named`'s function, not an inherent
  one of the same name (B-2026-11-04-9). UFCS on a program trait
  (`A.m(s)`) is accepted and calls `A`'s impl, also when a second trait
  has an `m` and in a generic body under `T: A + B` (B-2026-11-04-8).
  `x.m()` under one bound no longer fails when the type has another trait's
  `m` (B-2026-11-04-11). A program's associated function named `name` (or
  any other reflection method) is no longer run as reflection
  (B-2026-11-04-10).
- Struct fields follow the three visibility levels of design.md §5: a field
  with no keyword is visible in its whole package, `private` limits it to
  files in its directory, and `pub` exports it. 0.8.0 refused an unmarked
  field outside its own file and did not parse `private` on a field
  (B-2026-11-04-22).
- Of several `From` impls on one type, `T.from(x)` calls the one `x`'s type
  names; it called the first whatever the argument (B-2026-11-04-47).
- A struct literal that names a field not visible where it is written (a
  `private` field from another directory) is refused, `E0111`, as a read of
  that field already was (B-2026-11-04-46).
- `karac fmt` keeps the parentheses of `x @ (1 | 2)`; it wrote
  `x @ 1 | 2`, which binds `x` in the first alternative only.
- `let mut f = f;` rebinds an `own MutFn` parameter, the spelling design.md
  §7 prescribes; it was refused as storing a non-escaping value
  (B-2026-11-04-62). A closure that prints a capture is an `Fn`, so it may
  escape into an `Fn` slot (B-2026-11-04-65).
- A default parameter value may name a function, `g: Fn(i64) -> i64 = id`
  (B-2026-11-04-68), and `v == []` gives `[]` the element type of `v`
  (B-2026-11-04-75).
- `assert`, `assert_eq` and `assert_ne` borrow their operands, so a `Vec`
  or `String` compared by `assert_eq(v, e)` is still usable afterwards; it
  was moved, with a `.clone()` fix (B-2026-11-05-8).
- Definite assignment ignores a branch that diverges: `if k > 0 { x = k; }
  else { return 0; }` (or `panic`, or a panicking `match` arm) leaves `x`
  assigned, and a `loop` whose only `break` follows the assignment inside
  an `if` does too (B-2026-11-05-22).
- `freeze r` is accepted after a value built in place is pushed into a
  field of `r` (`r.kids.push(Nd { .. })`), which makes no second handle
  (B-2026-11-05-6).
- In a trait's default method, `self.m()` calls that trait's `m` in every
  impl the default is copied into, even when the type implements another
  trait with an `m`; it was refused as ambiguous (B-2026-11-04-40).
- **Miscompiles.** A `Map` index place, or a place rooted in any call,
  evaluates before the assigned value, as core-semantics §8.2 says
  (B-2026-11-01-28, -29); `mem.swap` and `Option.replace` on `Fn` values
  holding closure literals (B-2026-11-02-19); `ref`-element natives such
  as `Vec[ref String].fill` and `SortedSet[ref String]` iteration
  (B-2026-11-02-38); `#[target]` on impl members, fields and variants
  (B-2026-11-06-22); a generic function passed as an `Fn` value
  (B-2026-11-07-2).
- **Crashes.** `BufReader.read_line` / `read_to_string` into a string
  that started as a literal segfaulted (B-2026-11-07-19); `Client.get` /
  `post` under a `Network` fake (B-2026-11-03-18); a string or integer
  literal stored into a `ref` slot (B-2026-11-02-37); `m.get_or(k, "lit")`
  on a `Map[String, String]` (B-2026-11-05-38); parallel assignment
  `a, b = b, a` in a package panicked the compiler (B-2026-11-05-19);
  deeply nested blocks ran the parser out of memory (B-2026-11-02-25);
  `mem.replace` on an `Fn` local (B-2026-11-02-16); a private type named
  like a library one (`struct Sender`, B-2026-11-07-6).
- **An early exit in `par {}` cancels the branches after it**, as
  core-semantics §11.7 says; they ran to completion. They are torn down at
  their next wait, running their `defer`s (B-2026-11-07-38).
- **Accepted by check, refused at run or build, now run.** Mixed-width
  compound assignment (`total_i64 += n_i32`, B-2026-11-04-59); or-patterns
  binding under a guard and two other pattern shapes (B-2026-11-04-57);
  `self.raw()` on a borrowed `distinct` value (B-2026-11-04-48); a trait
  default method reached through a blanket impl (B-2026-11-04-49); an
  impl on a type alias (B-2026-11-04-50); cloning a `Vec` of `Fn` values
  (B-2026-11-03-3); a receiver of `Fn + CrossTask` values iterated with
  `for` (B-2026-11-04-4); a closure over dotted unit variants stored as
  `Fn` (B-2026-11-07-13); provider-writing closures as `Fn` values and in
  runtime-run closures (B-2026-10-30-3, -5).
- **Interpreter and compiled code agree.** A negative capacity
  (B-2026-11-03-15); a non-HTTP URL scheme is refused by the compiled
  client too (B-2026-11-07-28); requests through a CONNECT tunnel
  (B-2026-11-07-29); `karac test` accepts what `karac check` accepts
  (B-2026-10-30-4).
- `match (self, other)` in a `ref self` method is no longer refused as a
  move (B-2026-11-07-51). `impl Ord` without `PartialOrd` offers the missing
  impl as a fix (B-2026-11-07-52), and `Dict` suggests `Map`
  (B-2026-11-07-53).
- About 40 more programs 0.8.0 wrongly refused are accepted, most of them
  borrow-check and effect-check false positives (moves after iterator
  chains, disjoint field writes in tasks, closures per branch, operator
  impls and `std.*` imports in a package). The ledger rows are the list.

### Diagnostics

- `cannot infer const parameter 'N'` no longer suggests call-site generic
  arguments (`f[..., 8](...)`), which design.md §8 rules out; it asks for
  an annotation on the binding (B-2026-11-06-14).
- **E0400 explains itself and `karac fix` declares the effects.** Its JSON
  record carries `inferred_effects`, `declared_effects` and a `derivation`,
  the call chain that brought in each undeclared effect (design.md §17
  rule 5). Its fix adds the effects to the `with` clause, or writes the
  clause, so `karac fix` resolves it. A non-exhaustive match on an enum, a
  bool or a tuple of them is fixed with every missing arm in one edit, not
  one arm per run. `karac query effects` and `query ownership` answer with
  a `derivation`, and `karac query queries` with no target reports the
  package in the current directory (B-2026-11-05-29).
- **`karac query` and `karac explain <file>.<item>` see the program `karac
  check` sees.** A program naming a library type (`WsMessage`, as the `karac
  new` scaffold does) was refused with `undefined type`. Both now run with
  the library and the core rules, and answer about the program's own
  functions only, so a bare parameter reads as the borrow it is and a loop
  over a borrowed `Vec` gets its layout query (B-2026-11-06-5).
- `karac query queries`, `query cost-summary` and `query ownership` report
  no RC fallback. Core semantics §6.4 removed it, and where it would have
  fired `karac check` reports the move, so the `rc_fallback_decision`
  (keep_rc / prefer_rc), the `rc_ops` count and the `rc_values` list it
  showed described sharing no build performs (B-2026-11-06-9).
- `#[allow(unfulfilled_lint_expectation)]` on a function or impl covers an
  `#[expect]` on a statement inside it; `-A` / `-W` / `-D` / `-F` naming no
  lint warns `unknown_lint`, as an attribute does; an unknown lint and an
  unfulfilled expectation print one level in their label; and `karac
  explain` answers the spec's symbolic codes (`E_NOT_CROSS_TASK`,
  `E_DUPLICATE_LINT_LEVEL`, ...), the last now with its own code, E0006
  (B-2026-11-05-17).
- `--output=json` and `--output=jsonl` stop a file at 20 primary errors and
  report the rest in a `truncated` marker (design.md §17 rule 3), and
  `--emit-timings=<file>` writes the phase times there as JSON
  (B-2026-11-05-17).
- `karac check --output=jsonl` streams every diagnostic the batch
  `--output=json` document lists, as `diagnostic` events with the same ids
  at each phase's boundary; it printed only parse errors, and those without
  a `type`. `phase_complete` counts errors, warnings and notes from them,
  `build_complete.total_errors` is their sum, a skipped phase names the
  errors that blocked it, and `build_start` carries a `build_id`, a
  timestamp and the arguments (B-2026-11-05-13).
- `karac check --output=jsonl | head` and `karac test | head` end quietly
  with status 141 when the reader goes; they panicked on the closed pipe
  (B-2026-11-05-9, B-2026-11-05-13).
- A failed `assert_eq` / `assert_ne` in `karac test` reports its `left:`
  and `right:` values in the `test_fail` message, and both refuse operands
  whose type has no `Debug`, which they could not print (design.md §14,
  B-2026-11-05-9).
- E_NOT_CROSS_TASK on a value that only contains a `shared` handle names
  its type as such and adds a note with the field path to the handle
  (`at field path inner.cache`); it called the value "a `shared` handle"
  (B-2026-11-05-6).

- `#[track_caller]` on a program's own function now works: a panic inside
  it, or inside a tracked function it calls, is reported at the call into
  it, on stderr and in `TaskFailed.Panicked`'s `location` (design.md §10,
  B-2026-11-04-20). It was accepted and ignored.
- `#[gpu]` and `comptime` outside a `#[derive]` backer draw the
  `later_track` warning (W0292): they run with today's meaning, but are not
  covered by 0.8's compatibility promise (§13, B-2026-11-01-41).
- Fewer false refusals: `par` inside a task (B-2026-11-01-37), closures that
  write a field through a `mut ref` parameter (-34), `Copy` arguments a
  later argument writes (-35, -38), handles bound out of a `ref` scrutinee
  (-3).
- §11.2 now states that v1 has no index-disjointness check: two `par`
  branches writing elements of one `Vec` conflict; split it with
  `split_at_mut` (B-2026-11-01-40, relocated to `deferred.md`).
- `return` inside a `par` branch or `par for` body is accepted, per
  core-semantics §11.7 (B-2026-11-02-35).
- Mixed-width operands are accepted: the narrower operand of an arithmetic
  or bitwise operator widens within its kind (`u8 + i64`, `f32 + f64`), per
  design.md § Mixed-width operands. Integer with float, and a pair where
  neither type holds the other (`i32 + u32`), are still refused. A cast the
  widening makes redundant (`u as i64 + w`) draws `lossless_cast`, and
  `karac fix` deletes it (B-2026-11-03-12).
- A literal returned from a closure inside `Ok` / `Err` / `Some` solves the
  callee's type parameter: `c.or_else(|e| Err(0))` is accepted
  (B-2026-11-03-14).
- `vec![a, b]` is a deprecated spelling of the list literal: `karac check`
  warns (`deprecated`) and `karac fix` rewrites it to `[a, b]`, `vec![v; n]`
  to `Vec.filled(n, v)` and `vec![]` to `Vec.new()` (design.md § Collection
  literals). It still compiles as before.
- More Rust spellings carry a `karac fix` edit that reaches a program that
  parses: generic parameters in angle brackets on a declaration
  (`struct Bx<T>`, `impl<T>`, B-2026-11-04-6), `&[T]` / `&mut [T]` as
  `Slice[T]` / `mut Slice[T]` in one edit, `Box<dyn Fn(A) -> R>` as the
  function type `Fn(A) -> R` (B-2026-11-04-7), and `Box::new(e)` as `e`,
  which `karac fix` used to rename to `Hex.new(e)` (B-2026-11-04-43).
- In a multi-file project, a type error names a type from another module by
  its path (`a.P`, not the internal `P__a`), quotes the file's own line and
  puts the caret under it (B-2026-11-04-24). An expected type is no longer
  shown as a borrow (`'Map[..]'`, not `'ref Map[..]'`) when the borrow is not
  what differs.
- A field read from where it is not visible is coded `E0111
  PrivateItemAccess`, as design.md §4 says, not `E0221` (B-2026-11-04-46).
- A `for` over a borrowed iterator parameter (`it: I` or `it: mut ref I`
  with `I: Iterator`, or `it: impl Iterator[..]`) is refused at `it`: the loop
  consumes an `Iterator`. `karac fix` writes `own` on a read-only parameter
  and `it.by_ref()` for a `mut ref` one. It used to type the loop variable as
  the iterator (B-2026-11-04-17). The item of `it.by_ref()` under
  `I: Iterator[Item = i64]` is `i64`, not `I.Item`.
- A `let` keeping a borrow of a `Vec[..]`, `vec![..]`, repeat or map
  literal's temporary (`let g = Vec["a"].last();`) is refused at the
  statement with the §5.5 temporary rule, as the list literal already was;
  it was refused only later by the MIR borrow check (E0516), which another
  error could hide (B-2026-11-04-45).
- `let w = [];` with no type names the problem
  (`E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION`) and `karac fix` writes
  `Vec.new()`; it was refused with an internal "not lowered yet" message
  (B-2026-11-04-44). A `for` over a borrowed concrete iterator
  (`it: VecIntoIter[i64]`) gets the borrowed-iterator diagnostic and fix
  above instead of the same internal message.
- A list literal builds a `Set` where one is expected:
  `let s: Set[i64] = [1, 2, 2, 3]` and a `Set` argument, per design.md §5
  Collection literals (B-2026-11-04-58).
- An alias whose bound a type argument does not meet reports one E0262
  naming the whole bound, `'f64' does not satisfy 'T: Eq + Hash' required by
  alias 'Counts'`, and a bound the aliased type already requires
  (`type Sk[T: Ord] = SortedMap[T, i32]`) draws `redundant_alias_bound`
  (W0293). design.md names E0262 and E0263 (B-2026-11-04-60).
- An inherent `m(self)` called as `s.m()` borrows `s` even when a trait's
  `m(own self)` is also implemented for the type; the ownership check
  charged the trait's mode (B-2026-11-04-12).
- `karac fmt` prints a collection literal as written: it keeps `vec![..]`
  only where the source used it, and never turns `Vec[..]` or `[..]` into
  `vec![..]`.
- A variant pattern in a parameter (`fn f(Some(x): Option[i64])`) is
  reported as a refutable parameter pattern, and `srt[i64]` as a use-site
  type argument, instead of naming-class and cast advice (B-2026-11-04-69).

### Performance

- Each task keeps its own borrow flags instead of one process-wide locked
  table (B-2026-11-01-25); short counting loops that call a leaf fully
  unroll (B-2026-10-31-44); `unsafe { xs.get_unchecked(i) }` is not
  bounds-checked (B-2026-10-31-45).
- An auto-parallel loop that pushes exactly once per iteration writes its
  result in place instead of joining per-task chunks, halving peak memory at
  two or more workers (B-2026-11-02-8). `shared` types that no `weak` names
  carry an 8-byte count header (B-2026-11-01-24). String building, integer
  formatting and `Vec` fills presize (B-2026-11-02-4, -6, -9, -11;
  B-2026-11-01-21; B-2026-10-31-42).
- A `for i in a..=b` loop now stops on its header's `i <= b`, and steps
  unless `i` is its type's largest value. Before, the loop also tested
  `i == b` before each step. LLVM can now see that `v[i]` stays inside a
  `b + 1` long vector, so it drops that bounds check (B-2026-11-04-39).

---

## 0.8.0 (beta) — 2026-11-01

The first release, and a beta: 1.0 follows outside feedback (decided 2026-10-31). It is the first release of the v2 compiler. Every program lowers to MIR, which the
interpreter (`karac __mir-run`) and the LLVM backend (`karac build`, `karac
run`) both execute; the legacy pipeline was deleted at M3 (2026-10-24).
Normative rules are in [docs/core-semantics.md](docs/core-semantics.md), the
rest of the language in [docs/design.md](docs/design.md), and what waits for
later in [docs/deferred.md](docs/deferred.md).

### Language

- **Ownership without lifetimes.** Parameters borrow by default; `own T`
  takes ownership and `mut ref T` writes. A returned view's source is inferred
  from the signature. `shared struct` / `shared enum` are reference-counted.
- **Effects.** Declared on public functions, inferred for private ones, and
  checked against `par { }`, `par for` and `TaskGroup`. Independent
  statements and loops are parallelised automatically where the effects prove
  it safe (`KARAC_AUTO_PAR=0` opts out).
- **Effect variables** (`[with E]`) for stored callbacks: a struct or enum
  declares one, solved from what is bound to it within a function.
- **`dyn Trait`**: a two-word, never-null owned handle with no `Box`, coerced
  only where a `dyn` type is expected; effects through its `with` clause;
  `dyn T + CrossTask` to cross tasks. No upcasts or downcasts yet.
- **Providers.** `effect resource R: Trait`, `with_provider`, `providers { }
  in { }` and `#[with_provider]` on tests swap a resource's implementation with
  no mocking framework. A missing provider is a compile error. The file system,
  network (HTTP client and TCP), standard streams, clock, environment and
  random source can all be overridden; a program may declare its own
  program-rooted resources with defaults.
- **Concurrency.** Stackless coroutines on a multi-threaded work-stealing
  scheduler; `TaskGroup` with panic isolation, deadlines, channel `select` and cooperative
  cancellation; blocking-style I/O with no `async`/`await`.

### Standard library

- HTTP/1.1, TLS and WebSocket servers and an HTTPS client; files, processes
  and environment; `String`, `Vec`, `Map`, `Set` and their sorted forms;
  iterators; JSON via `Serialize`.

### Tooling

- `karac check --output=json` with machine-applicable fixes, applied by
  `karac fix` (also over a whole package); `karac query` for effects,
  ownership, concurrency, costs and monomorphisation; `karac explain`.
- `karac fmt` (one canonical format, `--check`, package mode), `karac test`
  (colocated `_test.kara` files), `karac new` (`--backend`, `--cli`, `--lib`)
  and `karac init`, `karac lint --list`.
- A VS Code extension with the language server bundled, one `.vsix` per
  platform.

### Targets

- Linux x86_64, Linux aarch64 and Apple-silicon macOS. Windows follows in a
  later release. Plain `wasm32` (`--target=wasm_wasi`) for compute programs.

### Measured before release

- The corpus of runnable programs with expected outputs is the gate, on the
  interpreter, the compiled backend and an AddressSanitizer lane.
- Run time and build time against the earlier compiler, binary size, an
  automatic-parallelism speedup floor, and a load test of 100,000 idle
  connections with tail-latency limits.

### Known limits in 0.8

- A callback stored in a field cannot use an overridden provider
  (core-semantics §14.5); test it by calling it directly.
- Under a `Network` override, TLS, WebSocket, UDP and `Server.serve` are
  refused at check (§14.12).
- An HTTP response with no headers is sent with a JSON `content-type`, and
  standard output to a pipe is block-buffered.
- Struct `invariant` clauses belong to the later verification track and are
  refused at check (`E_DEFERRED_TRACK`); enforce the property in the type's
  constructor. `requires` and `ensures` (with `old(...)`) work.
- A C import (`unsafe extern "C"`) passes integers, `bool`, floats and raw
  pointers; `#[repr(C)]` structs do not cross yet, and exporting a C ABI
  (`pub extern "C" fn`, `--crate-type`) comes in a later release.
- Two task-safety holes that `karac check` does not yet catch, both fixed
  in 0.8.1: a closure holding a `shared` value can cross a task boundary
  when it is stored in a struct field, collection, `Option`, `dyn` or
  channel, or erased to a plain `Fn` type (core-semantics §6.3,
  B-2026-11-01-26); and a task spawned inside `with_provider` onto a
  `TaskGroup` made outside it can outlive the provider (§14.5,
  B-2026-11-01-27). Until then, keep `shared` state out of stored closures
  that tasks run, and create a `TaskGroup` inside the `with_provider` its
  tasks use.
- A few evaluation-order corners differ from core-semantics §8.2: `m[k] = v`
  into a `Map` reads a place key after the value (B-2026-11-01-28), and an
  assignment whose target starts with a call (`at(mut s).n = v`) evaluates
  `v` first (B-2026-11-01-16, -29). A temporary in a passing `match` guard
  drops at the end of the statement, not the guard (B-2026-11-01-30).

---

## [Unreleased] — state as of 2026-08-15

The compiler is far past the parser milestone recorded below. Working today:

- **Full pipeline:** lexer → parser → resolver → typechecker → effect checker →
  ownership checker, with three execution backends — a tree-walk interpreter,
  an LLVM 18 AOT backend (`karac build`), and an LLJIT engine (the `karac run`
  default). `run` == `build` output parity is a tested invariant, as is a third
  surface: the default build auto-parallelizes via effect analysis
  (`KARAC_AUTO_PAR=0` opts out).
- **Language:** effects (declared on public functions, inferred for private),
  tiered ownership (owned → `ref` → RC, `shared struct`/`enum`, RC elision),
  generics `[T]` with trait bounds, pattern matching with exhaustiveness,
  layout blocks (SoA), contracts, refinement/distinct types.
- **Targets:** native (macOS/Linux/Windows CI-tested), `wasm_wasi` (component
  model emission) and `wasm_browser` including a threaded dual artifact, and
  GPU compute — `#[gpu]` kernels compiled to WGSL and dispatched through wgpu
  (`gpu.dispatch`), proven on Metal and Vulkan. The CUDA/NVPTX path is not
  built.
- **Runtime:** static-linked Rust runtime with a tokio-backed event loop
  (TCP/TLS/HTTP/WebSocket), a native work-stealing scheduler, and opt-in
  gpu/regex/arrow archive variants.
- **AI-first tooling:** structured JSON diagnostics (`karac check
  --output=json`), machine-applicable fixes (`karac fix`), and the Mend
  authoring loop that dogfoods both.
- **Self-hosting (in progress):** ~20k lines of Kāra in `selfhost/` (lexer,
  parser, resolver, typechecker, codegen underway), differentially tested
  against the Rust implementation as oracle in CI.
- **Verification:** ~8,900 non-codegen tests, ~3,200 codegen E2E tests, and an
  ASAN/LeakSanitizer fixture suite (~1,100 programs) run at two optimization
  levels across a 26-job CI matrix (x86 + arm64, three OSes).

---

## 2026-06 — language redesign + parser milestone (historical)

### Language Design

- **Complete language redesign.** Replaced the original `fn`/`flow`/`record`/`->` pipeline design with a Rust-inspired systems language featuring:
  - **Effect system** with six built-in verbs (`reads`, `writes`, `sends`, `receives`, `allocates`, `panics`) and user-defined resources
  - **Auto-concurrency** via effect analysis — no async/await, no colored functions
  - **Tiered ownership** — parameter mode inference, owned returns by default, explicit `ref` for borrows, RC fallback with budget controls. No lifetime annotations.
  - **Data layout separation** — logical struct vs physical memory layout (opt-in SoA)
  - **Algebraic data types** — Rust-style enums with exhaustive pattern matching
  - **AI-first compiler interface** — structured JSON diagnostics, compiler query API, canonical formatting
  - **Phased runtime** — v1 blocking I/O, v1.1 network event loop, v2 full hybrid

### Compiler

- **Lexer:** Complete tokenizer for all keywords, symbols, and literals
- **Parser:** Recursive-descent parser with Pratt expression parsing, producing a full AST
  - All expressions: literals, binary/unary operators, function/method calls, field/index access, closures, ranges, casts, `?` operator
  - All statements: `let`/`let mut` bindings with patterns, assignments, parallel/destructuring assignment (`a, b = b, a` — every RHS evaluated before any target is written, so it swaps), expression statements
  - All items: functions, structs, enums, traits, impl blocks, effect declarations, layouts, modules, imports, constants, type aliases, extern functions, alias/independent declarations
  - Effects syntax: resource declarations, effect groups, `with`/`with _`, transparent effects, parameterized resources
  - Ownership types: `ref`, `mut ref`, `weak`, pointer types
  - Pattern matching: wildcards, bindings, literals, struct/tuple destructuring, qualified paths
  - Generics with trait bounds
  - Attributes with arguments
  - Error recovery: continues parsing after errors, reports multiple diagnostics with spans
  - 89 parser tests + 27 lexer tests = 116 total tests
- **AST:** Complete node types with span tracking on every node

### Documentation

- **design.md:** Complete language specification with all committed features
- **syntax.md:** Parser implementer's grammar reference
- **roadmap.md:** 10-phase implementation plan aligned with current design

### Next Steps

- Implement semantic analysis (Phase 3): name resolution, type checking, effect inference, ownership analysis
