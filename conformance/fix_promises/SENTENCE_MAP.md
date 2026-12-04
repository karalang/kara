# `karac fix` promises: sentence map

Every sentence of the spec that mentions `karac fix` or a machine-applicable
fix, with the cell that holds it (`conformance/fix_promises/<dir>/<cell>.kara`,
run by `python3 conformance/fix_promises.py`) or the reason it is no cell.
Line numbers are those of the page when the row was written; the quoted words
find the sentence after an edit.

A non-cell is one of:

- **general**: says what `karac fix` is or does for every diagnostic, and
  promises no particular fix; the cells below are its instances.
- **future**: names a flag or fix that the page says does not exist yet.
- **no fix**: says that something is not a machine fix.
- **elsewhere**: a fix whose input is not one `.kara` file, pinned by the test
  named.

## design.md

| Line | Section | Sentence (key words) | Cell or reason |
|---|---|---|---|
| 30 | §1 | "A diagnostic that comes with a machine-applicable fix (`karac fix`) is worth more than one that explains" | general |
| 50 | §1 | "Structured JSON diagnostics with machine-applicable fixes, `karac fix`" | general |
| 207 | §3 CN-4 | "`acronym_case` warns, with a rename fix that `karac fix` applies at every use" | `design/s03_acronym_case` |
| 343 | §3 Raw identifiers | "A `karac fix --edition` rewrite will insert the prefix mechanically; that flag arrives with the first edition boundary" | future |
| 439 | §3 Interpolated strings | "when the hole is the inner f-string alone `karac fix` writes its text in the hole's place" | `design/s03_fstring_nested` |
| 441 | §3 Interpolated strings | "The `dollar_interpolation` lint ... reports one ... and `karac fix` writes the f-string" | `design/s03_dollar_interpolation` (`-W dollar_interpolation`) |
| 475 | §3 Interpolated strings | "Rust's `{:?}` / `{x:?}` hole in a format macro ... has a machine-applicable fix to `{x.fmt_debug()}`" | `design/s03_debug_hole_fmt_debug` |
| 475 | §3 Interpolated strings | "`{:#?}` has no fix" | no fix |
| 730 | §4 Deprecation | "`karac fix --edition <NEXT>` will apply the mechanical ones; neither flag exists while 2026 is the only edition" | future |
| 766 | §4 Toolchain pin | "a `version` written as a bare number in `karac-toolchain.toml` ... gets its quotes" | elsewhere: the input is a manifest; `tests/toolchain_pin_fix.rs` |
| 766 | §4 Toolchain pin | "`E_TEST_OUTSIDE_TEST_FILE` keeps its help and carries no edit" | no fix |
| 799 | §4 Phases | "`karac fix` applies the machine-applicable fixes of `--output=jsonl` and is not tied to a phase" | general |
| 1062 | §5 Integer methods | "the `len_saturating_sub` lint ... and `karac fix` writes `(v.len() - n).max(0)`" | `design/s05_len_saturating_sub` |
| 1270 | §5 Collection literals | "`vec![a, b]` ... `karac fix` rewrites it to `[a, b]`" | `design/s05_vec_macro` |
| 1270 | §5 Collection literals | "The prefix forms ... `karac fix` rewrites each to the literal, to `Vec.filled(n, v)`, to `Set.from([..])` or `SortedMap.from([..])` ..., and to `X.new()` when empty" | `design/s05_prefix_literals` |
| 1292 | §5 Structs | "`mut port: i64` on a plain struct field ... `karac fix` deletes the `mut`" | `design/s05_mut_field` |
| 1335 | §5 Enums | "the `qualified_prelude_variant` style lint, once turned on, flags it and `karac fix` rewrites it to the bare one" | `design/s05_qualified_prelude_variant` (`-W qualified_prelude_variant`) |
| 1393 | §5 Option and Result | "with the `qualified_prelude_variant` lint turned on ..., `karac fix` rewrites it to the bare one" | `design/s05_qualified_prelude_variant` |
| 1526 | §5 Indices | "The `usize_outside_ffi` lint ... `karac fix`'s edit, which writes `as i64`, or drops the cast where the index takes the value as it stands" | `design/s05_usize_outside_ffi` |
| 2411 | §7 Parameter modes | "The `redundant_ref_param` style lint flags it; ... once turned on `karac fix` removes the `ref`" | `design/s07_redundant_ref_param` (`-W redundant_ref_param`) |
| 2481 | §7 Patterns | "A read-only arm followed by a later use of an owned scrutinee is a use after move. `karac fix` adds the `ref`." | `design/s07_match_arm_ref` |
| 2690 | §7 Returns and views | "`let p: mut ref P = w.p;` ... Write the operator: `let p = mut ref w.p;` (`karac fix` inserts it)" | `design/s07_annotation_not_borrow` |
| 3225 | §9 Impl blocks | "`impl From[A] for B with writes(Log) {` is error `E0005`, and `karac fix` deletes the clause" | `design/s09_impl_effect_clause` |
| 3926 | §9 Operator traits | "In 0.8.x that use is a `deprecated` warning whose machine-applicable fix writes `join(\"\")`" | `design/s09_concat_display_join`, and `design/s09_concat_display_join_inferred` for an element type that is still a literal's (B-2026-12-02-233) |
| 4282 | §9 Hash | "`#[derive(Hash)]` without them warns ... and `karac fix` adds them to the derive list" | `design/s09_derive_hash_implies_eq` |
| 4441 | §9 Derive | "A missing one is an error with a machine-applicable fix that adds the derive: `#[derive(Copy)]` without `Clone`, or `#[derive(Ord)]` without `PartialOrd`, `Eq` or `PartialEq`" | `design/s09_derive_adds_supertrait` |
| 5012 | §11 Weak references | "`.unwrap()` directly on a `weak` read ... is a `karac check` warning whose machine-applicable fix rewrites it to `.expect(\"…\")`" | `design/s11_weak_unwrap` |
| 5012 | §11 Weak references | "On any other `Option`, the same rewrite is offered as an editor code action, never as a check warning" | no fix (in `karac fix`): an editor code action |
| 5092 | §11 Shared across tasks | "It is not a machine fix, and `karac fix` does not apply it" | no fix |
| 5251 | §11 `#[non_exhaustive]` | "A `match` without the wildcard arm gets a machine-applicable fix that adds `_ => panic(\"handle new variant\")`" | elsewhere: the rule holds only across packages; `tests/cross_package_non_exhaustive.rs` applies the fix |
| 5453 | §12 Inference and declarations | "A mismatch is an error with a machine-applicable fix" | `design/s12_declared_effects_mismatch` (a missing clause and one that leaves an effect out) |
| 6493 | §15 Raw pointers | "The resulting ... mismatch carries a machine-applicable fix inserting ` as *const T`, so `karac fix` closes it mechanically" | `design/s15_mut_to_const_ptr` |
| 6488 | §15 Raw pointers | "The diagnostic carries a fix replacing the cast with `ptr.const(...)`" | no cell: says "a fix", not a machine-applicable one; see the note below |
| 7337 | §17 | "structured diagnostics with machine-applicable fixes, ... `karac fix` and `karac explain`" | general |
| 7341 | §17 Structured diagnostics | "All diagnostics are available as JSON with machine-applicable fix diffs. AI agents apply routine fixes mechanically: effect annotations, ownership adjustments, missing pattern arms" | general; its three examples are `s12_declared_effects_mismatch`, `s07_match_arm_ref` and the non-exhaustive test above; `design/s07_fn_annotation_own_param` holds a function-type annotation a fix writes |
| 7385 | §17 One fix shape | "A machine-applicable fix is a hint whose `diff` ... `replacement` ... `fix_diff`" | general: the shape every cell's first assertion reads |
| 7634 | §17 `karac fix` | "`karac fix` applies the machine-applicable diffs from the structured output" | general |
| 7636 | §17 `karac fix` | "`karac fix` applies exactly the machine-applicable fixes ... and takes the same lint flags" | general: every cell runs `check` and `fix` with the same flags |
| 7637 | §17 `karac fix` | "`counter_while_loop`: a counter `while` loop becomes `for i in a..b`" | `design/s17_counter_while_loop` |
| 7638 | §17 `karac fix` | "`manual_compound_assign`: `x = x + e` becomes `x += e`" | `design/s17_manual_compound_assign` |
| 7639 | §17 `karac fix` | "`needless_return`: a final `return e;` becomes `e`" | `design/s17_needless_return` |
| 7640 | §17 `karac fix` | "`redundant_literal_method`: a redundant `.iter()` or `.to_string()` on a literal is removed" | `design/s17_redundant_literal_method` |
| 7641 | §17 `karac fix` | "`redundant_ref_param`" | `design/s07_redundant_ref_param` |
| 7642 | §17 `karac fix` | "`qualified_prelude_variant`" | `design/s05_qualified_prelude_variant` |
| 7643 | §17 `karac fix` | "`unused_variable`: a ... binding that nothing names again becomes `_name`" | `design/s17_unused_variable` |
| 7675 | §17 Language server | "`textDocument/codeAction`: The diagnostics' machine-applicable fixes, the edits `karac fix` applies, as quick fixes" | elsewhere: `lsp/tests/server.rs` (codeAction) |
| 7799 | §17 Lint levels | "`unused_mut` ... with a fix that deletes the `mut`" | `design/s17_unused_mut` |
| 7799 | §17 Lint levels | "`redundant_clone` ... with a fix that deletes the `.clone()`" | `design/s17_redundant_clone` |
| 7799 | §17 Lint levels | "`vec_per_element` ... with a fix to `[v; N]` when the literal repeats one value" | `design/s17_vec_per_element` |
| 7799 | §17 Lint levels | "`self_rebinding` ... with a fix that deletes it" | `design/s17_self_rebinding` |
| 7799 | §17 Lint levels | "the style lints of [`karac fix`]" | the 7637-7643 rows |

