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
