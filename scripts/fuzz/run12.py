#!/usr/bin/env python3
"""Front-end robustness harness for gen12: run12.py <from> <to> [--out DIR]

Per seed, the mutant goes through `karac check --output=json`, `karac fix`
(then check again, then fix again), `karac fmt` (then fmt again, then check
the formatted text) and kara-lsp's outline (`textDocument/documentSymbol`)
and `textDocument/formatting`. Each step runs in the seed's own temp dir
with a timeout. Finding kinds:
  crash     - a panic (`panicked at`, exit 101) or a signal exit, any tool
  timeout   - any step over --timeout seconds (10 by default)
  span      - a JSON diagnostic whose line/column lies outside the file, or
              whose replacement's byte range is outside it or not on a char
              boundary, or whose hint `old` text is not that line
  fix       - `karac fix` turned a checking program into a refused one, or a
              second `karac fix` changed the file again
  fmt       - fmt is not idempotent, or fmt turned a checking program into a
              refused one (the check verdict and error codes must survive)
  fmt-literal - fmt changed a literal's spelling (design.md § karac fmt,
              "Literals keep their spelling"; B-2026-12-03-80)
  lsp       - the LSP formatting differs from `karac fmt`, or a non-null
              result where fmt refused, or the server died
Not a finding: fmt rewriting other tokens. Parens, trailing commas, block
layout and the documented impl and import order are fmt's to normalize, and
an f-string's holes are code; literal spellings are not."""
import argparse, json, os, subprocess, sys, tempfile, time
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen12  # noqa: E402

ROOT = HERE.parents[1]


def run(cmd, cwd, timeout, inp=None):
    t0 = time.monotonic()
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, input=inp,
                           env=dict(os.environ, RUST_BACKTRACE="0"))
        return {"exit": p.returncode, "out": p.stdout, "err": p.stderr.decode("utf-8", "replace"), "secs": time.monotonic() - t0}
    except subprocess.TimeoutExpired:
        return {"exit": "timeout", "out": b"", "err": "", "secs": timeout}


def crashed(r):
    if r["exit"] == "timeout":
        return "timeout"
    if "panicked at" in r["err"] or r["exit"] == 101 or (isinstance(r["exit"], int) and r["exit"] < 0):
        return "crash"
    return None


def span_errors(src_bytes, diags):
    text = src_bytes.decode("utf-8", "replace")
    lines = text.split("\n")
    bad = []
    for d in diags:
        ln, col = d.get("line"), d.get("column")
        if isinstance(ln, int) and isinstance(col, int) and (ln, col) != (0, 0):
            if not (1 <= ln <= len(lines)) or not (1 <= col <= len(lines[ln - 1].rstrip("\r")) + 2):
                bad.append(f"{d.get('code')} at {ln}:{col} outside the file ({len(lines)} lines)")
        rep = d.get("replacement")
        if rep:
            o, n = rep.get("offset", 0), rep.get("length", 0)
            if o < 0 or n < 0 or o + n > len(src_bytes):
                bad.append(f"{d.get('code')} replacement {o}+{n} outside {len(src_bytes)} bytes")
            else:
                for b in (o, o + n):
                    if b < len(src_bytes) and (src_bytes[b] & 0xC0) == 0x80:
                        bad.append(f"{d.get('code')} replacement {o}+{n} splits a character at byte {b}")
        for h in d.get("hints", []) or []:
            df = h.get("diff") or {}
            hl, old = df.get("line"), df.get("old")
            if isinstance(hl, int) and old is not None and 1 <= hl <= len(lines):
                span = [x.rstrip("\r") for x in lines[hl - 1:hl - 1 + old.count("\n") + 1]]  # a hint's `old` may cover several lines
                if "\n".join(span) != "\n".join(x.rstrip("\r") for x in old.split("\n")):
                    bad.append(f"{d.get('code')} hint at line {hl}: old {old[:60]!r} is not the text there {chr(10).join(span)[:60]!r}")
    return bad


def fstring_text(t):
    """The literal text of an f-string, outside its `{..}` holes (a hole is code, which fmt may lay out)."""
    out, depth, i = [], 0, 2
    while i < len(t) - 1:
        c = t[i]
        if depth == 0:
            if c == "\\":
                j = t.find("}", i) + 1 if t[i + 1:i + 3] == "u{" else i + 2  # `\u{..}` is one escape
                out.append(t[i:j]); i = j; continue
            if c == "{":
                if t[i + 1:i + 2] == "{":
                    out.append("{{"); i += 2; continue
                depth = 1; out.append("{}")
            else:
                out.append(c)
        elif c == '"':  # a string inside a hole: skip it whole
            j = i + 1
            while j < len(t) and t[j] != '"':
                j += 2 if t[j] == "\\" else 1
            i = j
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
        i += 1
    return "".join(out)


