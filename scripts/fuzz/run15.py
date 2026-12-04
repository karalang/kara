#!/usr/bin/env python3
"""Effect sweep for gen15: run15.py [--seeds A-B] [--out DIR]

Each seed's program goes into a fresh temp dir. `karac check --output=json`
must refuse with E0400 exactly the pub fns gen15 expects (and E0404 / E0230
as many times as it expects); any other error code is a finding.
`karac query effects` must infer gen15's computed set for every function,
compared without the default-permitted atoms (allocates, panics) and with
any `(*)` atom read as every effect. Nothing is run: gen15's leaves touch
the file system. Kinds: crash, refused (an unexpected error code),
missed-e0400, extra-e0400, slot-missed / slot-extra (an E0404 or E0230 line), under (an
inferred set misses an atom: soundness), over (it has an extra atom:
false positive). Findings go to DIR/findings.jsonl with the source."""
import argparse, json, os, re, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen15  # noqa: E402

DEFAULT = re.compile(r"^(allocates\(.*\)|panics)$")


def norm(atoms):
    s = {a for a in atoms if not DEFAULT.match(a)}
    if any("(*)" in a or a == gen15.TOP for a in s):
        return {gen15.TOP}
    return s


def sh(cmd, cwd, timeout):
    env = dict(os.environ, KARAC_HASH_SEED="1")
    try:
        r = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, env=env)
        return r.returncode, r.stdout.decode("utf-8", "replace"), r.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return "timeout", "", ""


def one(seed, karac, timeout, stdval=True):
    g = gen15.generate(seed, stdval)
    exp = g["expect"]
    out = []
    with tempfile.TemporaryDirectory(prefix="fz15-") as t:
        (Path(t) / "a.kara").write_text(g["source"])
        # the terminal form: --output=json stops listing after 20 primary errors
        rc, so, se = sh([karac, "check", "a.kara"], t, timeout)
        if rc == "timeout" or (isinstance(rc, int) and rc < 0) or "panicked" in se:
            return g, [{"kind": "crash", "step": "check", "rc": rc, "msg": se[-1500:]}]
        errs = [{"code": m.group(1), "line": int(m.group(2)), "message": m.group(3)}
                for m in re.finditer(r"^error\[(E\d+)\]: a\.kara:(\d+):\d+: (.*)$", so + se, re.M)]
        if isinstance(rc, int) and rc != 0 and not errs:
            return g, [{"kind": "refused", "step": "check", "msg": (so + se)[-1500:]}]
        counts = {}
        e0400 = set()
        for d in errs:
            c = d["code"]
            counts[c] = counts.get(c, 0) + 1
            if c == "E0400":
                m = re.search(r"public function '(\w+)'", d["message"])
                e0400.add(m.group(1) if m else "?")
            elif c not in ("E0404", "E0230"):
                out.append({"kind": "refused", "step": "check", "msg": json.dumps(d)[-800:]})
        want = set(exp["e0400"])
        if want - e0400:
            out.append({"kind": "missed-e0400", "step": "check", "fns": sorted(want - e0400)})
        if e0400 - want:
            out.append({"kind": "extra-e0400", "step": "check", "fns": sorted(e0400 - want),
                        "msg": " | ".join(d["message"] for d in errs if d.get("code") == "E0400")[-800:]})
        # each refused slot by line: E0404 at the call, E0230 at the impl
        lines = g["source"].split("\n")
        def line_of(code, name):
            pat = f"impl {name} for" if code == "E0230" else f"{name}(|| "
            return next(k + 1 for k, l in enumerate(lines) if pat in l and not l.startswith(f"fn {name}("))
        want_lines = {(c, line_of(c, n)) for c, n in exp["bad_slots"]}
        got_lines = {(d["code"], d["line"]) for d in errs if d["code"] in ("E0404", "E0230")}
        for c, ln in sorted(want_lines - got_lines):
            out.append({"kind": "slot-missed", "step": "check", "code": c, "line": ln, "msg": lines[ln - 1][:300]})
        for c, ln in sorted(got_lines - want_lines):
            out.append({"kind": "slot-extra", "step": "check", "code": c, "line": ln,
                        "msg": " | ".join(d["message"] for d in errs if d["line"] == ln)[-600:]})
        rc, so, se = sh([karac, "query", "effects", "a.kara"], t, timeout)
        try:
            q = json.loads(so)
        except ValueError:
            return g, out + [{"kind": "crash", "step": "query", "rc": rc, "msg": (so + se)[-1500:]}]
        got = {f["function"]: norm(e["verb"] + (f"({e['resource']})" if e["resource"] else "") for e in f["inferred_effects"])
               for f in q["functions"]}
        for fn, want_set in exp["sets"].items():
            w = norm(want_set)
            if fn not in got:
                out.append({"kind": "missing-fn", "step": "query", "fn": fn})
                continue
            if w - got[fn]:
                out.append({"kind": "under", "step": "query", "fn": fn, "missing": sorted(w - got[fn]), "got": sorted(got[fn])})
            extra = got[fn] - w
            if fn in exp["declared"]:
                # `query effects` lists a pub fn's declared atoms among its inferred
                # ones (asked of review); judged here on the body's set alone
                extra -= set(exp["declared"][fn])
            if extra:
                out.append({"kind": "over", "step": "query", "fn": fn, "extra": sorted(extra), "want": sorted(w)})
    return g, out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-200")
    ap.add_argument("--karac", default=str(HERE.parents[1] / "target/release/karac"))
    ap.add_argument("--timeout", type=float, default=60)
    ap.add_argument("--no-stdval", action="store_true", help="leave out std function values (B-2026-12-03-49)")
    ap.add_argument("--out", default="/tmp/kara-fuzz15")
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.seeds.split("-"))
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(out / "findings.jsonl", "a") as f:
        for seed in range(lo, hi + 1):
            g, found = one(seed, a.karac, a.timeout, not a.no_stdval)
            tally["seeds"] = tally.get("seeds", 0) + 1
            for x in found:
                x.update(seed=seed)
                tally[x["kind"]] = tally.get(x["kind"], 0) + 1
                f.write(json.dumps(dict(x, source=g["source"], why=g["expect"]["why"])) + "\n"); f.flush()
                print(f"seed {seed}: {x['kind']} {x.get('fn', '')} {x.get('missing', x.get('extra', x.get('fns', '')))} "
                      f"{str(x.get('got', x.get('want', '')))[:120]} {x.get('msg', '')[-200:]}", flush=True)
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
