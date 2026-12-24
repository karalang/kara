#!/usr/bin/env python3
"""Classify whether a ready PR needs the full Windows test shards.

Fail-open: any error, empty/unknown input, label override, denylisted
path, or path matching neither list => windows_full=true. Skip only
when every changed file (both sides of renames) is allowlisted.
Audit line: windows_full=<bool> because <reason>
"""
import argparse, json, os, re, sys

DENY = [
    "runtime/**", "src/backend/**", "src/mir/**", "src/target.rs",
    "src/host_cpu.rs", "src/stack_grow.rs", "src/ffi_lint.rs",
    "src/concurrency/**", "src/concurrency.rs", "src/work_pool.rs",
    "src/cross_task_safe.rs", "src/cli/**", "src/main.rs", "src/bin/**",
    "src/repl/**", "src/git_fetch.rs", "src/http*.rs", "src/tls_conn.rs",
    "src/ws_frame.rs", "src/build_cache.rs", "src/manifest.rs",
    "src/lockfile.rs", "src/dep_*.rs", "src/install_spec.rs",
    "src/karac_toolchain.rs", "src/crash_report.rs", "kernel/**",
    "selfhost/**", "playground/**", "lsp/**", "registry-proxy/**",
    "hash/**",
    "tests/*ffi*", "tests/*net*", "tests/*udp*", "tests/*tcp*",
    "tests/*tls*", "tests/*http*", "tests/*process*", "tests/*fs_*",
    "tests/*file*", "tests/*path*", "tests/*thread*",
    "tests/*concurren*", "tests/*tooling*", "tests/*cli*",
    "tests/*link*", "tests/*abi*", "tests/*windows*",
    "tests/*signal*", "tests/*env*", "tests/*socket*",
    "Cargo.toml", "Cargo.lock", "**/Cargo.toml", "build.rs",
    "rust-toolchain.toml", ".cargo/**", "deny.toml", ".github/**",
    "scripts/**", "hooks/**", "docker/**", "conformance/**", "fuzz/**",
    "src/lib.rs", "src/cfg.rs", "src/codegen_queries.rs",
]

ALLOW = [
    "docs/**", "**/*.md", "brainstorming/**", "editors/**",
    "LICENSE-*", ".gitignore", ".gitattributes",
    "src/lexer.rs", "src/token.rs", "src/parser.rs", "src/parser/**",
    "src/ast.rs", "src/ast/**", "src/resolver.rs", "src/resolver/**",
    "src/alias_paths.rs", "src/binding_rename.rs", "src/module.rs",
    "src/module_*.rs", "src/def_*.rs", "src/prelude.rs",
    "src/catalog.rs", "src/typechecker.rs", "src/typechecker/**",
    "src/ty.rs", "src/typed_hir.rs", "src/lowering.rs",
    "src/monomorphization.rs", "src/impl_dispatch.rs",
    "src/exhaustive.rs", "src/attribute_validator.rs",
    "src/diagnostic_*.rs", "src/span_visitor.rs", "src/walker.rs",
    "src/use_classifier.rs", "src/effectchecker.rs",
    "src/effectchecker/**", "src/effect_graph.rs",
    "src/effect_render.rs", "src/ownership.rs", "src/ownership/**",
    "src/consume_class.rs", "src/rc_*.rs", "src/closure_escape.rs",
    "src/core_escape.rs", "src/formatter.rs", "src/formatter/**",
    "src/lints.rs", "src/*_lint.rs", "src/style_lints.rs",
    "src/chained_receiver_lint.rs", "src/doc.rs", "src/doc_std.rs",
    "src/comptime.rs", "src/comptime_mir.rs", "src/float_math.rs",
    "src/float_text.rs", "src/hasher_kind.rs", "src/simd_report.rs",
    "src/queries.rs", "src/*_queries.rs", "tests/**", "examples/**",
    "corpus/**", "bench/**",
]

def glob_re(pat):
    out, i = [], 0
    while i < len(pat):
        if pat.startswith("**/", i):
            out.append("(?:.*/)?"); i += 3
        elif pat.startswith("/**", i) and i + 3 == len(pat):
            out.append("(?:/.*)?"); i += 3
        elif pat.startswith("**", i):
            out.append(".*"); i += 2
        elif pat[i] == "*":
            out.append("[^/]*"); i += 1
        elif pat[i] == "?":
            out.append("[^/]"); i += 1
        else:
            out.append(re.escape(pat[i])); i += 1
    return re.compile("^" + "".join(out) + "$")

DENY_RE = [(p, glob_re(p)) for p in DENY]
ALLOW_RE = [(p, glob_re(p)) for p in ALLOW]

def classify(paths, labels=()):
    if "ci:windows-full" in labels:
        return True, "label ci:windows-full"
    if not paths:
        return True, "empty changed-file list (fail-open)"
    for path in paths:
        if not path or path.startswith("/") or ".." in path.split("/"):
            return True, f"unclassifiable path {path!r} (fail-open)"
        for pat, rx in DENY_RE:
            if rx.match(path):
                return True, f"denylisted {path} ({pat})"
        if not any(rx.match(path) for _, rx in ALLOW_RE):
            return True, f"unknown path {path} (fail-open)"
    return False, f"all {len(paths)} changed file(s) allowlisted"

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--files-json", help="gh api pulls/N/files JSON (array, or paginated arrays)")
    ap.add_argument("--labels", default="", help="comma-separated PR labels")
    ap.add_argument("paths", nargs="*")
    args = ap.parse_args()
    try:
        paths = list(args.paths)
        if args.files_json:
            with open(args.files_json) as f:
                data = json.load(f)
            # --paginate with --slurp gives [[...],[...]]; plain gives [...]
            if data and isinstance(data[0], list):
                data = [x for page in data for x in page]
            for entry in data:
                paths.append(entry["filename"])
                if entry.get("previous_filename"):
                    paths.append(entry["previous_filename"])
        labels = [x.strip() for x in args.labels.split(",") if x.strip()]
        full, reason = classify(paths, labels)
    except Exception as e:  # fail open, never break CI
        full, reason = True, f"classifier error {e!r} (fail-open)"
    value = "true" if full else "false"
    print(f"windows_full={value} because {reason}")
    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a") as f:
            f.write(f"windows_full={value}\n")
    return 0

if __name__ == "__main__":
    sys.exit(main())
