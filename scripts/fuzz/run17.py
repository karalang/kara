#!/usr/bin/env python3
"""FFI sweep for gen17: run17.py [--seeds A-B] [--out DIR]

Each seed's tree goes into a fresh temp dir; shim.c is compiled there with
`cc -shared -fPIC` to libshim.so. `karac check` must refuse a seeded
violation with its code and accept the rest. A checked tree then runs in
four lanes, each compared with gen17's stdout: `karac run --interp`,
`karac run`, `karac build` + the binary, and `karac __mir-llvm-asan
src/main.kara` (ASan and LeakSanitizer; any sanitizer report is a finding).
The built and ASan binaries find libshim.so through LD_LIBRARY_PATH, since
a build adds no rpath (design.md § Linking foreign libraries). Kinds:
cc-fail, crash, false-refusal, missed-refusal, wrong-code, lane-fail,
lane-diff, asan."""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen17  # noqa: E402


def sh(cmd, cwd, timeout, env=None):
    e = dict(os.environ, KARAC_HASH_SEED="1", **(env or {}))
    try:
        r = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, env=e, stdin=subprocess.DEVNULL)
        return r.returncode, r.stdout.decode("utf-8", "replace"), r.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return "timeout", "", ""


def one(seed, karac, timeout):
    g = gen17.generate(seed)
    exp = g["expect"]
    out = []
    with tempfile.TemporaryDirectory(prefix="fz17-") as t:
        for rel, text in g["files"].items():
            p = Path(t) / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text)
        rc, so, se = sh(["cc", "-shared", "-fPIC", "-O1", "-o", "libshim.so", "shim.c"], t, timeout)
        if rc != 0:
            return g, [{"kind": "cc-fail", "msg": se[-1000:]}]
        rc, so, se = sh([karac, "check"], t, timeout)
        msg = (so + se)[-1500:]
        if rc == "timeout" or (isinstance(rc, int) and rc < 0) or "panicked" in se:
            return g, [{"kind": "crash", "step": "check", "msg": msg}]
        if exp["ok"] and rc != 0:
            return g, [{"kind": "false-refusal", "msg": msg}]
        if not exp["ok"]:
            if rc == 0:
                out.append({"kind": "missed-refusal", "want": exp["code"], "msg": msg})
            elif f"error[{exp['code']}]" not in so + se:
                out.append({"kind": "wrong-code", "want": exp["code"], "msg": msg})
            return g, out
        lib = {"LD_LIBRARY_PATH": t}
        for name, cmds in (("interp", [[karac, "run", "--interp"]]), ("jit", [[karac, "run"]]),
                           ("build", [[karac, "build"], ["./dist/native/app"]]),
                           ("asan", [[karac, "__mir-llvm-asan", "src/main.kara"]])):
            got = None
            for c in cmds:
                rc2, so2, se2 = sh(c, t, timeout, lib)
                if "Sanitizer" in se2:
                    out.append({"kind": "asan", "step": name, "msg": se2[-2500:]})
                if rc2 != 0:
                    out.append({"kind": "lane-fail", "step": name, "rc": rc2, "msg": (so2 + se2)[-1500:]})
                    break
                got = so2
            else:
                if got != exp["stdout"]:
                    out.append({"kind": "lane-diff", "step": name, "got": got[-800:], "want": exp["stdout"][-800:]})
    return g, out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-200")
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--timeout", type=float, default=180)
    ap.add_argument("--out", default="/tmp/kara-fuzz17")
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.seeds.split("-"))
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(out / "findings.jsonl", "a") as f:
        for seed in range(lo, hi + 1):
            g, found = one(seed, a.karac, a.timeout)
            k = "ok" if g["expect"]["ok"] else g["expect"]["why"]
            tally[k] = tally.get(k, 0) + 1
            for x in found:
                x.update(seed=seed, expect=g["expect"])
                tally["!" + x["kind"]] = tally.get("!" + x["kind"], 0) + 1
                f.write(json.dumps(dict(x, files=g["files"])) + "\n"); f.flush()
                print(f"seed {seed}: {x['kind']} {x.get('step', '')} {x.get('want', '') if x['kind'] != 'lane-diff' else ''} :: "
                      f"{(x.get('msg') or repr(x.get('got')))[-300:]!r}", flush=True)
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
