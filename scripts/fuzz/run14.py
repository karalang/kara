#!/usr/bin/env python3
"""Package sweep for gen14: run14.py [--seeds A-B] [--out DIR] [--no-lanes]

Each seed's tree goes into its own fresh temp dir. `karac check` runs in
app/; a program gen14 expects to be refused must exit nonzero naming the
expected code, and one it expects to check must exit 0. A checked program
then runs in three lanes (`karac run --interp`, `karac run`, `karac build`
and the built binary), each compared with gen14's computed stdout. A seed
with a `_test.kara` file also runs `karac test`, which must pass (the
cycle-through-a-test exemption). Findings go to DIR/findings.jsonl, one per
seed, with the tree, so a finding replays without the generator."""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen14  # noqa: E402


def sh(cmd, cwd, timeout):
    env = dict(os.environ, KARAC_HASH_SEED="1")
    try:
        r = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, env=env)
        return r.returncode, r.stdout.decode("utf-8", "replace"), r.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return "timeout", "", ""


def one(seed, karac, lanes, timeout):
    g = gen14.generate(seed)
    exp = g["expect"]
    out = []
    with tempfile.TemporaryDirectory(prefix="fz14-") as t:
        for rel, text in g["files"].items():
            p = Path(t) / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text)
        app = str(Path(t) / "app")
        rc, so, se = sh([karac, "check"], app, timeout)
        msg = (so + se)[-1500:]
        if rc == "timeout" or (isinstance(rc, int) and rc < 0) or "panicked" in se:
            out.append({"kind": "crash", "step": "check", "rc": rc, "msg": msg})
        elif exp["ok"] and rc != 0:
            out.append({"kind": "false-refusal", "step": "check", "msg": msg})
        elif not exp["ok"] and rc == 0:
            out.append({"kind": "missed-refusal", "step": "check", "want": exp["code"], "msg": msg})
        elif not exp["ok"] and exp["code"] not in so + se:
            out.append({"kind": "wrong-code", "step": "check", "want": exp["code"], "msg": msg})
        elif not exp["ok"] and [x for x in exp.get("sites", []) if x not in so + se]:
            out.append({"kind": "e0111-sites", "step": "check", "missing": [x for x in exp["sites"] if x not in so + se], "msg": msg})
        if exp.get("warn"):  # the re-exporting package's own check carries it
            rcl, sol, sel = sh([karac, "check"], str(Path(t) / "lib"), timeout)
            # text output names the lint, JSON the code (9445f6eb0e)
            # (a lib its own check refuses, e.g. a seeded E0221 there, stops before the warning)
            if rcl == 0 and exp["warn"] not in sol + sel and "reexport_narrower_than_pub" not in sol + sel:
                out.append({"kind": "missing-warning", "step": "check-lib", "want": exp["warn"], "msg": (sol + sel)[-1500:]})
        if exp["ok"] and rc == 0 and lanes:
            for name, cmds in (("interp", [[karac, "run", "--interp"]]),
                               ("jit", [[karac, "run"]]),
                               ("build", [[karac, "build"], ["./dist/native/app"]])):
                got = None
                for c in cmds:
                    rc2, so2, se2 = sh(c, app, timeout)
                    if rc2 != 0:
                        out.append({"kind": "lane-fail", "step": name, "cmd": c[-1], "rc": rc2, "msg": (so2 + se2)[-1500:]})
                        break
                    got = so2
                else:
                    if got != exp["stdout"]:
                        out.append({"kind": "lane-diff", "step": name, "got": got[-800:], "want": exp["stdout"][-800:]})
            if any(k.endswith("_test.kara") for k in g["files"]):
                rc3, so3, se3 = sh([karac, "test"], app, timeout)
                if rc3 != 0:
                    out.append({"kind": "test-fail", "step": "test", "rc": rc3, "msg": (so3 + se3)[-1500:]})
    return g, out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-200")
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--timeout", type=float, default=120)
    ap.add_argument("--no-lanes", action="store_true")
    ap.add_argument("--out", default="/tmp/kara-fuzz14")
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.seeds.split("-"))
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(out / "findings.jsonl", "a") as f:
        for seed in range(lo, hi + 1):
            g, found = one(seed, a.karac, not a.no_lanes, a.timeout)
            key = "ok" if g["expect"]["ok"] else g["expect"]["code"]
            tally[key] = tally.get(key, 0) + 1
            for x in found:
                x.update(seed=seed, expect=g["expect"])
                tally["!" + x["kind"]] = tally.get("!" + x["kind"], 0) + 1
                f.write(json.dumps(dict(x, files=g["files"])) + "\n"); f.flush()
                print(f"seed {seed}: {x['kind']} {x['step']} {x.get('want', '')} :: {x.get('msg', x.get('got', ''))[-300:]!r}", flush=True)
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
