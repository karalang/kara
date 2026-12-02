#!/usr/bin/env python3
"""The standard library's effects audit (review-thread request, 2026-12-02).

For every library function `karac check` reads, compare its `with` clause
with what its body performs, and each native's clause with the MIR effect
table. Three lists:

  under-declared  a Kāra library body performs an effect its clause does not
                  name: a caller is charged less than the body does (soundness)
  over-declared   a clause names an effect the body never performs: a caller
                  is charged more than it should be
  natives         a `#[compiler_builtin]`'s clause, or what the checker charges
                  for a native it seeds, differs from the MIR table's entry
                  (`src/mir/effects.rs`), which `par` and `query effects` read

It runs `karac check` twice over a program that names every baked module,
with the library's bodies kept and unpruned (`KARAC_CHECK_LIBRARY_BODIES=1
KARAC_CHECK_PRUNE=0`) and `KARAC_EFFECT_AUDIT` dumping a row per function
(`src/cli/effect_audit.rs`): once as written, for the clauses, and once with
`KARAC_EFFECT_AUDIT_STRIP=1`, which drops the clauses of the bodies written
in Kāra so the checker infers what those bodies perform.

The library's bodies stay in for the effect check here; a plain check sets
them aside after type checking. The instrument's limits: a library body's
call the checker cannot resolve (a native it has no seed for) reads as no
effect, so an over-declared row is a lead to read, not a verdict (those read
and found right are in ALLOWED, each with its reason); and
park-versus-hold, what a native does at run time, is measured separately
(a KARAC_THREADS=1 ticker beside the wait).

    python3 scripts/effect-audit.py [--karac target/debug/karac] [--json] [--check]
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile

# Effects every call may have, which no clause names.
QUIET = {"panics", "allocates(Heap)"}

# Rows the instrument gets wrong, each with why: (list, key) -> reason.
# Every entry is a lead someone read and found the clause right.
ALLOWED = {
    ("over_declared", "TaskGroup.with_deadline"):
        "its body's `d.__select_at()` reads the clock (std_time.kara), and the same "
        "call in a program is charged reads(Clock); inside group_deadline.kara the "
        "checker infers nothing for it",
    ("over_declared", "IsolatingGroup.with_deadline"):
        "as TaskGroup.with_deadline",
}

PROBE = """import std.process.{Child, ChildStdin, Command};
import std.net.{TcpListener, TcpStream, TlsListener, TlsStream, WebSocket, UdpSocket};
import std.regex.{Regex};
import std.json.{Json};
import std.sync.{IsolatingGroup};
import std.protobuf.{ProtoReader};
import std.tracing.{LogEvent};
// Names every baked library module, so `karac check` appends them all.
fn main() {
    let read_exact = 1;
    let write_all = 2;
    let recv_timeout = 3;
    let send_timeout = 4;
    let with_deadline = 5;
    let serve_tls = 6;
    let serve_ws = 7;
    let serve_ws_tls = 8;
    let isolating = 9;
    let proto_schema = 10;
    let with_span = 11;
    let a: Option[Command] = None;
    let b: Option[Child] = None;
    let c: Option[TcpStream] = None;
    let d: Option[TcpListener] = None;
    let e: Option[UdpSocket] = None;
    let f: Option[TlsStream] = None;
    let g: Option[TlsListener] = None;
    let h: Option[WebSocket] = None;
    let i: Option[Regex] = None;
    let j: Option[Json] = None;
    let k: Option[OsNetwork] = None;
    let l: Option[IsolatingGroup] = None;
    let m: Option[ProtoReader] = None;
    let n: Option[Identity[i64]] = None;
    let p: Option[LogEvent] = None;
    let q: Option[ChildStdin] = None;
    println(f"{read_exact + write_all + recv_timeout + send_timeout + with_deadline + serve_tls + serve_ws + serve_ws_tls + isolating + proto_schema + with_span}");
}
"""

# The MIR table keys a file by the open file and a child's pipes by the
# pipe; the checker names the class. Compared as the class.
RESOURCE_AS = {"File": "FileSystem"}
# Buffered handles are keyed by what they wrap, which one row cannot say.
SKIP_NATIVE_TYPES = {"BufReader", "BufWriter", "LinesIter"}


def dump(karac, workdir, strip):
    out = os.path.join(workdir, "strip.jsonl" if strip else "decl.jsonl")
    env = dict(os.environ)
    env.update(
        KARAC_CHECK_LIBRARY_BODIES="1",
        KARAC_CHECK_PRUNE="0",
        KARAC_EFFECT_AUDIT=out,
    )
    if strip:
        env["KARAC_EFFECT_AUDIT_STRIP"] = "1"
    else:
        env.pop("KARAC_EFFECT_AUDIT_STRIP", None)
    r = subprocess.run(
        [karac, "check", "probe.kara"], cwd=workdir, env=env, capture_output=True, text=True
    )
    if not os.path.exists(out):
        sys.exit(f"effect-audit: karac wrote no dump (exit {r.returncode}):\n{r.stdout}{r.stderr}")
    rows = {}
    for line in open(out):
        row = json.loads(line)
        rows.setdefault((row["key"], row["line"]), row)
    return rows


def norm(effects):
    out = set()
    for e in effects:
        if e in QUIET:
            continue
        if "(" in e:
            verb, res = e[:-1].split("(", 1)
            e = f"{verb}({RESOURCE_AS.get(res, res)})"
        out.add(e)
    return out


def covers(declared, e):
    if e in declared:
        return True
    if e == "suspends" and "blocks" in declared:  # a declared `blocks` admits `suspends`
        return True
    verb = e.split("(")[0]
    return f"{verb}(*)" in declared


def audit(karac):
    with tempfile.TemporaryDirectory() as workdir:
        with open(os.path.join(workdir, "probe.kara"), "w") as f:
            f.write(PROBE)
        decl = dump(karac, workdir, strip=False)
        body = dump(karac, workdir, strip=True)
    under, over, natives = [], [], []
    for k, row in sorted(decl.items()):
        key, line = k
        if line == 0:
            continue
        if row["builtin"]:
            if row["native"] is None:
                continue
            # What a caller is charged: a `pub fn`'s clause, otherwise what
            # the checker infers, which holds the clause and any seed (a
            # seed stands in for a clause that cannot name its resource,
            # such as `Channel`).
            d = row["declared"]
            clause = norm(d if (row["pub"] and isinstance(d, list)) else row["inferred"])
            table = norm(row["native"])
            if clause != table:
                natives.append({"key": key, "line": line, "source": "clause",
                                "checker": sorted(clause), "mir": sorted(table)})
            continue
        if not isinstance(row["declared"], list):
            continue
        declared = norm(row["declared"])
        performed = norm(body.get(k, {}).get("inferred", []))
        missing = sorted(e for e in performed if not covers(declared, e))
        stale = sorted(e for e in declared if e not in performed)
        entry = {"key": key, "line": line, "declared": sorted(declared), "body": sorted(performed)}
        if missing:
            under.append(dict(entry, missing=missing))
        if stale:
            over.append(dict(entry, stale=stale))
    for (key, line), row in sorted(decl.items()):
        if line != 0 or row["native"] is None or key.split(".")[0] in SKIP_NATIVE_TYPES:
            continue
        d = row["declared"]
        charged = d if (row["pub"] and isinstance(d, list)) else row["inferred"]
        a, b = norm(charged), norm(row["native"])
        if a != b:
            natives.append({"key": key, "line": 0, "source": "seed",
                            "checker": sorted(a), "mir": sorted(b)})
    result = {"under_declared": under, "over_declared": over, "natives": natives}
    allowed = []
    for name, rows in result.items():
        for r in list(rows):
            reason = ALLOWED.get((name, r["key"]))
            if reason:
                rows.remove(r)
                allowed.append(dict(r, list=name, reason=reason))
    result["allowed"] = allowed
    return result


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--karac", default="target/debug/karac")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--check", action="store_true",
                    help="exit 1 when any list but `allowed` has a row (CI)")
    args = ap.parse_args()
    result = audit(os.path.abspath(args.karac))
    findings = sum(len(v) for k, v in result.items() if k != "allowed")
    if args.json:
        print(json.dumps(result, indent=1, ensure_ascii=False))
        sys.exit(1 if args.check and findings else 0)
    for title, rows in result.items():
        if title == "allowed":
            print(f"## allowed ({len(rows)})")
            for r in rows:
                print(f"- {r['key']} ({r['list'].replace('_', '-')}): {r['reason']}")
            print()
            continue
        print(f"## {title.replace('_', '-')} ({len(rows)})")
        for r in rows:
            where = f" (library line {r['line']})" if r["line"] else ""
            if "missing" in r:
                print(f"- {r['key']}{where}: performs {', '.join(r['missing'])}; clause {r['declared']}")
            elif "stale" in r:
                print(f"- {r['key']}{where}: clause names {', '.join(r['stale'])}; body performs {r['body']}")
            else:
                print(f"- {r['key']}{where} [{r['source']}]: checker {r['checker']}, MIR {r['mir']}")
        print()
    if args.check and findings:
        sys.exit(f"effect-audit: {findings} finding(s)")


if __name__ == "__main__":
    main()
