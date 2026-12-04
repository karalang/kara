#!/usr/bin/env python3
"""Twentieth generator: HTTP over loopback (docs/library/io.md § HTTP server,
§ HTTP client). gen20.server_case(seed) and gen20.client_case(seed) return
plain data; run20.py drives them. conformance/http_server_fuzz.py already
compares the server's request parsing with h11 byte by byte; this one
drives whole conversations end to end.

server_case: one keep-alive connection to a Kāra echo server (SERVER),
written by Python as raw bytes or through http.client. Each request has a
method, a target whose query mixes percent-encoding, `+` and raw bytes,
headers in random case (one of them repeated), and a body that is absent,
Content-Length, chunked (with extensions and a trailer) or sent after a
`100 Continue`. The connection may end with `Connection: close`, a
malformed request line (400), an oversized request line (414) or head
(431), or a Content-Length over 16 MiB (413). The expected echo of each
request is computed here: the query as urllib.parse.parse_qsl reads it
(application/x-www-form-urlencoded, which is what `Request.query` does),
the headers as sent, the body's bytes.

client_case: a Kāra program that makes a list of requests to a Python
raw-socket server whose replies are scripted per path: Content-Length,
chunked with trailers, read-to-close, cut short (Err), an interim 100, a
204 with a stray Content-Length, a status outside 2xx (Err keeping status
and body), repeated and folded headers, and redirects 301/302/303/307/308.
The program prints what each answer looks like; the expected text and what
the server must have received are computed here."""
import random
from urllib.parse import quote, parse_qsl

SERVER = r'''import std.process.{exit};
import std.encoding.{hex_encode};
import std.net.{Request, Server};

struct Response { status: i64, body: String, headers: Vec[(String, String)] }

fn hx(s: Str) -> String {
    hex_encode(s.bytes())
}

fn handle(req: Request) -> Response {
    if req.path() == "/__quit" {
        exit(0);
    }
    let mut out = f"M {hx(req.method())}\nU {hx(req.url())}\nP {hx(req.path())}\n";
    for (k, v) in req.query() {
        out = f"{out}Q {hx(k)} {hx(v)}\n";
    }
    for (k, v) in req.headers() {
        out = f"{out}H {hx(k.to_lowercase())} {hx(v)}\n";
    }
    match req.header("x-probe") {
        Some(v) => { out = f"{out}X {hx(v)}\n"; },
        None => { out = f"{out}X -\n"; },
    }
    out = f"{out}B {hex_encode(req.bytes().as_slice())}\n";
    let mut hs: Vec[(String, String)] = Vec.new();
    hs.push(("X-Rep".to_string(), "a".to_string()));
    hs.push(("x-rep".to_string(), "b".to_string()));
    Response { status: 200, body: out, headers: hs }
}

fn main() {
    let _ = Server.serve("127.0.0.1:0", |req| handle(req));
}
'''

METHODS = ["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"]
NAMES = ["X-Probe", "Accept", "X-Custom-Thing", "User-Agent", "X-A"]


def rcase(r, s):
    return "".join(c.upper() if r.random() < 0.5 else c.lower() for c in s)


def query_text(r):
    parts = []
    for _ in range(r.randint(0, 4)):
        k = r.choice(["a", "key", "é", "x y", "", "q+r", "k=1", "%zz"])
        v = r.choice(["1", "", "a b", "é", "50%", "+", "&", "=", "%41", "~-._"])
        enc = r.choice(["pct", "plus", "raw"])
        def e(s):
            if enc == "pct":
                return quote(s, safe="")
            if enc == "plus":
                return quote(s, safe="").replace("%20", "+")
            return "".join(c if c.isascii() and c not in " &=#" and c.isprintable() else quote(c, safe="") for c in s)
        parts.append(f"{e(k)}={e(v)}" if r.random() < 0.85 else e(k))
    if r.random() < 0.2:
        parts.append("")
    return "&".join(parts)


def hx(b):
    return b.hex()