def literals(src):
    """Every literal token's spelling, as a multiset: design.md § karac fmt, "Literals keep their spelling"
    (7dc78dbb2). Only a radix prefix's case may change."""
    from collections import Counter
    from klex import lex
    c = Counter()
    for _, _, t in lex(src):
        if t[:1].isdigit():
            c[t[:2].lower() + t[2:] if t[:2].lower() in ("0x", "0b", "0o") else t] += 1
        elif t[:1] in "\"'" or t[:2] == 'r"':
            c[t] += 1
        elif t[:2] == 'f"':
            c["f:" + fstring_text(t)] += 1
    return c


def check(K, d, name, timeout):
    r = run([K, "check", "--output=json", name], d, timeout)
    diags = []
    if r["exit"] in (0, 1):
        try:
            diags = json.loads(r["out"].decode("utf-8", "replace") or "{}").get("diagnostics", [])
        except json.JSONDecodeError:
            pass
    codes = sorted({x.get("code") for x in diags if x.get("severity") == "error"})
    return r, diags, codes


class Lsp:
    """One kara-lsp per seed: initialize, open, outline, format, shut down."""

    def __init__(self, exe, timeout):
        self.timeout = timeout
        self.errf = tempfile.TemporaryFile()
        self.p = subprocess.Popen([exe], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.errf, bufsize=0)
        self.id = 0
        self.buf = b""

    def send(self, method, params, notify=False):
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.id += 1; msg["id"] = self.id
        b = json.dumps(msg).encode()
        self.p.stdin.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); self.p.stdin.flush()
        return None if notify else self.id

    def recv(self, want):
        import select
        deadline = time.monotonic() + self.timeout
        fd = self.p.stdout.fileno()
        while True:
            while b"\r\n\r\n" not in self.buf or len(self.buf) < self._need():
                left = deadline - time.monotonic()
                if left <= 0:
                    raise TimeoutError
                r, _, _ = select.select([fd], [], [], left)
                if not r:
                    raise TimeoutError
                c = os.read(fd, 65536)
                if not c:
                    raise EOFError
                self.buf += c
            h, rest = self.buf.split(b"\r\n\r\n", 1)
            n = self._len(h)
            body, self.buf = json.loads(rest[:n]), rest[n:]
            if body.get("id") == want and "method" not in body:
                return body

    @staticmethod
    def _len(h):
        return int([l for l in h.decode().split("\r\n") if l.lower().startswith("content-length")][0].split(":")[1])

    def _need(self):
        h, _ = self.buf.split(b"\r\n\r\n", 1)
        return len(h) + 4 + self._len(h)

    def close(self):
        try:
            self.send("shutdown", None); self.send("exit", None, True)
            self.p.wait(timeout=3)
        except Exception:
            self.p.kill()
        self.errf.seek(0)
        return self.errf.read().decode("utf-8", "replace")


