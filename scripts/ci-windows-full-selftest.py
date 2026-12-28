#!/usr/bin/env python3
"""Truth-table and negative CLI tests for ci-windows-full.py.

Covers: the conservative allowlist (known docs/ledger files that
already exist in the merge-base tree, and nothing else — no source
or test change is certified, literal-only or not), renames (both
paths), new/unknown/sensitive paths, mode changes, label override,
exact immutable base/head diff via a throwaway git repo (invalid/
missing SHAs, empty diff, the reviewer CLI negative cases), and the
workflow event/result truth table mirrored from ci.yml expressions.
"""
import importlib.util
import os
import pathlib
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("cwf", HERE / "ci-windows-full.py")
cwf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cwf)

failed = 0
total = 0


def check(name, got, want):
    global failed, total
    total += 1
    ok = got == want
    failed += not ok
    print(f"{'ok  ' if ok else 'FAIL'} {name}: want={want} got={got}")


def entry(status, old, new=None, base_paths=None,
          old_mode="100644", new_mode="100644", text_ok=True):
    if status == "A":
        new = old if new is None else new
        old, old_mode = None, "000000"
    if status == "D":
        new, new_mode = None, "000000"
    elif new is None:
        new = old
    if base_paths is None:
        # Default: the old side existed at the merge-base (modify /
        # delete / rename source); an added path did not.
        base_paths = [old] if old else []
    return {"status": status, "old": old, "new": new,
            "old_mode": old_mode, "new_mode": new_mode,
            "new_text_ok": text_ok,
            "base_paths": list(base_paths)}


def full(entries, labels=()):
    return cwf.classify(entries, labels)[0]


# --- certified low-risk: skip Windows shards ---
check("ledger only", full([entry("M", "docs/bugs-v2.jsonl")]), False)
check("ledger md", full([entry("M", "docs/bugs-v2.md")]), False)
check("existing docs md modify", full([entry("M", "docs/roadmap.md")]), False)
check("existing brainstorming md modify",
      full([entry("M", "brainstorming/notes.md")]), False)
check("existing docs md delete", full([entry("D", "docs/old.md")]), False)
check("root readme+changelog",
      full([entry("M", "README.md"), entry("M", "CHANGELOG.md")]), False)
check("license modify", full([entry("M", "LICENSE-MIT")]), False)
check("docs+ledger together",
      full([entry("M", "docs/roadmap.md"),
            entry("M", "docs/bugs-v2.jsonl")]), False)

# --- everything else: full Windows ---
check("empty diff", full([]), True)
check("label override", full([entry("M", "docs/roadmap.md")],
                              ("ci:windows-full",)), True)
check("other label no override", full([entry("M", "docs/roadmap.md")],
                                      ("bug",)), False)
check("new docs md (reviewer probe)",
      full([entry("A", "docs/new_platform_behavior.md")]), True)
check("new brainstorming md", full([entry("A", "brainstorming/new.md")]), True)
check("new root doc", full([entry("A", "CHANGELOG.md")]), True)
check("docs md rename to new path",
      full([entry("R", "docs/a.md", "docs/b.md")]), True)
check("docs script (reviewer probe)", full([entry("A", "docs/new.sh")]), True)
check("docs data json", full([entry("M", "docs/baseline.json")]), True)
check("new test (reviewer probe)",
      full([entry("A", "tests/new_platform_regression.rs")]), True)
check("bench ps1 (reviewer probe)",
      full([entry("A", "bench/windows/new.ps1")]), True)
check("corpus build.sh (reviewer probe)",
      full([entry("A", "corpus/native/build.sh")]), True)
check("broad lint glob gone", full([entry("M", "src/new_lint.rs")]), True)
# No source/test certification at all (reviewer 8047496667): even a
# literal-only or comment-only edit in these files runs full Windows.
check("typechecker cfg literal", full([entry("M", "src/typechecker.rs")]), True)
check("lexer keyword literal", full([entry("M", "src/lexer.rs")]), True)
check("parser include_str literal", full([entry("M", "src/parser.rs")]), True)
check("resolver diagnostic text", full([entry("M", "src/resolver.rs")]), True)
check("diagnostic_class text",
      full([entry("M", "src/diagnostic_class.rs")]), True)
