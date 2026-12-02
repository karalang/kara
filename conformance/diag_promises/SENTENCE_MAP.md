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
| 504 | §3 C-string literals | `E_INTERIOR_NUL_IN_C_STRING` | "`\0`, `\x00` or `\u{0}` inside one ... is `error[E_INTERIOR_NUL_IN_C_STRING]`, reported at the escape" | `design/s03_interior_nul_in_c_string` |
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
| 1062 | §5 Integer methods | `W0322` | "the `len_saturating_sub` lint (warn by default, W0322) says so on a `len()` or `count()` receiver" | `design/s05_len_saturating_sub` |
| 1136 | §5 Casts | `E_CHAR_AS_NARROW_INT` | "**Rejected**: `error[E_CHAR_AS_NARROW_INT]: 'char as uN/iN' for N < 32 is rejected ...`" | `design/s05_char_as_narrow_int`; the quote took the compiler's text, B-2026-12-02-256 |
| 1138 | §5 Casts | `E_INT_AS_CHAR` | "**Rejected**: `error[E_INT_AS_CHAR]: cannot cast integer to char via 'as' ...`" | `design/s05_int_as_char`; the quote took the compiler's text, B-2026-12-02-256 |
| 1484 | §5 Slices | `E0516` | "The same literal bound by a `let` is refused, because the view would outlive the temporary (`E0516`)" | `design/s05_slice_literal_bound_by_let` |
| 1550 | §5 Type aliases | `E0262` | "When a use site does not satisfy an alias's bound, the error is `E0262 TypeAliasBoundNotSatisfied`" (and the example at 1553) | `design/s05_type_alias_bound` |
| 1755 | §5 Range patterns | `E0263` | "A path that does not resolve to such a constant is E0263 RangePatternBoundNotConst" | `design/s05_range_pattern_bound_not_const` |
| 1759 | §5 Constant patterns | `E0263` | "A Const-class path that does not resolve to such a constant is refused with E0263's diagnostic" | `design/s05_constant_pattern_not_const` |
| 2343 | §6 `?` and `??` | `W0326` | "The `nil_coalesce_arithmetic` lint (warn by default, W0326) reports a `??` over a number whose fallback is unparenthesized arithmetic starting with a number literal ... is left alone" | `design/s06_nil_coalesce_arithmetic` |
| 3221 | §9 Declarations and impls | `E_TRAIT_METHOD_ANONYMOUS_PARAM` | "`fn visit(self, i32);` is error `E_TRAIT_METHOD_ANONYMOUS_PARAM`" | `design/s09_trait_method_anonymous_param` |
| 3225 | §9 Declarations and impls | `E0005` | "`impl From[A] for B with writes(Log) {` is error `E0005`" | `design/s09_impl_effect_clause` |
| 3390 | §9 Method resolution | `E_RAW_POINTER_UNRESOLVED_POINTEE` | "`error[E_RAW_POINTER_UNRESOLVED_POINTEE]: method 'read' on raw pointer requires a known pointee type`" | `design/s09_raw_pointer_unresolved_pointee`; the quote took the compiler's text, B-2026-12-02-256 |
| 3470 | §9 Marker traits | `E_MARKER_TRAIT_HAS_METHOD` | "A method in a marker trait body is `E_MARKER_TRAIT_HAS_METHOD`" | `design/s09_marker_trait_has_method` |
| 3471 | §9 Marker traits | `E_MARKER_TRAIT_HAS_ITEM` | "`type Item;` or `const SIZE: i64;` in the body is `E_MARKER_TRAIT_HAS_ITEM`" | `design/s09_marker_trait_has_item` |
| 3472 | §9 Marker traits | `E_MARKER_IMPL_HAS_METHOD` | "Methods or items in the impl body are `E_MARKER_IMPL_HAS_METHOD`" | `design/s09_marker_impl_has_method` (reported at the impl) |
| 3521 | §9 Associated types | `E_AMBIGUOUS_ASSOC_TYPE` | "`T.Name` is ambiguous and an error where it is written (`E_AMBIGUOUS_ASSOC_TYPE`)" | `design/s09_ambiguous_assoc_type` |
| 3603 | §9 `impl Trait` | `E_IMPL_TRAIT_ASSOC_MISMATCH` | "otherwise the return site is rejected (`E_IMPL_TRAIT_ASSOC_MISMATCH`)" | `design/s09_impl_trait_assoc_mismatch` |
| 3605 | §9 `impl Trait` | `E_UNKNOWN_ASSOC_TYPE_BINDING` | "Naming an associated type the trait does not declare is an error where it is written" | `design/s09_unknown_assoc_type_binding` |
| 3607 | §9 `impl Trait` | `E_IMPL_TRAIT_MULTIPLE_WITNESSES` | "An existential with two distinct witnesses is an error" | `design/s09_impl_trait_multiple_witnesses` |
| 3699 | §9 `dyn Trait` | `E_DYN_NOT_DISPATCHABLE` | "`dyn Trait` is an error that names the first one that is not" | `design/s09_dyn_not_dispatchable` |
| 3699 | §9 `dyn Trait` | `E_RPITIT_INCOMPATIBLE_WITH_DYN` | "A method that returns `impl Trait` has its own code" | `design/s09_rpitit_incompatible_with_dyn` |
| 3733 | §9 `dyn Trait` | `E_DYN_PROVIDER` | "a coercion of a type whose methods ... reach a program-rooted resource that a `with_provider` overrides at the coercion, is an error in v1" | `design/s09_dyn_provider` |
| 3991 | §9 `Index` | `E_INDEX_MOVE_NON_COPY` | "it would move the element out of the container, which is error `E_INDEX_MOVE_NON_COPY`" (and the example at 4005) | `design/s09_index_move_non_copy`; the quote took the compiler's text, B-2026-12-02-256 |
| 4468 | §9 Derive | `E_DERIVE_DEFAULT_MISSING_FIELD_DEFAULT` | "the derive is rejected at the type with `E_DERIVE_DEFAULT_MISSING_FIELD_DEFAULT` (\"cannot #[derive(Default)] for 'Point' ...\")" | `design/s09_derive_default_missing_field_default` |
| 4486 | §9 Derive | `E_DEFAULT_NO_VARIANT_MARKED` | "No variant marked" (all reported at the type) | `design/s09_default_no_variant_marked` |
| 4487 | §9 Derive | `E_DEFAULT_MULTIPLE_VARIANTS` | "Several variants marked" | `design/s09_default_multiple_variants` |
| 4488 | §9 Derive | `E_DEFAULT_VARIANT_HAS_PAYLOAD` | "The marked variant has fields ... The help line shows a manual `impl Default` skeleton" | `design/s09_default_variant_has_payload` |
| 4491 | §9 Derive | `E_DEFAULT_ATTRIBUTE_INVALID_POSITION` | "anywhere else ... it is `E_DEFAULT_ATTRIBUTE_INVALID_POSITION`" | `design/s09_default_attribute_invalid_position` |
| 4493 | §9 Derive | `E_DEFAULT_ATTRIBUTE_WITHOUT_DERIVE` | "on a variant of an enum without `#[derive(Default)]`" | `design/s09_default_attribute_without_derive` |
| 4839 | §11 Core rules | `E0500` | "Using a moved place is error E0500" | `design/s11_use_after_move` |
| 4957 | §11 Shared types | `E_NOT_CROSS_TASK` | "A `shared` handle never crosses a task boundary" | `design/s11_shared_not_cross_task` |
| 5085 | §11 `sync` types | `E_NOT_CROSS_TASK` | the example: "`state` (a `shared` handle of type `Elevator`) cannot enter a `par` branch", with the `sync` form as a note | `design/s11_shared_not_cross_task` |
| 5206 | §11 Typestate | `E0500` | "once `connect` consumes the `Connection[Disconnected]`, using the old value is E0500" | `design/s11_typestate_fork` |
| 5292 | §11 `#[deprecated]` | `E_DEPRECATED_ON_IMPL` | "On an `impl` block (`error[E_DEPRECATED_ON_IMPL]` ...)" | `design/s11_deprecated_on_impl` |
| 5303 | §12 Effects | `E0401` | "`E0401`, which once refused that, is retired" | retired |
| 5407 | §12 Resources | `E0418` | "`// error[E0418]: both branches have `sends(tx)``" | `design/s12_par_sends_one_channel`; broken: names `Channel @ l2`, B-2026-12-02-261 |
| 5639 | §12 `#[no_effect]` | `E_NO_EFFECT_VIOLATED` | "A violation is `error[E_NO_EFFECT_VIOLATED]`" (transitive; a declared set too) | `design/s12_no_effect_violated` |
| 5641 | §12 `#[no_effect]` | `E_NO_EFFECT_INVALID_TARGET` | "anywhere else it is `error[E_NO_EFFECT_INVALID_TARGET]`" | `design/s12_no_effect_invalid_target` |
| 5874 | §13 `par` blocks | `E0418` | "two branches that both print conflict ... The error, E0418, names both accesses" | `design/s13_par_both_print` |
| 5919 | §13 `par` blocks | `E0418` | "`// error[E0418]: branch 1 mutably borrows `log`, and branch 2 reads it`" | `design/s13_par_mut_and_read`; broken: the compiler's wording changes to the quote, B-2026-12-02-261 |
| 6029 | §13 Crossing tasks | `E_NOT_CROSS_TASK` | "One code, `E_NOT_CROSS_TASK`, covers every value that may not enter a task ... the diagnostic names the path" (and the example at 6032) | `design/s13_not_cross_task_field_path`; the quote took the compiler's text, B-2026-12-02-256 |
| 6236 | §13 Automatic parallelism | `E_UNKNOWN_ATTRIBUTE` | "On a `fn` or any other item the attribute is `E_UNKNOWN_ATTRIBUTE`" | `design/s13_par_order_free_on_fn` |
| 6279 | §14 Test blocks | `E_TEST_BLOCK_NOT_TOP_LEVEL` | "a `test \"...\" { }` inside a function body is `E_TEST_BLOCK_NOT_TOP_LEVEL`" | `design/s14_test_block_not_top_level` |
| 6484 | §15 Raw pointers | `E_PTR_CONST_REQUIRES_PLACE` | "`error[E_PTR_CONST_REQUIRES_PLACE]: ptr.const requires a place expression ...`" | `design/s15_ptr_const_requires_place`; the quote took the compiler's text, B-2026-12-02-256 |
| 6485 | §15 Raw pointers | `E_PTR_MUT_REQUIRES_MUTABLE_PLACE` | "`error[E_PTR_MUT_REQUIRES_MUTABLE_PLACE]: ptr.mut requires a mutably-reachable place`" | `design/s15_ptr_mut_requires_mutable_place`; the quote took the compiler's text, B-2026-12-02-256 |
| 6486 | §15 Raw pointers | `E_PTR_WRITE_THROUGH_CONST` | "`*p = v`, `*p += v` ... and its `write` ... methods are `error[E_PTR_WRITE_THROUGH_CONST]`" | `design/s15_ptr_write_through_const` |
| 6488 | §15 Raw pointers | `E_REF_TO_RAW_PTR_CAST_FORBIDDEN` | "a type error at the `as` operator: `error[E_REF_TO_RAW_PTR_CAST_FORBIDDEN]: ...`" | `design/s15_ref_to_raw_ptr_cast_forbidden`; the quote took the compiler's text, B-2026-12-02-256 |
| 6492 | §15 Raw pointers | `E_PTR_CAST_REQUIRES_UNSAFE` | "the strengthening cast ... and every pointee-changing cast ... require an `unsafe { }` block" | `design/s15_ptr_cast_requires_unsafe` |
| 6557 | §15 Strict provenance | `E_PTR_TO_INT_CAST_FORBIDDEN` | "`error[E_PTR_TO_INT_CAST_FORBIDDEN]: cannot cast a pointer to an integer; use ptr.addr(p) ...`" | `design/s15_ptr_int_casts_forbidden`; the quote took the compiler's text, B-2026-12-02-256 |
| 6558 | §15 Strict provenance | `E_INT_TO_PTR_CAST_FORBIDDEN` | "`error[E_INT_TO_PTR_CAST_FORBIDDEN]: cannot cast an integer to a pointer; use ptr.with_addr(base_ptr, addr) ...`" | `design/s15_ptr_int_casts_forbidden`; the quote took the compiler's text, B-2026-12-02-256 |
| 6612 | §15 Intrinsics | `E_INTRINSIC_STDLIB_ONLY` | "refused in a program the same way, `E_INTRINSIC_STDLIB_ONLY`, unless the program declares its own function of that name" | `design/s15_intrinsic_stdlib_only` |
| 6715 | §15 `#[repr]` | `E_DISCRIMINANT_OUT_OF_RANGE` | "naming the repr type and the value" | `design/s15_discriminants` |
| 6716 | §15 `#[repr]` | `E_DUPLICATE_DISCRIMINANT` | "naming both variants" | `design/s15_discriminants` |
| 6718 | §15 `#[repr]` | `E_PARTIAL_EXPLICIT_DISCRIMINANTS` | "`error[E_PARTIAL_EXPLICIT_DISCRIMINANTS]: enum 'NAME' mixes explicit and implicit discriminants ...`" | `design/s15_partial_explicit_discriminants` |
| 6720 | §15 `#[repr]` | `E_PAYLOAD_DISCRIMINANT_REQUIRES_REPR` | "On an enum without `#[repr]` ...: `error[E_PAYLOAD_DISCRIMINANT_REQUIRES_REPR]: explicit discriminants on payload variants require ...`" | `design/s15_payload_discriminant_requires_repr` |
| 6759 | §15 `#[repr(transparent)]` | `E_REPR_TRANSPARENT_REQUIRES_SINGLE_FIELD` | "a `struct` with more than one non-zero-sized field" | `design/s15_repr_transparent` |
| 6760 | §15 `#[repr(transparent)]` | `E_REPR_TRANSPARENT_REQUIRES_FIELD` | "a `struct` with no fields" | `design/s15_repr_transparent` |
| 6761 | §15 `#[repr(transparent)]` | `E_REPR_TRANSPARENT_ON_ENUM` | "an `enum` of any shape" | `design/s15_repr_transparent` |
| 6762 | §15 `#[repr(transparent)]` | `E_REPR_TRANSPARENT_EXCLUSIVE` | "combined with any other repr" | `design/s15_repr_transparent` |
| 6818 | §15 `extern "C"` | `E0415` | "each `\"C-unwind\"` import or export is refused (E0415)" | `design/s15_c_unwind_abi` |
| 6932 | §15 Opaque foreign types | `E_OPAQUE_TYPE_REQUIRES_INDIRECTION` | "By-value bindings ...: `error[E_OPAQUE_TYPE_REQUIRES_INDIRECTION]: opaque foreign type 'CFile' has no known size; ...`", and parameters, returns, fields | `design/s15_opaque_types`; the quote took the compiler's text, B-2026-12-02-256 |
| 6935 | §15 Opaque foreign types | `E_OPAQUE_TYPE_NO_FIELDS` | "Field access through a `*mut CFile`" | `design/s15_opaque_types` |
| 6936 | §15 Opaque foreign types | `E_OPAQUE_TYPE_NO_METHODS` | "A method call on an opaque type" | `design/s15_opaque_types` |
| 6937 | §15 Opaque foreign types | `E_OPAQUE_TYPE_NO_KNOWN_SIZE` | "`CFile.size_of()`, `CFile.align_of()`" | `design/s15_opaque_types` |
| 6940 | §15 Opaque foreign types | `E_OPAQUE_TYPE_NO_INHERENT_OR_TRAIT_IMPLS` | "`#[derive(...)]` and `impl Trait for Foo`" | `design/s15_opaque_types` |
| 6941 | §15 Opaque foreign types | `E_OPAQUE_TYPE_GENERIC_FORBIDDEN` | "Generics (`type Foo[T];`): a parse error" | `design/s15_opaque_type_generic` |
| 7112 | §16 Targets | `E0411` | "A function reachable from an entry point that uses a resource the target lacks is error `E0411`, which shows the chain" | `design/s16_target_lacks_resource` (`--target=wasm_wasi`) |
| 7350 | §17 Structured compiler output | `E0500` | the example record: `"code": "E0500", "category": "ownership"` | `design/s17_example_record_ownership` |
| 7362 | §17 Structured compiler output | `E0400` | the example record: `"code": "E0400", "category": "effects"` | `design/s17_example_record_effects` |
| 7389 | §17 Structured compiler output | `E0210`, `E_CHAR_AS_NARROW_INT` | "a `char` cast to `u8` is in the cast family `E0210` and is `E_CHAR_AS_NARROW_INT`. Such a record's `code` is the symbolic code, and `parent_code` is the family's" | `design/s17_most_specific_code` |
| 7391 | §17 Structured compiler output | `W0300`, `E0300`, `W0295`, `E0295` | "`redundant_clone` is `W0300` / `E0300`. The code it shared ... (`W0295` / `E0295`) is its `parent_code`, and `lint_name` names the lint" | `design/s17_lint_code_band` |
| 7402 | §17 Structured compiler output | `E0500` | the example record list | mentioned: line 7350 |
| 7523 | §17 Streaming phase events | `E0002` | the example event: `"phase":"parse","code":"E0002"`, "Expected expression, found `}`" | `design/s17_example_event_parse` |
| 7679 | §17 Language server | `E0500` | "A diagnostic's `code` is its catalogue code (`E0500`)" | mentioned: the LSP's `lsp/tests/server.rs` |
| 7771 | §17 Lint levels | `E_UNKNOWN_ATTRIBUTE` | "An inner attribute is checked against the same registry ..., so an unknown name is `error[E_UNKNOWN_ATTRIBUTE]`" | `design/s17_inner_attribute_unknown` |
| 7771 | §17 Lint levels | `E_DUPLICATE_LINT_LEVEL` | "Naming the same lint twice in one scope is `error[E_DUPLICATE_LINT_LEVEL]`" | `design/s17_duplicate_lint_level` |
| 7795 | §17 Lint levels | `E_EXPECT_ON_UNFULFILLED` | "`#[expect(unfulfilled_lint_expectation)]` is circular and is `error[E_EXPECT_ON_UNFULFILLED]`" | `design/s17_expect_on_unfulfilled` |
| 7799 | §17 Lint levels | `W0323` | "`self_rebinding` (warn by default, W0323)" | `design/s17_self_rebinding` |
| 7799 | §17 Lint levels | `W0324` | "`unused_variable` (allowed by default, W0324)" | `design/s17_unused_variable` (`-W unused_variable`) |
| 7799 | §17 Lint levels | `W0325` | "`dollar_interpolation` (allowed by default, W0325)" | `design/s03_dollar_interpolation` |
| 7800 | §17 Lint levels | `W0326` | "`nil_coalesce_arithmetic` (warn by default, W0326)" | `design/s06_nil_coalesce_arithmetic` |
| 7803 | §17 Attributes | `E_UNKNOWN_ATTRIBUTE` | "A bare-name attribute that is not in the registry is `error[E_UNKNOWN_ATTRIBUTE]`" | `design/s17_bare_attribute_unknown` |
| 7825 | §17 Attributes | `E0115` | "`#[observability]` ... Standard library only; `E0115` in a program" | `design/s17_observability_in_program` |
| 7830 | §17 Attributes | `E_TEST_ATTR_INVALID_TARGET` | "on a `fn` either is `error[E_TEST_ATTR_INVALID_TARGET]`" | `design/s17_test_attr_invalid_target` |
| 7836 | §17 Attributes | `E_INLINE_HINT_CONFLICT` | "a conflicting pair is `E_INLINE_HINT_CONFLICT`" | `design/s17_inline_hint_conflict` |
| 7839 | §17 Attributes | `E_QUERY_RESOLUTION_CONFLICT` | "`#[no_rc]` with `#[prefer_rc]` on one item is `E_QUERY_RESOLUTION_CONFLICT`" | `design/s17_query_resolution_conflict` |
| 7842 | §17 Attributes | `E_ARCHIVED` | "`#[gpu]` ... its dispatch is `E_ARCHIVED`" | `design/s17_gpu_dispatch_archived` |
| 7844 | §17 Attributes | `E_UNKNOWN_ATTRIBUTE` | "on a `fn` or any other item it is `E_UNKNOWN_ATTRIBUTE`" | `design/s13_par_order_free_on_fn` |
| 7846 | §17 Attributes | `E_ATTRIBUTE_DEFERRED` | "An attribute that deferred.md specifies and 0.8 does not have is `error[E_ATTRIBUTE_DEFERRED]`, naming its section" | `design/s17_attribute_deferred` |