def lsp_probe(exe, text, timeout):
    """Returns (finding or None, formatted text or None)."""
    l = Lsp(exe, timeout)
    uri = "file:///tmp/m.kara"
    try:
        l.recv(l.send("initialize", {"processId": None, "rootUri": None, "capabilities": {}}))
        l.send("initialized", {}, True)
        l.send("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "kara", "version": 1, "text": text}}, True)
        sym = l.recv(l.send("textDocument/documentSymbol", {"textDocument": {"uri": uri}}))
        fm = l.recv(l.send("textDocument/formatting", {"textDocument": {"uri": uri}, "options": {"tabSize": 4, "insertSpaces": True}}))
    except TimeoutError:
        l.p.kill(); return {"kind": "timeout", "tool": "lsp"}, None
    except (EOFError, BrokenPipeError, ValueError, IndexError) as e:
        err = l.close()
        return {"kind": "lsp", "what": f"server died: {type(e).__name__}", "stderr": err[-1500:]}, None
    err = l.close()
    if "panicked at" in err:
        return {"kind": "crash", "tool": "lsp", "stderr": err[-1500:]}, None
    for resp in (sym, fm):
        if "error" in resp:
            return {"kind": "lsp", "what": f"error response {resp['error']}"}, None
    edits = fm.get("result")
    if edits is None:
        return None, None
    if not edits:
        return None, text
    return None, edits[0]["newText"] if len(edits) == 1 else ("<%d edits>" % len(edits))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("lo", type=int)
    ap.add_argument("hi", type=int)
    ap.add_argument("--karac", default=str(ROOT / "target/release/karac"))
    ap.add_argument("--lsp", default=str(ROOT / "target/release-lsp/kara-lsp"), help="the shipped build (`--profile release-lsp`, panic=unwind)")
    ap.add_argument("--lsp-only", action="store_true", help="only the LSP lane (formatting is then not compared with karac fmt)")
    ap.add_argument("--out", default="/tmp/kara-fuzz12")
    ap.add_argument("--timeout", type=float, default=10)
    a = ap.parse_args()
    K = a.karac
    out = Path(a.out); out.mkdir(parents=True, exist_ok=True)
    fl = (out / "findings.jsonl").open("a")
    stats = Counter()
    files = gen12.pool()
    for seed in range(a.lo, a.hi + 1):
        origin, src = gen12.build(seed, files)
        b = src.encode("utf-8")
        finds = []
        with tempfile.TemporaryDirectory(prefix="fz12-") as t:
            d = Path(t)
            (d / "m.kara").write_bytes(b)
            ok = False
            if a.lsp_only:
                f, _ = lsp_probe(a.lsp, src, a.timeout)
                finds += [f] if f else []
                r = None
            else:
                r, diags, codes = check(K, d, "m.kara", a.timeout)
                ok = r["exit"] == 0
        if r is not None:
          with tempfile.TemporaryDirectory(prefix="fz12-") as t:
            d = Path(t)
            (d / "m.kara").write_bytes(b)
            if crashed(r):
                finds.append({"kind": crashed(r), "tool": "check", "stderr": r["err"][-1500:]})
            elif r["exit"] not in (0, 1):
                finds.append({"kind": "crash", "tool": "check", "exit": r["exit"], "stderr": r["err"][-1500:]})
            for s in span_errors(b, diags):
                finds.append({"kind": "span", "what": s})
            # fix, check, fix again
            (d / "f.kara").write_bytes(b)
            r1 = run([K, "fix", "f.kara"], d, a.timeout)
            if crashed(r1):
                finds.append({"kind": crashed(r1), "tool": "fix", "stderr": r1["err"][-1500:]})
            else:
                fixed = (d / "f.kara").read_bytes()
                rc, dc, cc = check(K, d, "f.kara", a.timeout)
                if crashed(rc):
                    finds.append({"kind": crashed(rc), "tool": "check-after-fix", "stderr": rc["err"][-1500:]})
                elif ok and rc["exit"] != 0:
                    finds.append({"kind": "fix", "what": "fix refused a checking program", "codes": cc})
                for s in span_errors(fixed, dc):
                    finds.append({"kind": "span", "what": "after fix: " + s})
                r2 = run([K, "fix", "f.kara"], d, a.timeout)
                if crashed(r2):
                    finds.append({"kind": crashed(r2), "tool": "fix2", "stderr": r2["err"][-1500:]})
                elif (d / "f.kara").read_bytes() != fixed and fixed != b:
                    finds.append({"kind": "fix", "what": "second fix changed the file again"})
            # fmt, fmt again, check the formatted text
            rf = run([K, "fmt", "m.kara"], d, a.timeout)
            fmt_text = None
            if crashed(rf):
                finds.append({"kind": crashed(rf), "tool": "fmt", "stderr": rf["err"][-1500:]})
            elif rf["exit"] == 0:
                fmt_text = rf["out"]
                (d / "g.kara").write_bytes(fmt_text)
                rg = run([K, "fmt", "g.kara"], d, a.timeout)
                if crashed(rg):
                    finds.append({"kind": crashed(rg), "tool": "fmt2", "stderr": rg["err"][-1500:]})
                elif rg["exit"] != 0 or rg["out"] != fmt_text:
                    finds.append({"kind": "fmt", "what": "not idempotent" if rg["exit"] == 0 else "fmt refuses its own output", "stderr": rg["err"][-600:]})
                lost = literals(src) - literals(fmt_text.decode("utf-8", "replace"))
                if lost:
                    finds.append({"kind": "fmt-literal", "what": "fmt changed a literal's spelling (B-2026-12-03-80)", "lost": sorted(lost)[:6]})
                rgc, _, gcodes = check(K, d, "g.kara", a.timeout)
                if crashed(rgc):
                    finds.append({"kind": crashed(rgc), "tool": "check-after-fmt", "stderr": rgc["err"][-1500:]})
                elif ok and rgc["exit"] != 0:
                    finds.append({"kind": "fmt", "what": "fmt turned a checking program into a refused one", "codes": gcodes})
            # LSP
            if Path(a.lsp).exists():
                f, ltext = lsp_probe(a.lsp, src, a.timeout)
                if f:
                    finds.append(f)
                elif ltext is not None and fmt_text is None:
                    finds.append({"kind": "lsp", "what": "LSP formats a file karac fmt refuses"})
                elif ltext is not None and ltext.encode() != fmt_text:
                    finds.append({"kind": "lsp", "what": "LSP formatting differs from karac fmt"})
            if finds:
                (out / f"m{seed}.kara").write_bytes(b)
        for f in finds:
            f["seed"] = seed; f["origin"] = origin
            fl.write(json.dumps(f, ensure_ascii=False) + "\n"); fl.flush()
            stats[f["kind"]] += 1
        stats["seeds"] += 1
        stats["checked-ok" if ok else "refused"] += 1
        if not finds:
            stats["clean"] += 1
        print(f"seed {seed}: {','.join(sorted({f['kind'] for f in finds})) or 'clean'}", flush=True)
    print("SUMMARY " + " ".join(f"{k}={v}" for k, v in sorted(stats.items())), flush=True)


if __name__ == "__main__":
    main()
