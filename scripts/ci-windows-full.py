#!/usr/bin/env python3
"""Classify whether a ready PR needs the full Windows test shards.

Conservative, fail-open policy. The Windows shards may be omitted only
when a successful classification of the exact immutable base/head diff
proves every changed file is in one of these deliberately certified
classes:

* known documentation / ledger files: ``docs/**/*.md``,
  ``brainstorming/**/*.md``, the exact root documents below, and
  ``docs/bugs-v2.jsonl``;
* a diagnostic-text-only change to one exact front-end source file
  below, or to an existing ``tests/*.rs`` file, where the changed
  lines keep an identical code skeleton outside string/char literals
  and comments (a path alone never certifies a mixed-purpose file).

Everything else runs full Windows: runtime/codegen/ABI/platform/TLS,
dependency/build/workflow/script changes, new or deleted source/test
paths, renames whose either side is uncertified, mode/type changes,
binary files, the ``ci:windows-full`` label, an empty diff, and any
error or ambiguity in reading the exact diff.

The diff is computed locally from the immutable event base/head SHAs
(merge-base..head, rename old/new paths both checked). No mutable or
capped PR-files API is consulted.

Audit line: windows_full=<bool> because <reason>
"""
import argparse
import os
import re
import subprocess
import sys

LABEL = "ci:windows-full"

# Exact known documentation / ledger files (root).
EXACT_DOCS = {
    "README.md",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "docs/bugs-v2.jsonl",
    "docs/bugs-v2.md",
}
# Markdown-only documentation trees. Extension-constrained: a script,
# fixture, or data file under these trees is NOT certified.
DOC_TREES = ("docs/", "brainstorming/")

# Exact front-end files eligible for diagnostic-text-only changes.
# Eligibility additionally requires the skeleton check in
# diagnostic_text_only(); listing here certifies nothing by itself.
DIAGNOSTIC_CANDIDATES = {
    "src/diagnostic_class.rs",
    "src/diagnostic_attrs_lint.rs",
    "src/cli/help.rs",
    "src/lexer.rs",
    "src/parser.rs",
    "src/resolver.rs",
    "src/typechecker.rs",
    "src/effectchecker.rs",
    "src/ownership.rs",
    "src/formatter.rs",
}

# Reason-only labels for the audit line; the decision is full either
# way (unknown paths also run full).
SENSITIVE_PREFIXES = (
    "runtime/", "src/backend/", "src/mir/", "src/concurrency",
    "src/cli/", "kernel/", "selfhost/", "lsp/", "playground/",
    "registry-proxy/", "hash/", ".github/", "scripts/", "hooks/",
    "docker/", "conformance/", "fuzz/", ".cargo/",
)
SENSITIVE_EXACT = {
    "Cargo.toml", "Cargo.lock", "build.rs", "rust-toolchain.toml",
    "deny.toml", "src/lib.rs", "src/main.rs", "src/cfg.rs",
    "src/target.rs", "src/host_cpu.rs", "src/stack_grow.rs",
    "src/tls_conn.rs", "src/manifest.rs", "src/lockfile.rs",
}

SHA_RE = re.compile(r"^[0-9a-f]{40}$")
STRING_RE = re.compile(
    r'"(?:\\.|[^"\\])*"'          # "..." with escapes
    r"|r(#+)\"(?:.|\n)*?\"\1"     # raw string on one line
    r"|'(?:\\.|[^'\\])'"          # char literal
)


def is_doc(path):
    if path in EXACT_DOCS:
        return True
    return path.endswith(".md") and path.startswith(DOC_TREES)


def is_diagnostic_candidate(path):
    if path in DIAGNOSTIC_CANDIDATES:
        return True
    # Existing top-level test files may ride along only with the same
    # skeleton-identical text change; added/deleted/renamed tests are
    # rejected by status before this is consulted.
    return (
        path.startswith("tests/")
        and path.endswith(".rs")
        and "/" not in path[len("tests/"):]
    )


def skeleton(line):
    """Line with literal contents blanked and whitespace collapsed.

    Returns None when the line is not a comment, blank, or a line
    containing at least one string/char literal.
    """
    stripped = line.strip()
    if not stripped:
        return ""
    if stripped.startswith("//"):
        return "//"
    if stripped.startswith("/*") or stripped.startswith("*/") or stripped == "*":
        return "/*"
    if stripped.startswith("* "):
        return "*"
    if not STRING_RE.search(line):
        return None
    blanked = STRING_RE.sub('""', line)
    return re.sub(r"\s+", " ", blanked).strip()


def diagnostic_text_only(removed, added):
    """True iff the change alters only literal/comment text.

    Equal counts: each removed/added pair (diff order) must share an
    identical skeleton, so only literal or comment contents changed.
    Unequal counts: every changed line must be blank, a comment, or a
    pure literal line (e.g. a wrapped message continuation); adding or
    removing a whole code line is never certified.
    """
    if not removed and not added:
        return False
    if len(removed) == len(added):
        for old, new in zip(removed, added):
            old_skel, new_skel = skeleton(old), skeleton(new)
            if old_skel is None or new_skel is None or old_skel != new_skel:
                return False
        return True
    for line in removed + added:
        stripped = line.strip()
        if not stripped or stripped.startswith(("//", "/*", "*/", "* ")):
            continue
        if STRING_RE.fullmatch(stripped.rstrip(",;)]}")):
            continue
        return False
    return True


