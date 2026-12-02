"""Every sentence of the spec that promises a `karac fix`, held to the
promise. Each cell is a `.kara` under conformance/fix_promises/<page>/
whose first comment lines say which sentence it holds (`// promise: ...`)
and, when the fix is a lint that is off by default, the flags that turn it
on (`// flags: -W NAME`); the `.out` beside it is what the fixed program
prints. Three assertions per cell:

1. `karac check --output=json` (with the flags) reports at least one
   error or warning, and every one carries a machine-applicable fix
   (`replacement` or `fix_diff`, design.md § One fix shape);
2. after `karac fix` (with the same flags) the program checks with no
   error or warning;
3. the fixed program prints the `.out` on each lane.

The sentence map (conformance/fix_promises/SENTENCE_MAP.md) lists every
sentence of the spec that mentions `karac fix` or a machine-applicable
fix, and names its cell or says why it is no cell.

    python3 conformance/fix_promises.py [--lanes interp,build,asan] [--filter SUBSTR]
"""

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path

from harness import KARAC, run

HERE = Path(__file__).resolve().parent / "fix_promises"


def header(src, key):
    out = []
    for line in src.splitlines():
        if not line.startswith("//"):
            break
        if line.startswith(f"// {key}:"):
            out.append(line.split(":", 1)[1].strip())
    return out


def diags(path, flags):
    r = subprocess.run([KARAC, "check", "--output=json", *flags, str(path)], capture_output=True, text=True)
    try:
        return json.loads(r.stdout).get("diagnostics", [])
    except json.JSONDecodeError:
        return [{"severity": "error", "code": "-", "message": "no JSON: " + (r.stdout + r.stderr)[-300:]}]


def serious(ds):
    return [x for x in ds if x.get("severity") in ("error", "warning")]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lanes", default="interp,build")
    ap.add_argument("--filter", default="")
    args = ap.parse_args()
    lanes = tuple(args.lanes.split(","))
    passed = failed = 0
    for cell in sorted(HERE.glob("*/*.kara")):
        if args.filter not in str(cell):
            continue
        src = cell.read_text()
        want = cell.with_suffix(".out").read_text()
        flags = " ".join(header(src, "flags")).split()
        problems, fixed = [], src
        with tempfile.TemporaryDirectory(prefix="kara-fix-") as d:
            p = Path(d) / "main.kara"
            p.write_text(src)
            before = serious(diags(p, flags))
            if not before:
                problems.append("no diagnostic before the fix")
            for x in before:
                if not x.get("replacement") and not x.get("fix_diff"):
                    problems.append(f"no machine-applicable fix: {x.get('code')} {x.get('message', '')[:200]}")
            subprocess.run([KARAC, "fix", *flags, str(p)], capture_output=True, text=True)
            fixed = p.read_text()
            after = serious(diags(p, flags))
            for x in after:
                problems.append(f"after the fix: {x.get('code')} {x.get('message', '')[:200]}")
            if not after:
                res = run(fixed, backends=lanes)
                for lane in lanes:
                    for code, out, err in res.get(lane, []):
                        if code != 0 or out != want:
                            problems.append(f"[{lane}] exit {code}, got {out!r}, want {want!r} {err[-200:]}")
        rel = cell.relative_to(HERE)
        if problems:
            failed += 1
            print(f"FAIL {rel}: {' '.join(header(src, 'promise'))[:200]}")
            for pr in problems:
                print("    " + pr)
            print("    fixed text:\n" + "\n".join("      " + ln for ln in fixed.splitlines()))
        else:
            passed += 1
    print(f"fix_promises: {passed} passed, {failed} failed")
    sys.exit(1 if failed or not passed else 0)


if __name__ == "__main__":
    main()