The scope is the sentences that name `karac fix` or a machine-applicable fix.
Line 6488's "a fix" and the other places the page says a diagnostic "carries a
fix" are outside it.

## core-semantics.md

| Line | Sentence (key words) | Cell or reason |
|---|---|---|
| 22 | "a read-only arm followed by a later use of the scrutinee becomes E0500, and `karac fix` adds `ref`" | `design/s07_match_arm_ref` |
| 59 | "The pins keep the earlier spelling until the `karac fix` migration rewrites them" | general: a note on the corpus pins' migration; the rewrite is `redundant_ref_param`, `design/s07_redundant_ref_param` |
| 186 | "`ref T` in a parameter is a redundant spelling of bare `T`; `karac fix` removes it" | `design/s07_redundant_ref_param` |
| 328 | "Writing `*j` or `*c` there is an error ... and its machine-applicable fix removes the `*`" | `core/closure_param_deref` |

## Library pages

| Page | Sentence (key words) | Cell or reason |
|---|---|---|
| core-types.md `as_deref` | the `Option[String]` / `Option[Str]` mismatch's fix inserts `.as_deref()` on the owned side | `library/option_as_deref` |
| core-types.md `flatten` | `.flatten()` over `Option` items is refused, and its fix keeps the values with `.filter_map` | `library/option_flatten` |
| core-types.md `is_ok` | `is_ok` / `is_err` on an `Option` warn, and `karac fix` rewrites them | `library/option_is_ok` |
| core-types.md `Reverse` | `Reverse(x)`, `r.0` and `Reverse<T>` are rewritten | `library/reverse_tuple_struct` |
| strings.md `slice` | `karac check` warns and `karac fix` rewrites `s.slice(a, b)` to `s[a..b]` | `library/str_slice` |
| strings.md patterns | a `char` pattern is refused with its `Str` spelling | `library/str_char_pattern` |
| collections.md `copy_from_slice` | refused, and `karac fix` writes the range assignment or `clone_from_slice` | `library/copy_from_slice` |
| collections.md `concat` | "deprecated in 0.8.x (`karac fix` writes `join(\"\")`)" | `design/s09_concat_display_join`, `design/s09_concat_display_join_inferred` |
| collections.md Map, Set | "a key that is a type parameter needs the bound ... `karac fix` adds the bound" | `library/map_key_bound` |
| concurrency.md Atomics | "A trailing `MemoryOrdering` argument ... is a deprecated form ...; `karac fix` deletes it" | `library/atomic_ordering_arg` |
| io.md `IoError` | "Rust's `e.kind() == io::ErrorKind::NotFound` is the same test ... `karac fix` drops the `.kind()`" | `library/ioerror_kind` |
| io.md `Stdio` | "`karac fix` rewrites `Stdio.Inherit`, `Stdio.Null` and `Stdio.Piped` to the constructors" | `library/stdio_enum_variants` |
| json.md | "A use without the import is a `karac check` error, and `karac fix` adds the import" | `library/json_import` |
| regex.md | "A use without the import is a `karac check` error, and `karac fix` adds the import" | `library/regex_import` |
