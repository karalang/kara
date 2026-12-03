"""Cells whose rule shows only to a user without root: root reads and lists
any path, so a permission check never fails for it. Each `.kara` in
conformance/as_nobody runs as uid/gid 65534 through `setpriv` (as root, in a
container), on the interpreter and as a compiled binary (built as the
caller, run as 65534), in its own empty, world-writable directory, and its
stdout must equal the `.out` beside it.

    python3 conformance/as_nobody.py [--lanes interp,build]

As root it needs `setpriv` able to switch to 65534; without one it prints
`SKIP as_nobody:` with the reason and runs nothing. As any other user the
cells run as that user, whom the permission checks already bind.
"""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from harness import KARAC, has_backend

HERE = Path(__file__).resolve().parent / "as_nobody"
AS = ["setpriv", "--reuid=65534", "--regid=65534", "--clear-groups"]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lanes", default="interp,build")
    lanes = ap.parse_args().lanes.split(",")
    global AS
    if os.geteuid() != 0:
        # Not root: the permission checks already apply to this user, so
        # the cells run as it, with no switch.
        AS = []
    else:
        why = None
        if not shutil.which("setpriv"):
            why = "no setpriv to drop from root to uid 65534"
        else:
            r = subprocess.run(AS + ["true"], capture_output=True, text=True)
            if r.returncode != 0:
                why = f"setpriv could not drop to uid 65534: {(r.stderr or r.stdout).strip()[:200]}"
        if why:
            # Root reads and lists any path, so run as root the cells would
            # fail for a reason that is not theirs: skip, and say why.
            print(f"SKIP as_nobody: {why}; nothing ran")
            sys.exit(0)
    passed = failed = 0
    for cell in sorted(HERE.glob("*.kara")):
        want = cell.with_suffix(".out").read_text()
        with tempfile.TemporaryDirectory(prefix="kara-nobody-") as d:
            os.chmod(d, 0o755)
            src = Path(d) / "main.kara"
            shutil.copy(cell, src)
            os.chmod(src, 0o644)
            runs = {}

            def once(cmd):
                work = tempfile.mkdtemp(dir=d)
                os.chmod(work, 0o777)
                r = subprocess.run(AS + cmd, capture_output=True, text=True, cwd=work, timeout=600,
                                   env=dict(os.environ, HOME=work))
                return r.returncode, r.stdout, r.stderr

            if "interp" in lanes:
                runs["interp"] = once([KARAC, "__mir-run", str(src)])
            if "build" in lanes and has_backend():
                exe = Path(d) / "main.bin"
                b = subprocess.run([KARAC, "build", "-o", str(exe), str(src)], capture_output=True, text=True)
                runs["build"] = once([str(exe)]) if b.returncode == 0 else (b.returncode, "", b.stdout + b.stderr)
            for lane, (code, out, err) in runs.items():
                if code == 0 and out == want:
                    passed += 1
                else:
                    failed += 1
                    print(f"FAIL {cell.name} [{lane}] exit {code}\n--- got\n{out}--- want\n{want}{err[-2000:]}")
    print(f"as_nobody: {passed} passed, {failed} failed")
    sys.exit(1 if failed or not passed else 0)


if __name__ == "__main__":
    main()
