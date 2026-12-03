# Known corpus failures

Every corpus entry that fails on mir-llvm or mir-interp, with the ledger row or the reason that explains it. A failure nobody can name reads as fine; this table is where each one gets a name. Update it when a failure appears or goes away.

## Failing now (2026-12-03, karac e47c04f5fb)

| Entry | Lanes | Failure | Explained by |
|---|---|---|---|
| fixtures/codegen/families/b_2026_10_03_25/e2e_bare_sort_family_elements_match_interp | both | the `(F64, i64)` sort line: `(0.0,-1)` before `(-0.0,0)` | B-2026-12-03-17 (open, miscompile) |

Kata entries that time out on mir-interp carry `interp_skip` (the reason and sha in the value) and are counted as `interp-skip=`, not here.

## Resolved 2026-12-03: the 65 that failed on both lanes before

The non-kata entries that failed before and after the 2026-12-02 re-extract (65 on each lane at 097fbffdf and again at e397793d09). None was a compiler bug except the one above. Each now passes, is skipped with its reason, or is counted as `deferred=`.

| Entry | Failure then | Resolution |
|---|---|---|
| diagnostics/e0326 | expected a refusal (E0326), program ran (exit 0) | fixed by B-2026-12-02-205 before this pass |
| examples/ssr_counter/ssr_counter | expected a refusal (), program ran (exit 0) | web-track items do not exist in a v1 build (design.md § 16); native output = legacy.out |
| fixtures/cli/GATED_TYPE_ERROR | expected a refusal (), program ran (exit 0) | web-track items do not exist in a v1 build (design.md § 16); native output = legacy.out |
| fixtures/cli/WASM_SIMD_VECTOR_PROGRAM | stdout differs (8 vs 6 bytes) | literal_oracle: the test's own literal is the v2 stdout |
| fixtures/cli/a_pinned_fx_hasher_stops_the_order_moving_while_the_default_keeps_moving | stdout differs (131 vs 131 bytes) | hash-order pin re-recorded at seed 1; the test asserts no order |
| fixtures/cli/bindings_explicit_component_emits_embedded_component | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/cli/target_skip_fixture | expected a refusal (), program ran (exit 0) | web-track items do not exist in a v1 build (design.md § 16); native output = legacy.out |
| fixtures/cli/test_link_directive_resolves_real_library_e2e | stdout differs (12 vs 0 bytes) | literal_oracle: the test's own literal is the v2 stdout |
| fixtures/cli/wasm_browser_build_and_run_e2e | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/cli/wasm_browser_dts_types_scalar_exports | expected a refusal (), program ran (exit 0) | web-track items do not exist in a v1 build (design.md § 16); native output = legacy.out |
| fixtures/cli/wasm_browser_inline_string_survives_export_at_every_length | expected a refusal (), program ran (exit 0) | web-track items do not exist in a v1 build (design.md § 16); native output = legacy.out |
| fixtures/cli/wasm_browser_rich_exports_marshal_e2e | expected a refusal (), program ran (exit 0) | web-track items do not exist in a v1 build (design.md § 16); native output = legacy.out |
| fixtures/cli/wasm_f16_arithmetic_build_and_run_e2e | stdout differs (203 vs 195 bytes) | literal_oracle: the test's own literal is the v2 stdout |
| fixtures/cli/wasm_require_simd_fires_on_simd128_opt_out | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/cli/wasm_wasi_extern_c_stays_loud_undefined | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/cli/wasm_wasi_host_fn_e2e | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/codegen/attrs_ir/test_e2e_extern_link_name_binds_foreign_symbol | stdout differs (0 vs 3 bytes) | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/codegen/borrows/e2e_generic_refinement_alias_projects_for_reads | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/families/b_2026_10_03_25/e2e_bare_sort_family_elements_match_interp | stdout differs (683 vs 665 bytes) | **still fails**: B-2026-12-03-17 (F64 tuple sort ignores totalOrder); floats in expected.out re-derived |
| fixtures/codegen/io_runtime/the_two_hashers_order_the_same_keys_differently_in_one_process | stdout differs (124 vs 124 bytes) | hash-order pin re-recorded at seed 1; the test asserts no order |
| fixtures/codegen/iter_range/e2e_iter_rev_bound_vec_reverse_iterate | expected a refusal (), program ran (exit 0) | stale `v2_reject` dropped: `map().rev()` is double-ended now (iterators.md); legacy output kept |
| fixtures/codegen/numerics/e2e_vector_bf16_operations_lower_without_a_native_bfloat_node | stdout differs (97 vs 83 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_adjacent_vec_load_shapes | stdout differs (23 vs 15 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_call_initialized_binding_and_arith | stdout differs (9 vs 5 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_exp_ln_f64_accuracy | stdout differs (157 vs 157 bytes) | stale: legacy exp was 1 ulp off; v2 is correctly rounded |
| fixtures/codegen/numerics/test_e2e_vector_f16_transcendentals_match_the_scalar_and_the_interpreter | stdout differs (211 vs 216 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_integer_shift | stdout differs (22 vs 20 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_ln_polynomial_accuracy | stdout differs (44 vs 69 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_reduction_as_chain_receiver | stdout differs (38 vs 24 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_simd_math_bits | stdout differs (40 vs 36 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_simd_math_rounding | stdout differs (36 vs 20 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_vector_simd_math_transcendentals | stdout differs (24 vs 14 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_e2e_volatile_cell_read_write_roundtrip | refused (exit 1): error[E0113]: source.kara:2:22: `std.embedded` has no item `VolatileCell | `deferred` set (VolatileCell / LazyExpr are not in 0.8) |
| fixtures/codegen/numerics/test_ir_vector_adjacent_vec_load_fuses | stdout differs (8 vs 4 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_ir_vector_exp_ln_f64_use_rationals_not_intrinsics | stdout differs (18 vs 19 bytes) | stale: legacy exp was 1 ulp off; v2 is correctly rounded |
| fixtures/codegen/numerics/test_ir_vector_f16_unary_math_computes_in_f32 | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_ir_vector_floor_uses_vector_intrinsic | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_ir_vector_sqrt_uses_vector_intrinsic | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_cast_from_int_to_float | stdout differs (8 vs 4 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_cast_from_unsigned_to_float | stdout differs (12 vs 8 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_cross_f64_orthonormal | stdout differs (12 vs 6 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_dot_f64 | stdout differs (5 vs 3 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_f32_literal_lanes_coerce_to_element_type | stdout differs (15 vs 9 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_f32_suffixless_lanes | stdout differs (8 vs 6 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_f64_elementwise_div | stdout differs (8 vs 4 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_load_masked_float | stdout differs (16 vs 12 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_reduce_sum_f64 | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_scatter_partial_indices_float | stdout differs (12 vs 10 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/test_vector_store_masked_float | stdout differs (8 vs 6 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/numerics/vector_bf16_operations_emit_no_native_bfloat_node | stdout differs (179 vs 145 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/codegen/strings/e2e_baked_stdlib_enum_display_and_qualified_match | stdout differs (51 vs 37 bytes) | stale: IoError/VarError Display (io.md § Display) |
| fixtures/codegen/structs/host_fn_lowers_to_external_declaration | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/interpreter/borrows/test_interp_generic_refinement_alias_iterates_and_reads_fields | stdout differs (4 vs 2 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/interpreter/frames/test_lazyframe_constant_folding_preserves_errors_2 | refused (exit 3): error[mir]: llvm: MIR to LLVM: native `LazyExpr[Vec[i64]].lit` is not lo | `deferred` set (VolatileCell / LazyExpr are not in 0.8) |
| fixtures/interpreter/io_runtime/test_stdlib_wrapper_runtime_error_attributed_to_call_site | refused (exit 3): error[mir]: llvm: MIR to LLVM: native `LazyExpr[i64].lit` is not lowered | `deferred` set (VolatileCell / LazyExpr are not in 0.8) |
| fixtures/interpreter/misc/test_volatile_cell_rejected_under_tree_walk_interpreter | refused (exit 1): error[E0113]: source.kara:1:22: `std.embedded` has no item `VolatileCell | `deferred` set (VolatileCell / LazyExpr are not in 0.8) |
| fixtures/interpreter/numerics/test_vector_cast_from_roundtrip | stdout differs (16 vs 12 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/interpreter/numerics/test_vector_f16_transcendentals_are_computed_without_overflowing_the_lane | stdout differs (161 vs 149 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/interpreter/numerics/test_vector_f32_suffixless_lanes | stdout differs (8 vs 6 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/interpreter/numerics/test_vector_unary_math_rounds_lanes_to_element_width | stdout differs (82 vs 91 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/interpreter/structs/test_f16_arithmetic_results_are_representable_in_f16 | stdout differs (203 vs 195 bytes) | stale: float Display (core-types.md: always `.` or exponent, shortest round-trip) |
| fixtures/mir_build/mir_build_parse_agrees_with_the_interpreter | stdout differs (433 vs 436 bytes) | stale: `u8.parse("-0")` is Ok(0) (ruling 2026-11-16) |
| fixtures/mir_library/a_table_reads_the_same_after_removes_leave_holes | stdout differs (1688 vs 1688 bytes) | hash-order pin re-recorded at seed 1; the test asserts no order |
| fixtures/park_and_wake/test_park_and_wake_round_trip | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |
| fixtures/park_and_wake/test_park_twice_same_fd_reregisters | exit 2, expected 1 | `expect = "skip"`: calls an extern "C" fn only its test's host provides |

Kata 2089's `target` and `bench/target` arms failed with `no expected.out` in local runs only: `.gitignore`'s `target/` kept any directory named `target` out of git, so the entries were never committed. `.gitignore` now re-includes `/corpus/**/target/`, and both are pinned to the kata's Python mirror.
