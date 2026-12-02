# Diagnostic codes: sentence map

Every diagnostic code the spec names (`E####`, `W####`, `E_*`), with the cell
that holds the sentence specifying it (`conformance/diag_promises/<dir>/<cell>`,
run by `python3 conformance/diag_promises.py`) or the reason it is no cell.
Line numbers are those of the page when the row was written.

A non-cell is one of:

- **mentioned**: the code is named but not specified here (an example record,
  a cross-reference, a history note); the row says where it is specified.
- **retired**: the page says the code is no longer reported.
- **elsewhere**: the trigger is not `karac check` on a file or package, so a
  test pins it; the row names the test.

A cell marked `// broken: <row>` holds a promise that does not hold yet: the
runner counts it known-broken and fails once it holds, so the fix flips it.

## design.md

| Line | Section | Code | Sentence (key words) | Cell or reason |
|---|---|---|---|---|
| 287 | §3 Reserved for future use | `E_RESERVED_KEYWORD` | "Using one as an identifier is `error[E_RESERVED_KEYWORD]`" | `design/s03_reserved_keyword` |
| 299 | §3 Reserved for future use | `E_MOVE_NOT_USED` | "The parser reports `error[E_MOVE_NOT_USED]` and suggests `.clone()` before the closure" | `design/s03_move_not_used` |
| 339 | §3 Raw identifiers | `E_RAW_IDENT_NOT_ALLOWED` | "Escaping one of these is `error[E_RAW_IDENT_NOT_ALLOWED]`" | `design/s03_raw_ident_not_allowed` |
| 339 | §3 Raw identifiers | `E_RESERVED_KEYWORD` | "a different code from `E_RESERVED_KEYWORD`" | mentioned: line 287 |
| 441 | §3 Interpolated strings | `W0325` | "The `dollar_interpolation` lint (allowed by default, W0325) reports one whose `name` ... is a binding in scope" | `design/s03_dollar_interpolation` (`-W dollar_interpolation`) |
| 504 | §3 C-string literals | `E_INTERIOR_NUL_IN_C_STRING` | "`\0`, `\x00` or `\u{0}` inside one ... is `error[E_INTERIOR_NUL_IN_C_STRING]`, reported at the escape" | `design/s03_interior_nul_in_c_string`; broken: reported at the literal, not the escape, B-2026-12-02-240 |
| 587 | §4 Modules | `E0223` | "rejects any cycle before name resolution: `E0223 CircularModuleDependency`, listing the cycle and suggesting that shared items move to a lower module" | `design/s04_circular_module_dependency` |
| 611 | §4 Imports | `E0124` | "using it is `E0124 AmbiguousWildcardImport`; ... Other names from both wildcards work normally" | `design/s04_ambiguous_wildcard_import` |
| 628 | §4 Imports | `E0112` | "A miss is `E0112 UnknownModule`, with \"did you mean\" suggestions" | `design/s04_unknown_module` |
| 629 | §4 Imports | `E0113` | "A miss is `E0113 UnknownItemInModule`, with suggestions and ... the list of exports" | `design/s04_unknown_item_in_module` |
| 629 | §4 Imports | `E0111` | "An item found but not visible from `R` is `E0111 PrivateItemAccess`" | `design/s04_private_item_access` |
| 658 | §4 Visibility | `E0221` | "A non-`pub` type in a `pub` signature is `E0221 PrivateTypeInPublicSignature`" | `design/s04_private_type_in_public_signature` |
| 658 | §4 Visibility | `E0111` | "Direct access to an invisible item is `E0111 PrivateItemAccess`" | `design/s04_private_item_access` |
| 664 | §4 Visibility | `E0111` | "`c.m()`, `Type.m(c)`, `Type.f()` and the value `Type.m` are each `E0111 PrivateItemAccess` where `m` is not visible" | `design/s04_private_method_access` |
| 689 | §4 Packages and manifests | `E0227` | "A package-mode command (`karac build`) walks up ... to the first `kara.toml`; none is `E0227 NotInsideKaraProject`" | elsewhere: a `karac build` with no file, not `check`; `tests/cli.rs`, `tests/package_fix_and_diagnostics.rs` |
| 718 | §4 Packages and manifests | `E_GIT_FETCH_FAILED` | "a fetch that fails is `E_GIT_FETCH_FAILED`" | `design/s04_git_fetch_failed` |
| 718 | §4 Packages and manifests | `E_REGISTRY_DEP_UNSUPPORTED` | "With no proxy configured it is the error `E_REGISTRY_DEP_UNSUPPORTED`, with a help line to use a `path` dependency on a local checkout instead" | `design/s04_registry_dep_unsupported` |
| 718 | §4 Packages and manifests | `E_DEPENDENCY_CYCLE` | "A dependency cycle is `E_DEPENDENCY_CYCLE` in every command" | `design/s04_dependency_cycle` (`check`; the other commands: `tests/manifest_validation_parity.rs`) |
| 765 | §4 Packages and manifests | `E_TOOLCHAIN_VERSION_MISMATCH` | "refuse a package whose pin the running compiler does not satisfy, with `E_TOOLCHAIN_VERSION_MISMATCH`" | `design/s04_toolchain_version_mismatch` |
| 765 | §4 Packages and manifests | `E_TOOLCHAIN_*` | "a pin that does not parse is refused with its own `E_TOOLCHAIN_*` code" | mentioned: a family, not one code; `tests/toolchain_pin_fix.rs` |
| 766 | §4 Packages and manifests | `E_TEST_OUTSIDE_TEST_FILE` | "`E_TEST_OUTSIDE_TEST_FILE` keeps its help and carries no edit" | `design/s04_test_outside_test_file` |
| 964 | §4 Platform files | `E0113` | "A `pub fn` that exists only in `poller.kara` does not exist on Linux, and importing it there is `E0113 UnknownItemInModule`, listing the platform file's items" | `design/s04_platform_file_replaces_shared` |
| 964 | §4 Platform files | `E0226` | "`E0226 ConflictingPlatformModule` ... is retired and is not reused" | retired |
| 966 | §4 Platform files | `E0112` | "importing it there is `E0112 UnknownModule` with a note listing the platforms that define it" | `design/s04_platform_file_missing` |
