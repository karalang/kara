#!/usr/bin/env python3
"""Classify whether a ready PR needs the full Windows test shards.

Conservative, fail-open policy. The Windows shards may be omitted only
when a successful classification of the exact immutable base/head diff
proves every changed file is a known documentation / ledger file that
already exists in the merge-base tree:

* ``docs/**/*.md`` and ``brainstorming/**/*.md`` regular files that
  exist at the merge-base (a newly added document is NOT certified),
  except documents consumed as build/test inputs (below), and only
  when the new blob is verified UTF-8 text (no NUL bytes);
* the exact root documents below, likewise existing at the merge-base;
* ``docs/bugs-v2.jsonl`` / ``docs/bugs-v2.md``.

No source or test change is certified, however small: a literal-only
edit in a mixed-purpose compiler or test file can change platform
selection (``#[cfg(target_os = ...)]``), keyword recognition,
``include_str!`` build inputs, or a test oracle, and no lexical
heuristic proves otherwise. Everything else runs full Windows:
runtime/codegen/ABI/platform/TLS, any ``src/`` or ``tests/`` change,
dependency/build/workflow/script changes, new paths, renames whose
either side is uncertified (including a rename to a new document
path), mode/type changes, binary files, the ``ci:windows-full``
label, an empty diff, and any error or ambiguity in reading the
exact diff.

The diff is computed locally from the immutable event base/head SHAs
(merge-base..head, rename old/new paths both checked, base-tree
existence checked per path). No mutable or capped PR-files API is
consulted.

Audit line: windows_full=<bool> because <reason>
"""
import argparse
import os
import re
import subprocess
import sys

LABEL = "ci:windows-full"

# Exact known documentation / ledger files (root + ledger).
EXACT_DOCS = {
    "README.md",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "docs/bugs-v2.jsonl",
    "docs/bugs-v2.md",
}
# Markdown-only documentation trees. Extension-constrained and, in
# classify(), existence-constrained to the merge-base tree: a script,
# fixture, data file, or newly added document under these trees is
# NOT certified.
DOC_TREES = ("docs/", "brainstorming/")

# Documents that are build/test inputs, not prose: embedded with
# include_str! into production code (docs/library/* via
# src/cli/editor_signature.rs and src/doc_std.rs; design /
# core-semantics / deferred via src/cli/explain.rs,
# src/attribute_validator.rs and tests) or executed as snippets
# (docs/book/src via tests/book_snippets.rs). Editing one can change
# compiled behaviour or a test oracle, so it is never certified.
CONSUMED_DOC_PREFIXES = ("docs/library/", "docs/book/")
CONSUMED_DOC_EXACT = {
    "docs/design.md",
    "docs/core-semantics.md",
    "docs/deferred.md",
}

# Reason-only labels for the audit line; the decision is full either
# way (unknown paths also run full).
SENSITIVE_PREFIXES = (
    "runtime/", "src/", "tests/", "kernel/", "selfhost/", "lsp/",
    "playground/", "registry-proxy/", "hash/", ".github/", "scripts/",
    "hooks/", "docker/", "conformance/", "fuzz/", ".cargo/",
)
SENSITIVE_EXACT = {
    "Cargo.toml", "Cargo.lock", "build.rs", "rust-toolchain.toml",
    "deny.toml",
}

SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def is_doc_pattern(path):
    if path in EXACT_DOCS:
        return True
    return path.endswith(".md") and path.startswith(DOC_TREES)


def classify(entries, labels=()):
    """entries: dicts with status, old, new, old_mode, new_mode,
    base_paths (paths of this entry present in the merge-base tree).
    Returns (windows_full, reason)."""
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
        # Sensitive paths are denied before any allow path is
        # considered; no source/test change is ever certified.
        for path in paths:
            if path in SENSITIVE_EXACT or path.startswith(SENSITIVE_PREFIXES):
                return True, f"sensitive path {path}"
        for path in paths:
            if path in CONSUMED_DOC_EXACT or path.startswith(
                    CONSUMED_DOC_PREFIXES):
                return True, f"consumed build/test-input doc {path}"
        base_paths = set(e.get("base_paths") or ())
        if all(is_doc_pattern(p) and p in base_paths for p in paths):
            # The replacement blob must be verified UTF-8 text; a
            # binary/non-UTF-8 "document" is never certified.
            if status != "D" and e.get("new_text_ok") is not True:
                return True, f"binary/non-UTF-8 content for {paths} (fail-open)"
            continue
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
    raw = git(repo, "diff", "--raw", "--no-abbrev", "-z", "-M", merge_base, head)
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
            "new_blob": parts[3],
            "base_paths": [],
        })
    # Which of each entry's paths already exist as regular files in
    # the merge-base tree. Only those can be certified documents; a
    # path absent from the base (new document, rename target) cannot.
    for e in entries:
        for path in (e["old"], e["new"]):
            if not path:
                continue
            ls = git(repo, "ls-tree", "-z", merge_base, "--",
                     f":(literal){path}")
            if ls.returncode != 0:
                raise ValueError(f"git ls-tree failed for {path}")
            record = ls.stdout.rstrip("\0")
            if not record:
                continue
            # "<mode> <type> <sha>\t<path>"
            meta, _, listed = record.partition("\t")
            mode = meta.split()[0] if meta.split() else ""
            if listed == path and mode == "100644":
                e["base_paths"].append(path)
    # Verify the new blob of every entry is UTF-8 text without NUL
    # bytes. Anything unreadable or binary stays unverified, and
    # classify() fails open on it for otherwise-certified docs.
    for e in entries:
        e["new_text_ok"] = False
        blob = e.get("new_blob") or ""
        if e["status"] == "D" or not SHA_RE.match(blob):
            continue
        r = subprocess.run(
            ["git", "-C", repo, "cat-file", "blob", blob],
            capture_output=True, timeout=120)
        if r.returncode != 0 or b"\0" in r.stdout:
            continue
        try:
            r.stdout.decode("utf-8")
        except UnicodeDecodeError:
            continue
        e["new_text_ok"] = True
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