check("help text", full([entry("M", "src/cli/help.rs")]), True)
check("formatter comment", full([entry("M", "src/formatter.rs")]), True)
check("ffi test oracle literal",
      full([entry("M", "tests/ffi_c_abi_layout_2026_11_22.rs")]), True)
check("existing test snapshot text",
      full([entry("M", "tests/resolver_typo.rs")]), True)
check("candidate add", full([entry("A", "src/resolver.rs")]), True)
check("candidate delete", full([entry("D", "src/resolver.rs")]), True)
check("test rename", full([entry("R", "tests/a.rs", "tests/b.rs")]), True)
check("rename docs->src", full([entry("R", "docs/a.md", "src/a.rs")]), True)
check("rename src->docs", full([entry("R", "src/a.rs", "docs/a.md")]), True)
check("runtime", full([entry("M", "runtime/src/tls.rs")]), True)
check("codegen", full([entry("M", "src/backend/mir/mod.rs")]), True)
check("workflow", full([entry("M", ".github/workflows/ci.yml")]), True)
check("script", full([entry("M", "scripts/ci-windows-full.py")]), True)
check("deps", full([entry("M", "Cargo.lock")]), True)
check("unknown src module", full([entry("M", "src/new_module.rs")]), True)
check("executable md", full([entry("M", "docs/design.md",
                                   new_mode="100755")]), True)
check("symlink", full([entry("M", "docs/design.md",
                             old_mode="120000", new_mode="120000")]), True)
check("typechange", full([entry("T", "docs/design.md")]), True)
check("path traversal", full([entry("M", "../docs/design.md")]), True)
check("copy status", full([entry("C", "docs/a.md", "docs/b.md")]), True)
check("missing path", full([{"status": "A", "old": None, "new": None,
                              "old_mode": "000000", "new_mode": "100644",
                              "base_paths": []}]), True)
check("unmerged", full([entry("U", "docs/design.md")]), True)
check("one bad file poisons set",
      full([entry("M", "docs/roadmap.md"),
            entry("M", "src/mir/interp.rs")]), True)
check("docs not in base tree",
      full([entry("M", "docs/roadmap.md", base_paths=[])]), True)
# Consumed docs (8049559968): embedded via include_str! or run as
# snippets, so editing one is a build/test-input change.
check("embedded library doc", full([entry("M", "docs/library/collections.md")]), True)
check("embedded library readme", full([entry("M", "docs/library/README.md")]), True)
check("embedded design doc", full([entry("M", "docs/design.md")]), True)
check("embedded core-semantics doc", full([entry("M", "docs/core-semantics.md")]), True)
check("embedded deferred doc", full([entry("M", "docs/deferred.md")]), True)
check("book snippet doc", full([entry("M", "docs/book/src/intro.md")]), True)
check("consumed doc delete", full([entry("D", "docs/library/collections.md")]), True)
# Binary / non-UTF-8 replacement content is never certified.
check("binary doc content", full([entry("M", "docs/something.md", text_ok=False)]), True)
check("binary ledger content", full([entry("M", "docs/bugs-v2.jsonl", text_ok=False)]), True)
check("unverified doc content",
      full([{"status": "M", "old": "docs/something.md",
             "new": "docs/something.md", "old_mode": "100644",
             "new_mode": "100644", "base_paths": ["docs/something.md"]}]), True)

# --- CLI against a throwaway git repo (exact immutable diff) ---
def sh(repo, *args, **kw):
    return subprocess.run(["git", "-C", str(repo), *args],
                          capture_output=True, text=True, **kw)


def cli(repo, base, head, labels=""):
    env = dict(os.environ)
    env.pop("GITHUB_OUTPUT", None)
    r = subprocess.run(
        [sys.executable, str(HERE / "ci-windows-full.py"),
         "--repo", str(repo), "--base", base, "--head", head,
         "--labels", labels],
        capture_output=True, text=True, env=env)
    assert r.returncode == 0, r.stderr
    return r.stdout.strip()