## core-semantics.md

| Line | Section | Code | Sentence (key words) | Cell or reason |
|---|---|---|---|---|
| 22 | Choices beyond the proposal | `E0500` | "a read-only arm followed by a later use of the scrutinee becomes E0500" | mentioned: specified at §3.2; `karac fix` side in `conformance/fix_promises/design/s07_match_arm_ref` |
| 54 | Amendments | `E_NOT_CROSS_TASK` | "One error code, `E_NOT_CROSS_TASK`, covers any value that may not enter a task" | mentioned: §6.3 |
| 148 | §3.2 | `E0500` | "Using a place that is moved, or maybe-moved, on any path reaching the use is error **E0500**" | `core/cs03_use_after_move` (moved and maybe-moved) |
| 154 | §3.3 | `E0500` | "Moving, inside a loop body, a place declared outside the loop is E0500 unless every path back to the loop head initializes the place again" | `core/cs03_moved_in_loop` |
| 159 | §3.4 | `E0500` | "Using it there is E0500 (§3.2)" | mentioned: §3.2 |
| 172 | §3.7 | `E_INDEX_MOVE_NON_COPY` | "an index projection `v[i]` (already `E_INDEX_MOVE_NON_COPY`)" | mentioned: `design/s09_index_move_non_copy` |
| 352 | §6.3 | `E_NOT_CROSS_TASK` | "Shared handles never cross a task boundary (`E_NOT_CROSS_TASK`)" | `core/cs06_shared_not_cross_task` |
| 367 | §6 | `E0500` | "the program has an E0500 (§3.2) or an escaping capture (§9.3)" | mentioned: §3.2 |
| 383 | §7 | `E0500` | "a drop of a maybe-moved place is never E0500" | mentioned: a non-diagnostic, pinned by `corpus/core/` drop programs |
| 467 | §7 Drop | `E_DROP_SIGNATURE_INVALID` | "Any other receiver (`self`, `ref self`, `own self`) is refused with E_DROP_SIGNATURE_INVALID" | `core/cs07_drop_signature_invalid` |
| 515 | §9.1 | `E0500` | "A non-`Copy` place is moved (§3), so a later use of it is E0500" | `core/cs09_closure_moves_capture` |
| 531 | §9.3 | `E0500` | "An escaping closure captures every place by move ... using it afterwards is E0500" | `core/cs09_closure_moves_capture` |
| 552 | §9.5 | `E0500` | "a place declared after the group in the same scope ... is moved into the task. Using it afterwards is E0500" | `core/cs09_task_group_moves_late_local` |
| 562 | §9.6 | `E0500` | "`OnceFn(A) -> R` may be called once ... a second call is E0500" | `core/cs09_closure_moves_capture` |
| 626 | §11 | `E0418` | "Pin: `err_par_conflict` (already an error today, E0418)" | `core/cs11_par_conflict` |
| 683 | §11 | `E_RAII_ACROSS_YIELD` | "deferred.md's `CancelSafe` marker and `E_RAII_ACROSS_YIELD` are withdrawn" | retired |
| 758 | §14.4 | `E_PROVIDER_NEST`, `E0425` | "the compiler accepts 16 bindings nested this way ... and refuses the 17th with `E_PROVIDER_NEST` (`E0425`)" | `core/cs14_provider_nest` (the 16-deep run: `tests/mir_provider_binding_site.rs`) |
| 760 | §14.5 | `E_DYN_PROVIDER` | "coercing a type whose methods reach a provider-rooted resource, or a resource overridden at the coercion, is refused with `E_DYN_PROVIDER` at the coercion" | `design/s09_dyn_provider` |
| 762 | §14.6 | `E_NO_PROVIDER` | "A call that needs `R` where nothing supplies it is an error at that call (`E_NO_PROVIDER`), naming `R` and suggesting `with_provider[R]`" | `core/cs14_no_provider` |
| 768 | §14.9 | `E_NOT_CROSS_TASK` | "Several that only read `R` share a `ref P`, which requires `P` to be `CrossTask` (`E_NOT_CROSS_TASK` at the `with_provider`)" | `core/cs14_provider_not_cross_task` |
| 774 | §14.12 | `E_PROVIDER_UNSUPPORTED` | "TLS, WebSocket, `UdpSocket` and the `Server.serve` family are refused by the check (`E_PROVIDER_UNSUPPORTED`, naming the call and `Network`)" | `core/cs14_provider_unsupported` |
| 778 | §14.14 | `E_STATEFUL_DEFAULT` | "calls on `R` outside an override may use only `self` methods ... (`E_STATEFUL_DEFAULT`, naming the method)" | `core/cs14_stateful_default` |
| 804-814 | Appendix A | `E0500`, `E0509`, `E0200`, `E0418` | the table of where the legacy compiler differed | mentioned: history; the current answers are the `corpus/core/` pins it names |

