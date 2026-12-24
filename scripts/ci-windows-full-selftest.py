#!/usr/bin/env python3
"""Truth-table and negative CLI tests for ci-windows-full.py.

Covers: the conservative allowlist (docs/ledger + skeleton-identical
diagnostic text only), renames (both paths), new/unknown/sensitive
paths, mode changes, label override, exact immutable base/head diff
via a throwaway git repo (invalid/missing SHAs, empty diff), and the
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


def entry(status, old, new=None, removed=(), added=(),
          old_mode="100644", new_mode="100644"):
    if status == "A":
        new = old if new is None else new
        old, old_mode = None, "000000"
    if status == "D":
        new, new_mode = None, "000000"
    elif new is None:
        new = old
    return {"status": status, "old": old, "new": new,
            "old_mode": old_mode, "new_mode": new_mode,
            "removed": list(removed), "added": list(added)}


def full(entries, labels=()):
    return cwf.classify(entries, labels)[0]


MSG_OLD = ['        return Err("did you mean {name}?".into());']
MSG_NEW = ['        return Err("did you mean `{name}`?".into());']
CODE_OLD = ["    if count > 3 {"]
CODE_NEW = ["    if count > 4 {"]

# --- certified low-risk: skip Windows shards ---
check("ledger only", full([entry("M", "docs/bugs-v2.jsonl")]), False)
check("docs md modify", full([entry("M", "docs/design.md")]), False)
check("docs md add", full([entry("A", "docs/new-note.md")]), False)
check("docs md delete", full([entry("D", "docs/old.md")]), False)
check("docs md rename", full([entry("R", "docs/a.md", "docs/b.md")]), False)
check("root readme+changelog",
      full([entry("M", "README.md"), entry("M", "CHANGELOG.md")]), False)
check("diagnostic message text",
      full([entry("M", "src/resolver.rs", removed=MSG_OLD, added=MSG_NEW)]),
      False)
check("diagnostic comment text",
      full([entry("M", "src/typechecker.rs",
                  removed=["// explains the error"],
                  added=["// explains the error clearly"])]), False)
check("diagnostic + ledger + test snapshot text",
      full([entry("M", "src/resolver.rs", removed=MSG_OLD, added=MSG_NEW),
            entry("M", "docs/bugs-v2.jsonl"),
            entry("M", "tests/resolver_typo.rs",
                  removed=['    assert!(err.contains("did you mean"));'],
                  added=['    assert!(err.contains("did you mean `"));'])]),
      False)
check("diagnostic candidate rename, text only",
      full([entry("R", "src/formatter.rs", "src/ownership.rs",
                  removed=MSG_OLD, added=MSG_NEW)]), False)

# --- everything else: full Windows ---
check("empty diff", full([]), True)
check("label override", full([entry("M", "docs/design.md")],
                              ("ci:windows-full",)), True)
check("other label no override", full([entry("M", "docs/design.md")],
                                      ("bug",)), False)
check("docs script (reviewer probe)", full([entry("A", "docs/new.sh")]), True)
check("docs data json", full([entry("M", "docs/baseline.json")]), True)
check("new test (reviewer probe)",
      full([entry("A", "tests/new_platform_regression.rs")]), True)
check("bench ps1 (reviewer probe)",
      full([entry("A", "bench/windows/new.ps1")]), True)
check("corpus build.sh (reviewer probe)",
      full([entry("A", "corpus/native/build.sh")]), True)
check("broad lint glob gone", full([entry("M", "src/new_lint.rs")]), True)
check("typechecker logic change",
      full([entry("M", "src/typechecker.rs",
                  removed=CODE_OLD, added=CODE_NEW)]), True)
check("mixed-purpose skeleton change",
      full([entry("M", "src/resolver.rs",
                  removed=['    suggest("a", first);'],
                  added=['    suggest("a", second);'])]), True)
check("added code line in candidate",
      full([entry("M", "src/resolver.rs", removed=[],
                  added=['    warn("new diagnostic");'])]), True)
check("candidate add", full([entry("A", "src/resolver.rs")]), True)
check("candidate delete", full([entry("D", "src/resolver.rs")]), True)
check("test logic change",
      full([entry("M", "tests/resolver_typo.rs",
                  removed=CODE_OLD, added=CODE_NEW)]), True)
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
                              "removed": [], "added": []}]), True)
check("unmerged", full([entry("U", "docs/design.md")]), True)
check("one bad file poisons set",
      full([entry("M", "docs/design.md"),
            entry("M", "src/mir/interp.rs")]), True)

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
    (repo / "docs" / "bugs-v2.jsonl").write_text("{}\n")
    (repo / "src" / "resolver.rs").write_text(
        'fn f() { Err("did you mean?".into()); }\n')
    sh(repo, "add", "-A")
    sh(repo, "commit", "-qm", "base")
    base = sh(repo, "rev-parse", "HEAD").stdout.strip()

    (repo / "docs" / "bugs-v2.jsonl").write_text('{"x":1}\n')
    sh(repo, "commit", "-qam", "ledger")
    head = sh(repo, "rev-parse", "HEAD").stdout.strip()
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

    (repo / "src" / "resolver.rs").write_text(
        'fn f() { Err("did you mean `x`?".into()); }\n')
    sh(repo, "commit", "-qam", "message")
    head2 = sh(repo, "rev-parse", "HEAD").stdout.strip()
    check("cli diagnostic text skips", cli(repo, base, head2).startswith(
        "windows_full=false"), True)

    (repo / "src" / "resolver.rs").write_text(
        'fn f() { if true { Err("did you mean `x`?".into()); } }\n')
    sh(repo, "commit", "-qam", "logic")
    head3 = sh(repo, "rev-parse", "HEAD").stdout.strip()
    check("cli logic change full", cli(repo, base, head3).startswith(
        "windows_full=true"), True)

    sh(repo, "mv", "docs/bugs-v2.jsonl", "docs/renamed.jsonl")
    sh(repo, "commit", "-qam", "rename ledger")
    head4 = sh(repo, "rev-parse", "HEAD").stdout.strip()
    check("cli ledger rename uncertified full",
          cli(repo, head3, head4).startswith("windows_full=true"), True)

# --- workflow event/result truth table (mirrors ci.yml) ---
# test job runs unless draft PR or whole-workflow cancellation;
# Windows omitted only on push (pre-existing) or on a ready PR whose
# classifier job succeeded with explicit windows_full=false.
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
check("ci: labeled/unlabeled retrigger",
      "labeled" in ci and "unlabeled" in ci, True)
check("ci: no mutable files API", "pulls/" not in ci
      or "/files" not in ci, True)
check("ci: classifier from base sha",
      "ref: ${{ github.event.pull_request.base.sha }}" in ci, True)
check("ci: exact head passed to classifier",
      "--head \"${{ github.event.pull_request.head.sha }}\"" in ci, True)
check("ci: test survives classifier failure",
      "always() && !cancelled()" in ci, True)
check("ci: omit only success+explicit false",
      "needs.changes.result == 'success'" in ci
      and "needs.changes.outputs.windows_full == 'false'" in ci, True)
check("ci: windows clippy retained",
      "windows-lint:" in ci and "cargo clippy -p karac-runtime" in ci, True)
check("ci: label guard for unrelated labels",
      "github.event.label.name == 'ci:windows-full'" in ci, True)

print(f"{total - failed}/{total} passed")
sys.exit(1 if failed else 0)