with tempfile.TemporaryDirectory() as td:
    repo = pathlib.Path(td)
    sh(repo, "init", "-q", "-b", "main")
    sh(repo, "config", "user.email", "t@example.com")
    sh(repo, "config", "user.name", "t")
    (repo / "docs").mkdir()
    (repo / "src").mkdir()
    (repo / "tests").mkdir()
    (repo / "docs" / "bugs-v2.jsonl").write_text("{}\n")
    (repo / "docs" / "roadmap.md").write_text("roadmap\n")
    (repo / "docs" / "something.md").write_text("something\n")
    (repo / "docs" / "library").mkdir()
    (repo / "docs" / "library" / "collections.md").write_text("collections\n")
    (repo / "src" / "typechecker.rs").write_text(
        '#[cfg(target_os = "windows")]\nfn f() {}\n')
    (repo / "src" / "lexer.rs").write_text(
        'fn f(word: &str) -> bool { word == "fn" }\n')
    (repo / "src" / "parser.rs").write_text(
        'const S: &str = include_str!("source.kara");\n')
    (repo / "tests" / "ffi_c_abi_layout_2026_11_22.rs").write_text(
        'fn t() { assert_eq!(out, "expected"); }\n')
    sh(repo, "add", "-A")
    sh(repo, "commit", "-qm", "base")
    base = sh(repo, "rev-parse", "HEAD").stdout.strip()

    def commit(msg):
        sh(repo, "add", "-A")
        sh(repo, "commit", "-qm", msg)
        return sh(repo, "rev-parse", "HEAD").stdout.strip()

    (repo / "docs" / "bugs-v2.jsonl").write_text('{"x":1}\n')
    head = commit("ledger")
    check("cli ledger-only skips", cli(repo, base, head).startswith(
        "windows_full=false"), True)
    check("cli label forces full",
          cli(repo, base, head, "ci:windows-full").startswith(
              "windows_full=true"), True)
    check("cli empty diff full", cli(repo, head, head).startswith(
        "windows_full=true"), True)
    check("cli short sha full", cli(repo, base[:7], head).startswith(
        "windows_full=true"), True)
    check("cli missing object full",
          cli(repo, "0" * 40, head).startswith("windows_full=true"), True)
    check("cli garbage sha full",
          cli(repo, "not-a-sha", head).startswith("windows_full=true"), True)

    (repo / "docs" / "roadmap.md").write_text("roadmap v2\n")
    head = commit("existing doc")
    check("cli existing doc skips", cli(repo, base, head).startswith(
        "windows_full=false"), True)

    # Reviewer negatives (8049559968): embedded doc, binary doc.
    parent = head
    (repo / "docs" / "library" / "collections.md").write_text("collections v2\n")
    head = commit("embedded doc")
    check("cli embedded library doc full", cli(repo, parent, head).startswith(
        "windows_full=true"), True)
    parent = head
    (repo / "docs" / "something.md").write_bytes(b"\x89PNG\x00\xff\xfe binary")
    head = commit("binary doc")
    check("cli binary doc full", cli(repo, parent, head).startswith(
        "windows_full=true"), True)
    parent = head
    (repo / "docs" / "something.md").write_bytes("caf\xe9 latin-1\n".encode("latin-1"))
    head = commit("non-utf8 doc")
    check("cli non-utf8 doc full", cli(repo, parent, head).startswith(
        "windows_full=true"), True)

    # Reviewer negative cases (8047496667), each isolated vs its parent.
    negatives = [
        ("cli cfg target_os literal full", "src/typechecker.rs",
         '#[cfg(target_os = "linux")]\nfn f() {}\n'),
        ("cli lexer keyword literal full", "src/lexer.rs",
         'fn f(word: &str) -> bool { word == "let" }\n'),
        ("cli include_str literal full", "src/parser.rs",
         'const S: &str = include_str!("different.kara");\n'),
        ("cli ffi test oracle literal full",
         "tests/ffi_c_abi_layout_2026_11_22.rs",
         'fn t() { assert_eq!(out, "different"); }\n'),
    ]
    for name, path, text in negatives:
        parent = sh(repo, "rev-parse", "HEAD").stdout.strip()
        (repo / path).write_text(text)
        head = commit(name)
        check(name, cli(repo, parent, head).startswith(
            "windows_full=true"), True)

    parent = sh(repo, "rev-parse", "HEAD").stdout.strip()
    (repo / "docs" / "new_platform_behavior.md").write_text("new\n")
    head = commit("new doc")
    check("cli new doc full", cli(repo, parent, head).startswith(
        "windows_full=true"), True)

    parent = head
    sh(repo, "mv", "docs/roadmap.md", "docs/renamed.md")
    head = commit("rename doc")
    check("cli doc rename to new path full",
          cli(repo, parent, head).startswith("windows_full=true"), True)

    parent = head
    sh(repo, "mv", "docs/bugs-v2.jsonl", "docs/renamed.jsonl")
    head = commit("rename ledger")
    check("cli ledger rename uncertified full",
          cli(repo, parent, head).startswith("windows_full=true"), True)