def echo(method, target, headers, body):
    """The echo SERVER answers, as text."""
    path, _, q = target.partition("?")
    out = f"M {hx(method.encode())}\nU {hx(target.encode())}\nP {hx(path.encode())}\n"
    for k, v in parse_qsl(q, keep_blank_values=True, errors="replace"):
        out += f"Q {hx(k.encode())} {hx(v.encode())}\n"
    probe = None
    for k, v in headers:
        out += f"H {hx(k.lower().encode())} {hx(v.encode())}\n"
        if k.lower() == "x-probe" and probe is None:
            probe = v
    out += f"X {hx(probe.encode())}\n" if probe is not None else "X -\n"
    out += f"B {hx(body)}\n"
    return out


def server_case(seed):
    r = random.Random(seed)
    client = "httpclient" if r.random() < 0.25 else "raw"
    reqs = []
    for i in range(r.randint(1, 5)):
        method = r.choice(METHODS)
        seg = r.choice(["a", "items", "x%20y", "caf%C3%A9", "a/b/c", "~u"])
        q = query_text(r)
        target = f"/{seg}" + (f"?{q}" if q or r.random() < 0.3 else "")
        headers = [("Host", "127.0.0.1")] if client == "raw" else []
        for n in r.sample(NAMES, r.randint(0, 3)):
            headers.append((rcase(r, n), r.choice(["v1", "text/plain", "a, b", "x" * r.randint(1, 40)])))
        if r.random() < 0.4:
            headers += [("X-Multi", "one"), ("x-multi", "two")]
        body = b""
        framing = "none"
        if method in ("POST", "PUT", "PATCH") or r.random() < 0.15:
            body = bytes(r.randint(0, 255) for _ in range(r.choice([0, 1, 5, 100, 3000])))
            framing = r.choice(["cl", "cl", "chunked", "continue"]) if client == "raw" else "cl"
            if framing == "continue" and not body:  # io.md: 100 only when a body is still to come
                framing = "cl"
        reqs.append({"method": method, "target": target, "headers": headers, "body": body, "framing": framing,
                     "chunks": sorted(r.sample(range(1, max(2, len(body))), min(len(body) - 1, r.randint(0, 3)))) if len(body) > 1 else [],
                     "ext": r.random() < 0.3, "trailer": r.random() < 0.3})
    end = r.choice(["keep", "keep", "close", "bad", "uri", "head", "big"]) if client == "raw" else "keep"
    return {"client": client, "reqs": reqs, "end": end}


def raw_request(q):
    """The bytes of request q, the head and the body apart (for 100-continue)."""
    hs = list(q["headers"])
    body = q["body"]
    if q["framing"] in ("cl", "continue"):
        hs.append(("Content-Length", str(len(body))))
    if q["framing"] == "continue":
        hs.append(("Expect", "100-continue"))
    if q["framing"] == "chunked":
        hs.append(("Transfer-Encoding", "chunked"))
        cuts = [0] + q["chunks"] + [len(body)]
        out = b""
        for a, b in zip(cuts, cuts[1:]):
            if b > a:
                out += f"{b - a:x}".encode() + (b";ext=1" if q["ext"] else b"") + b"\r\n" + body[a:b] + b"\r\n"
        out += b"0\r\n" + (b"X-Trail: t\r\n" if q["trailer"] else b"") + b"\r\n"
        body_bytes = out
    else:
        body_bytes = body
    head = f"{q['method']} {q['target']} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in hs) + "\r\n"
    return head.encode(), body_bytes, hs


# --- the client side ----------------------------------------------------

CLIENT_KINDS = ["cl", "chunked", "toclose", "cut", "interim", "nobody", "status", "repeat", "fold", "redirect", "head"]


def client_case(seed):
    r = random.Random(seed)
    calls = []
    for i in range(r.randint(1, 5)):
        kind = r.choice(CLIENT_KINDS)
        body = "".join(r.choice("abcdé xyz") for _ in range(r.randint(0, 50)))
        c = {"i": i, "kind": kind, "path": f"/r{i}", "body": body}
        if kind == "status":
            c["status"] = r.choice([400, 404, 409, 500, 503])
        if kind == "redirect":
            c["status"] = r.choice([301, 302, 303, 307, 308])
        c["method"] = r.choice(["GET", "POST", "PUT"]) if kind != "head" else "HEAD"
        c["send"] = "".join(r.choice("pqr st") for _ in range(r.randint(0, 20))) if c["method"] != "GET" and c["method"] != "HEAD" else ""
        c["hdr"] = rcase(r, "X-Req")
        calls.append(c)
    return {"calls": calls}