## Library pages

| Page | Code | Sentence (key words) | Cell or reason |
|---|---|---|---|
| concurrency.md § `TaskGroup` (161) | `E0426` | "Handing such a function to a library method that calls it synchronously is refused by `karac check` (E0426), at the call" | `library/concurrency_suspending_fn_to_sync_method` |
| concurrency.md § Atomics (352) | `E_INTRINSIC_STDLIB_ONLY` | "a program that calls `fence` is refused, `E_INTRINSIC_STDLIB_ONLY`" | `library/concurrency_fence_refused` |
| io.md § Buffered I/O (186) | `E0297` | "Any other `R` or `W` is refused at check, E0297 ... the call that makes it buffer anything else is refused there" | `library/io_bufreader_other_source` |
| io.md § Networking (373) | `E_PROVIDER_UNSUPPORTED`, `E0421` | "under an override the check refuses them (`E_PROVIDER_UNSUPPORTED`) ... The check names the call and `Network` (E0421)" | `library/io_provider_unsupported` |
| io.md § Networking (373) | `E0422` | "a handle method that uses a resource overridden where its provider is bound (E0422, as for files)" | `library/io_handle_method_uses_override` |
| pool.md (48) | `E_NOT_CROSS_TASK` | "`Pool.new` or `with_health_check` refuses one that captures a `shared` value with `E_NOT_CROSS_TASK`" | `library/pool_factory_not_cross_task` |