# --- workflow event/result truth table (mirrors ci.yml) ---
# Label events never trigger the workflow: ci:windows-full is read
# from the PR's labels on opened/synchronize/ready_for_review, and
# toggling draft->ready after a label change is the documented
# retrigger. The test job runs unless draft PR or whole-workflow
# cancellation; Windows omitted only on push (pre-existing) or on a
# ready PR whose classifier succeeded with explicit windows_full=false.
def matrix_os(event, draft, changes_result, output):
    if event == "pull_request" and draft:
        return None  # test job skipped, as before
    if event == "push":
        return ["ubuntu-latest"]
    if (event == "pull_request" and changes_result == "success"
            and output == "false"):
        return ["ubuntu-latest"]
    return ["ubuntu-latest", "windows-latest"]


BOTH = ["ubuntu-latest", "windows-latest"]
UBUNTU = ["ubuntu-latest"]
TRUTH = [
    (("push", False, "skipped", ""), UBUNTU),
    (("schedule", False, "skipped", ""), BOTH),
    (("workflow_dispatch", False, "skipped", ""), BOTH),
    (("pull_request", True, "skipped", ""), None),
    (("pull_request", False, "success", "false"), UBUNTU),
    (("pull_request", False, "success", "true"), BOTH),
    (("pull_request", False, "success", ""), BOTH),        # missing output
    (("pull_request", False, "failure", ""), BOTH),        # classifier failed
    (("pull_request", False, "failure", "false"), BOTH),   # unauthenticated
    (("pull_request", False, "cancelled", ""), BOTH),      # classifier cancelled
    (("pull_request", False, "skipped", ""), BOTH),
]
for args, want in TRUTH:
    check(f"truth {args}", matrix_os(*args), want)

# The YAML must encode exactly that: token assertions on ci.yml.
ci = (HERE.parent / ".github" / "workflows" / "ci.yml").read_text()
check("ci: no label-event fanout",
      "converted_to_draft, labeled" not in ci
      and "label-noise" not in ci
      and "github.event.label" not in ci, True)
check("ci: draft-ready retrigger documented",
      "draft" in ci and "ready" in ci and "ci:windows-full" in ci, True)
check("ci: no mutable files API", "pulls/" not in ci
      or "/files" not in ci, True)
check("ci: classifier from base sha",
      "ref: ${{ github.event.pull_request.base.sha }}" in ci, True)
check("ci: exact head passed to classifier",
      "--head \"${{ github.event.pull_request.head.sha }}\"" in ci, True)
check("ci: labels read on ready/sync events",
      "join(github.event.pull_request.labels.*.name" in ci, True)
check("ci: test survives classifier failure",
      "always() && !cancelled()" in ci, True)
check("ci: omit only success+explicit false",
      "needs.changes.result == 'success'" in ci
      and "needs.changes.outputs.windows_full == 'false'" in ci, True)
check("ci: windows clippy retained",
      "windows-lint:" in ci and "cargo clippy -p karac-runtime" in ci, True)

print(f"{total - failed}/{total} passed")
sys.exit(1 if failed else 0)