def client_program(case, port):
    lines = ["import std.net.{Client, HttpError, Response};", "", "fn main() {", "    let c = Client.new();"]
    for c in case["calls"]:
        url = f"http://127.0.0.1:{port}{c['path']}"
        b = f'.body("{c["send"]}".to_string())' if c["send"] else ""
        lines.append(f'    match c.request("{c["method"]}".to_string(), "{url}".to_string()).header("{c["hdr"]}".to_string(), "v{c["i"]}".to_string()){b}.send() {{')
        lines.append(f'        Ok(r) => {{ let h = r.header("x-one").unwrap_or("-".to_string()); println(f"{c["i"]} ok {{r.status()}} [{{r.body()}}] {{h}}"); '
                     f'for (k, v) in r.headers() {{ if k.to_lowercase() == "x-rep" {{ println(f"{c["i"]} rep [{{v}}]"); }} }} }},')
        lines.append(f'        Err(e) => {{ match e.status() {{ Some(s) => {{ let b = e.body().unwrap_or("-".to_string()); println(f"{c["i"]} err {{s}} [{{b}}]"); }}, None => println("{c["i"]} err none") }} }},')
        lines.append("    }")
    lines.append("}")
    return "\n".join(lines) + "\n"


def reply(c, method, body_in):
    """The scripted reply to call c (whose request arrived with method and
    body_in) as raw bytes, and whether to close after it. Redirect targets
    are /r<i>/final."""
    k, body = c["kind"], c["body"].encode()
    if k == "redirect" and not c.get("_final"):
        return f"HTTP/1.1 {c['status']} Moved\r\nLocation: {c['path']}/final\r\nContent-Length: 0\r\n\r\n".encode(), False
    if k == "redirect":
        out = f"{method} {len(body_in)}".encode()
        return b"HTTP/1.1 200 OK\r\nContent-Length: " + str(len(out)).encode() + b"\r\n\r\n" + out, False
    if k == "cl" or k == "head":
        return b"HTTP/1.1 200 OK\r\nX-One: 1\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + (body if method != "HEAD" else b""), False
    if k == "chunked":
        mid = len(body) // 2
        ch = b"".join(f"{len(p):x}\r\n".encode() + p + b"\r\n" for p in (body[:mid], body[mid:]) if p)
        return b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n" + ch + b"0\r\nX-T: 1\r\n\r\n", False
    if k == "toclose":
        return b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n" + body, True
    if k == "cut":
        return b"HTTP/1.1 200 OK\r\nContent-Length: " + str(len(body) + 10).encode() + b"\r\n\r\n" + body, True
    if k == "interim":
        return b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body, False
    if k == "nobody":
        return b"HTTP/1.1 204 No Content\r\nContent-Length: 5\r\n\r\n", False
    if k == "status":
        return f"HTTP/1.1 {c['status']} X\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body, False
    if k == "repeat":
        return b"HTTP/1.1 200 OK\r\nX-Rep: a\r\nX-Rep: b\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body, False
    if k == "fold":
        return b"HTTP/1.1 200 OK\r\nX-One: a\r\n b\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body, False
    raise ValueError(k)


def client_expected(case):
    out = []
    for c in case["calls"]:
        i, k, body = c["i"], c["kind"], c["body"]
        if k == "redirect":
            st = c["status"]
            m = c["method"] if st in (307, 308) else "GET"
            n = len(c["send"].encode()) if st in (307, 308) else 0
            out.append(f"{i} ok 200 [{m} {n}] -")
        elif k in ("cl", "head"):
            out.append(f"{i} ok 200 [{body if c['method'] != 'HEAD' else ''}] 1")
        elif k in ("chunked", "toclose", "interim"):
            out.append(f"{i} ok 200 [{body}] -")
        elif k == "cut":
            out.append(f"{i} err none")
        elif k == "nobody":
            out.append(f"{i} ok 204 [] -")
        elif k == "status":
            out.append(f"{i} err {c['status']} [{body}]")
        elif k == "repeat":
            out += [f"{i} ok 200 [{body}] -", f"{i} rep [a]", f"{i} rep [b]"]
        elif k == "fold":
            out.append(f"{i} ok 200 [{body}] a b")
    return "".join(l + "\n" for l in out)