def classify(entries, labels=()):
    """entries: dicts with status, old, new, old_mode, new_mode,
    removed, added. Returns (windows_full, reason)."""
    if LABEL in labels:
        return True, f"label {LABEL}"
    if not entries:
        return True, "empty diff (fail-open)"
    for e in entries:
        status, old, new = e["status"], e.get("old"), e.get("new")
        if status == "A":
            paths = [new] if new else []
        elif status == "D":
            paths = [old] if old else []
        elif status == "R":
            paths = [p for p in (old, new) if p]
            if len(paths) != 2:
                paths = []
        else:  # M and anything else: both sides name the same file
            paths = [new] if new and old == new else []
        if not paths:
            return True, f"missing path for status {status} (fail-open)"
        for path in paths:
            if not path or path.startswith("/") or ".." in path.split("/"):
                return True, f"unclassifiable path {path!r} (fail-open)"
        if status not in ("A", "M", "D", "R"):
            return True, f"status {status} for {paths} (fail-open)"
        # Regular files only; executable/symlink/submodule/mode change
        # is never certified.
        modes = {e.get("old_mode"), e.get("new_mode")} - {"000000", None}
        if modes != {"100644"}:
            return True, f"mode {sorted(modes)} for {paths} (fail-open)"
        if all(is_doc(p) for p in paths):
            continue
        if status == "M" and len(paths) == 1 and is_diagnostic_candidate(paths[0]):
            if diagnostic_text_only(e.get("removed", []), e.get("added", [])):
                continue
            return True, f"non-diagnostic-text change in {paths[0]}"
        if status == "R" and all(
            p in DIAGNOSTIC_CANDIDATES for p in paths
        ) and diagnostic_text_only(e.get("removed", []), e.get("added", [])):
            continue
        for path in paths:
            if path in SENSITIVE_EXACT or path.startswith(SENSITIVE_PREFIXES):
                return True, f"sensitive path {path}"
        return True, f"uncertified path {paths} status {status} (fail-open)"
    return False, f"all {len(entries)} changed file(s) certified low-risk"


def git(repo, *args):
    return subprocess.run(
        ["git", "-C", repo, *args],
        capture_output=True, text=True, timeout=120,
    )


def read_entries(repo, base, head):
    """Exact merge-base..head diff entries, or raise ValueError."""
    for sha in (base, head):
        if not SHA_RE.match(sha or ""):
            raise ValueError(f"not a full commit SHA: {sha!r}")
        if git(repo, "cat-file", "-e", f"{sha}^{{commit}}").returncode != 0:
            raise ValueError(f"commit object missing: {sha}")
    mb = git(repo, "merge-base", base, head)
    if mb.returncode != 0 or not SHA_RE.match(mb.stdout.strip()):
        raise ValueError("no merge-base for base/head")
    merge_base = mb.stdout.strip()
    raw = git(repo, "diff", "--raw", "-z", "-M", merge_base, head)
    if raw.returncode != 0:
        raise ValueError(f"git diff --raw failed: {raw.stderr.strip()}")
    fields = raw.stdout.split("\0")
    entries, i = [], 0
    while i < len(fields):
        meta = fields[i]
        i += 1
        if not meta:
            continue
        # :oldmode newmode oldsha newsha STATUS[score]
        parts = meta.split()
        if len(parts) != 5 or not parts[0].startswith(":"):
            raise ValueError(f"unparsable raw diff record {meta!r}")
        status = parts[4][0]
        if status in ("R", "C"):
            old, new = fields[i], fields[i + 1]
            i += 2
        else:
            old = new = fields[i]
            i += 1
            if status == "A":
                old = None
            elif status == "D":
                new = None
        entries.append({
            "status": status, "old": old, "new": new,
            "old_mode": parts[0][1:], "new_mode": parts[1],
            "removed": [], "added": [],
        })
    # Changed lines only where the skeleton check may apply.
    for e in entries:
        paths = [p for p in (e["old"], e["new"]) if p]
        if e["status"] in ("M", "R") and any(
            is_diagnostic_candidate(p) for p in paths
        ):
            spec = [f":(literal){p}" for p in paths]
            diff = git(repo, "diff", "-M", "-U0", "--no-color",
                       merge_base, head, "--", *spec)
            if diff.returncode != 0 or "Binary files" in diff.stdout:
                raise ValueError(f"git diff failed for {paths}")
            for line in diff.stdout.splitlines():
                if line.startswith("---") or line.startswith("+++"):
                    continue
                if line.startswith("-"):
                    e["removed"].append(line[1:])
                elif line.startswith("+"):
                    e["added"].append(line[1:])
    return entries


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--base", required=True, help="immutable PR base SHA")
    ap.add_argument("--head", required=True, help="immutable PR head SHA")
    ap.add_argument("--labels", default="", help="comma-separated PR labels")
    ap.add_argument("--repo", default=".")
    args = ap.parse_args(argv)
    labels = [x.strip() for x in args.labels.split(",") if x.strip()]
    try:
        entries = read_entries(args.repo, args.base, args.head)
        full, reason = classify(entries, labels)
    except Exception as exc:  # fail open, never certify on error
        full, reason = True, f"classifier error {exc!r} (fail-open)"
    value = "true" if full else "false"
    print(f"windows_full={value} because {reason}")
    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a") as f:
            f.write(f"windows_full={value}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
