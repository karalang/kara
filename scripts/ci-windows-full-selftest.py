#!/usr/bin/env python3
"""Truth-table tests for ci-windows-full.py (worked examples incl.)."""
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location(
    "cwf", pathlib.Path(__file__).with_name("ci-windows-full.py"))
cwf = importlib.util.module_from_spec(spec); spec.loader.exec_module(cwf)

CASES = [
    # worked examples
    (["src/typechecker/supertrait.rs", "docs/bugs-v2.jsonl",
      "tests/supertrait_2026.rs"], (), False),          # #31 skip
    (["src/resolver.rs", "tests/resolver_typo.rs"], (), False),  # #32 skip
    (["src/mir/foreign.rs", "src/mir/interp.rs",
      "tests/ffi_c_abi_layout.rs", ".github/workflows/ci.yml"], (), True),  # #23
    (["tests/udp_send_parks_2026.rs", "docs/bugs-v2.jsonl"], (), True),  # #42
    (["tests/tooling_probe.rs", "docs/bugs-v2.jsonl"], (), True),  # #41
    # fail-open / overrides
    ([], (), True),
    (["src/lexer.rs"], ("ci:windows-full",), True),
    (["src/new_module.rs"], (), True),                  # unknown
    (["src/codegen_queries.rs"], (), True),
    (["src/ffi_lint.rs"], (), True),                    # deny beats *_lint
    (["src/cross_task_safe.rs"], (), True),
    (["scripts/ci-windows-full.py"], (), True),
    (["Cargo.lock"], (), True),
    (["runtime/src/lib.rs"], (), True),
    (["tests/net_echo.rs"], (), True),
    # allowlisted
    (["docs/bugs-v2.jsonl"], (), False),
    (["README.md", "src/parser/expr.rs", "src/ownership/check.rs",
      "tests/help_for_none.rs", "examples/demo.kara"], (), False),
    (["src/diagnostic_render.rs", "src/rc_share.rs"], (), False),
]

failed = 0
for paths, labels, want in CASES:
    got, reason = cwf.classify(paths, labels)
    ok = got == want
    failed += not ok
    print(f"{'ok  ' if ok else 'FAIL'} want={want} got={got} {paths} {labels} ({reason})")
print(f"{len(CASES)-failed}/{len(CASES)} passed")
sys.exit(1 if failed else 0)
