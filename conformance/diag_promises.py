"""Every diagnostic code the spec names, held to its documented trigger.
Each cell is a `.kara` under conformance/diag_promises/<page>/, or a
directory there holding `main.kara` (or a package's `src/main.kara`) and the other files of a module tree or
package (`kara.toml`: checked as a package from that directory). The
`.kara` file's (or `main.kara`'s) first comment lines say which sentence it holds and what it expects:

    // promise: design.md §5 ...: the sentence, quoted or paraphrased
    // message: text the spec quotes, which must appear in the message
    // flags: -W NAME                (optional: turns a lint on)
    // file: name_test.kara          (optional: the file name the rule reads)
    // broken: B-YYYY-MM-DD-N        (optional: the row of a promise that
                                     does not hold yet; the cell is counted
                                     known-broken, and fails once it holds)
    // anywhere: CODE                (optional: CODE must be reported, at no
                                     particular place: a manifest's diagnostics
                                     carry no line)
    // field: CODE KEY VALUE          (optional: a CODE record's KEY is VALUE)
    // at: CODE TEXT                 (optional: on each line marked CODE, the
                                     diagnostic's column is TEXT's first one)

and whose lines that must report a code end with `//~ CODE` (several codes
are written `//~ CODE1 CODE2`). Assertions per cell:

1. `karac check --output=json` (with the flags) reports each marked code on
   its marked line, and no marked code on any other line;
2. each `// at:` column holds, for a spec sentence that places the report
   ("reported at the escape", "at the `as` operator");
3. each `// message:` text appears in a diagnostic carrying one of the
   cell's codes.

The sentence map (conformance/diag_promises/SENTENCE_MAP.md) lists every
code the spec names, with its cell or why it has none.

    python3 conformance/diag_promises.py [--filter SUBSTR]
"""

import argparse
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

from harness import KARAC

HERE = Path(__file__).resolve().parent / "diag_promises"
MARK = re.compile(r"(?://|#)~\s*((?:[EW][A-Z0-9_]+\s*)+)$")


def header(src, key):
    out = []
    for line in src.splitlines():
        if not line.startswith("//"):
            break
        if line.startswith(f"// {key}:"):
            out.append(line.split(":", 1)[1].strip())
    return out


def diags(path, flags, cwd=None):
    cmd = [KARAC, "check", "--output=json", *flags] + ([str(path)] if path else [])
    r = subprocess.run(cmd, capture_output=True, text=True, cwd=cwd)
    try:
        out = json.loads(r.stdout)
        # `--target=` / `--targets=` reports one record per target.
        return out.get("diagnostics", []) + [d for t in out.get("targets", []) for d in t.get("diagnostics", [])]
    except json.JSONDecodeError:
        return [{"severity": "error", "code": "-", "line": 0, "message": "no JSON: " + (r.stdout + r.stderr)[-300:]}]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--filter", default="")
    args = ap.parse_args()
    passed = failed = known = 0
    cells = sorted(set(HERE.glob("*/*.kara")) | {p for p in HERE.glob("*/*") if p.is_dir()})
    for cell in cells:
        if args.filter not in str(cell):
            continue
        tree = cell.is_dir()
        entry = next((cell / e for e in ("main.kara", "src/main.kara", "src/lib.kara") if (cell / e).exists()), None) if tree else cell
        src = entry.read_text()
        flags = " ".join(header(src, "flags")).split()
        name = (header(src, "file") or ["main.kara"])[0]
        files = {name: src}
        if tree:
            files = {str(f.relative_to(cell)): f.read_text() for f in sorted(cell.rglob("*")) if f.is_file()}
        want = set()
        for fname, text in files.items():
            for n, line in enumerate(text.splitlines(), 1):
                m = MARK.search(line)
                if m:
                    for code in m.group(1).split():
                        want.add((code, Path(fname).name, n))
        anywhere = set(" ".join(header(src, "anywhere")).split())
        codes = {c for c, _, _ in want} | anywhere
        problems = []
        if not want and not anywhere:
            problems.append("the cell marks no line with //~ CODE")
        with tempfile.TemporaryDirectory(prefix="kara-diag-") as d:
            for fname, text in files.items():
                (Path(d) / fname).parent.mkdir(parents=True, exist_ok=True)
                (Path(d) / fname).write_text(text)
            if (Path(d) / "kara.toml").exists():
                ds = diags(None, flags, cwd=d)
            else:
                ds = diags(Path(d) / name, flags, cwd=d)
        got = {(x.get("code"), Path(str(x.get("file") or name)).name, x.get("line")) for x in ds}
        for code, f, n in sorted(want):
            if (code, f, n) not in got:
                at = sorted(f"{g}:{ln}" for c, g, ln in got if c == code)
                problems.append(f"{code} not reported at {f}:{n}" + (f" (reported at {at})" if at else ""))
        for code in sorted(anywhere):
            if not any(c == code for c, _, _ in got):
                problems.append(f"{code} not reported")
        for code, f, n in sorted(got, key=str):
            if code in codes and code not in anywhere and (code, f, n) not in want:
                problems.append(f"{code} also reported at {f}:{n}, which is not marked")
        for at in header(src, "at"):
            code, text = at.split(" ", 1)
            for c, f, n in sorted(want):
                if c != code:
                    continue
                line = files[next(k for k in files if Path(k).name == f)].splitlines()[n - 1]
                col = line.find(text) + 1
                cols = sorted(x.get("column") for x in ds if x.get("code") == c and x.get("line") == n
                              and Path(str(x.get("file") or name)).name == f)
                if col == 0:
                    problems.append(f"`// at:` text {text!r} is not on {f}:{n}")
                elif cols and col not in cols:
                    problems.append(f"{c} at {f}:{n} is at column {cols}, want {col} ({text!r})")
        for fl in header(src, "field"):
            code, key, val = fl.split(" ", 2)
            vals = [str(x.get(key)) for x in ds if x.get("code") == code]
            if val not in vals:
                problems.append(f"no {code} record has {key} = {val!r} (got {vals})")
        texts = [" ".join([x.get("message", ""), str(x.get("help", "")), " ".join(map(str, x.get("notes", []) or []))]
                          + [str(h.get("description", "")) for h in x.get("hints", []) or []])
                 for x in ds if x.get("code") in codes]
        for msg in header(src, "message"):
            if not any(msg in t for t in texts):
                problems.append(f"no {'/'.join(sorted(codes))} message contains {msg!r}")
        rel = cell.relative_to(HERE)
        broken = header(src, "broken")
        if broken and problems:
            known += 1
            print(f"KNOWN {rel} ({', '.join(broken)}): {problems[0]}")
            continue
        if broken:
            problems.append(f"holds now: delete `// broken: {', '.join(broken)}` and close the row")
        if problems:
            failed += 1
            print(f"FAIL {rel}: {' '.join(header(src, 'promise'))[:200]}")
            for pr in problems:
                print("    " + pr)
            for x in ds:
                print(f"      got {x.get('code')} {x.get('file')}:{x.get('line')}: {x.get('message', '')[:200]}")
        else:
            passed += 1
    print(f"diag_promises: {passed} passed, {failed} failed, {known} known-broken")
    sys.exit(1 if failed or not passed else 0)


if __name__ == "__main__":
    main()
