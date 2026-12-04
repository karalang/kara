#!/usr/bin/env python3
"""HTTP over loopback for gen20: run20.py [--seeds A-B] [--lanes interp,build,asan] [--side server,client]

Server side: gen20.SERVER runs once per lane (`karac run --interp`, a built
binary, `karac __mir-llvm-asan`) on port 0 (KARAC_ANNOUNCE_PORT), and each
seed's connection is driven from Python (raw socket or http.client). Every
response must be 200 with the echo gen20 computes, `x-rep` twice in order,
the default `content-type`, and a HEAD answer without body but with the
echo's `content-length`; the ending must get its documented status (400,
414, 431, 413) or `connection: close`, then the connection must close; and
after each seed a fresh GET must still be answered. The ASan server is ended
through /__quit, so a leak or bad access is reported.

Client side: each seed's Kāra client (gen20.client_program) runs in each
lane (`karac run --interp`, `karac run`, a build, `__mir-llvm-asan`) against
a Python server scripted by gen20.reply, and must print gen20's expected
text; the server checks what it received (method, path, the request's
header, the body, exactly one Host).

Kinds: server-dead, server-response, server-ending, client-diff,
client-received, client-fail, asan."""
import argparse, http.client, json, os, re, socket, subprocess, sys, tempfile, threading, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import gen20  # noqa: E402

KARAC = str(HERE.parents[1] / "target/release/karac")
ENV = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()}
ENV.update(KARAC_HASH_SEED="1", no_proxy="*")  # io.md: the client honors http_proxy; loopback goes direct


# --- reading responses ------------------------------------------------------

class Reader:
    def __init__(self, sock):
        self.s, self.buf = sock, b""

    def fill(self):
        d = self.s.recv(65536)
        if not d:
            raise EOFError
        self.buf += d

    def head(self):
        while b"\r\n\r\n" not in self.buf:
            self.fill()
        h, _, self.buf = self.buf.partition(b"\r\n\r\n")
        lines = h.split(b"\r\n")
        st = int(lines[0].split()[1])
        hs = [tuple(x.strip() for x in l.decode("latin-1").split(":", 1)) for l in lines[1:]]
        return st, hs

    def body(self, n):
        while len(self.buf) < n:
            self.fill()
        b, self.buf = self.buf[:n], self.buf[n:]
        return b

    def closed(self, wait=3.0):
        self.s.settimeout(wait)
        try:
            while True:
                d = self.s.recv(65536)
                if not d:
                    return True
                self.buf += d
        except (socket.timeout, ConnectionResetError):
            return False if not isinstance(sys.exc_info()[1], ConnectionResetError) else True


def hget(hs, name):
    return [v for k, v in hs if k.lower() == name]


# --- server side ------------------------------------------------------------

class KServer:
    def __init__(self, lane, d):
        self.lane, self.d = lane, Path(d)
        (self.d / "server.kara").write_text(gen20.SERVER)
        if lane == "build":
            b = subprocess.run([KARAC, "build", "-o", str(self.d / "server"), "server.kara"], cwd=d, capture_output=True, text=True, env=ENV)
            if b.returncode != 0:
                sys.exit(f"build failed: {b.stdout}{b.stderr}")
            self.cmd = [str(self.d / "server")]
        elif lane == "interp":
            self.cmd = [KARAC, "run", "--interp", "server.kara"]
        else:
            self.cmd = [KARAC, "__mir-llvm-asan", "server.kara"]
        self.start()

    def start(self):
        self.errf = self.d / f"stderr-{time.time_ns()}"
        self.err = open(self.errf, "w+")
        self.proc = subprocess.Popen(self.cmd, cwd=self.d, env=dict(ENV, KARAC_ANNOUNCE_PORT="1"),
                                     stdout=subprocess.DEVNULL, stderr=self.err)
        t0 = time.time()
        while time.time() - t0 < 300:
            m = re.search(r"BOUND_PORT=(\d+)", self.errf.read_text())
            if m:
                self.port = int(m.group(1))
                return
            if self.proc.poll() is not None:
                break
            time.sleep(0.1)
        sys.exit(f"{self.lane} server did not start: {self.errf.read_text()[-2000:]}")

    def alive(self):
        try:
            s = socket.create_connection(("127.0.0.1", self.port), timeout=10)
            s.sendall(b"GET /alive HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            st, hs = Reader(s).head()
            s.close()
            return st == 200
        except (OSError, EOFError, ValueError, IndexError):
            return False

    def stop(self):
        try:
            s = socket.create_connection(("127.0.0.1", self.port), timeout=10)
            s.sendall(b"GET /__quit HTTP/1.1\r\nHost: x\r\n\r\n")
            s.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=60)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        return self.errf.read_text()


def check_response(q, st, hs, body, finds, label):
    exp = gen20.echo(q["method"], q["target"], q["headers"] + extra_headers(q), q["body"])
    problems = []
    if st != 200:
        problems.append(f"status {st}")
    if hget(hs, "x-rep") != ["a", "b"]:
        problems.append(f"x-rep {hget(hs, 'x-rep')}")
    if hget(hs, "content-type") != ["text/plain; charset=utf-8"]:
        problems.append(f"content-type {hget(hs, 'content-type')}")
    if q["method"] == "HEAD":
        if body or hget(hs, "content-length") != [str(len(exp.encode()))]:
            problems.append(f"HEAD body {len(body)} content-length {hget(hs, 'content-length')} want {len(exp.encode())}")
    elif body.decode("utf-8", "replace") != exp:
        problems.append("echo differs")
    if problems:
        finds.append({"kind": "server-response", "at": label, "problems": problems, "got": body.decode("utf-8", "replace")[-1500:],
                      "want": exp[-1500:], "request": {k: (v.hex() if isinstance(v, bytes) else v) for k, v in q.items()}})


def extra_headers(q):
    """Headers gen20.raw_request adds for framing, as the server sees them."""
    return gen20.raw_request(q)[2][len(q["headers"]):]


def drive_raw(case, port, finds):
    s = socket.create_connection(("127.0.0.1", port), timeout=20)
    rd = Reader(s)
    reqs = case["reqs"]
    end = case["end"]
    for n, q in enumerate(reqs):
        if end == "close" and n == len(reqs) - 1:
            q = dict(q, headers=q["headers"] + [("Connection", "close")])
        head, body, _ = gen20.raw_request(q)
        s.sendall(head)
        if q["framing"] == "continue":
            st, hs = rd.head()
            if st != 100:
                finds.append({"kind": "server-response", "at": n, "problems": [f"wanted 100 Continue, got {st}"]})
                return
        s.sendall(body)
        st, hs = rd.head()
        b = rd.body(int((hget(hs, "content-length") or ["0"])[0]) if q["method"] != "HEAD" else 0)
        check_response(q, st, hs, b, finds, n)
        if end == "close" and n == len(reqs) - 1:
            if "close" not in ",".join(hget(hs, "connection")).lower() or not rd.closed():
                finds.append({"kind": "server-ending", "end": end, "problems": ["no connection: close, or still open"]})
    want = {"bad": 400, "uri": 414, "head": 431, "big": 413}.get(end)
    if want:
        if end == "bad":
            s.sendall(b"GARBAGE / HTTP/1.1 x\r\nHost: h\r\n\r\n")
        elif end == "uri":
            s.sendall(b"GET /" + b"a" * (65 * 1024) + b" HTTP/1.1\r\nHost: h\r\n\r\n")
        elif end == "head":
            s.sendall(b"GET / HTTP/1.1\r\nHost: h\r\n" + b"".join(b"X-F%d: " % i + b"v" * 1000 + b"\r\n" for i in range(70)) + b"\r\n")
        else:
            s.sendall(b"POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 17000000\r\n\r\n")
        try:
            st, hs = rd.head()
            b = rd.body(int((hget(hs, "content-length") or ["0"])[0]))
            closed = rd.closed()
        except (EOFError, ConnectionResetError, BrokenPipeError):
            st, closed, b = None, True, b""
        if st != want or not closed or b:
            finds.append({"kind": "server-ending", "end": end, "problems": [f"status {st} want {want}, closed {closed}, body {len(b)}"]})
    s.close()


def drive_httpclient(case, port, finds):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
    for n, q in enumerate(case["reqs"]):
        conn.putrequest(q["method"], q["target"], skip_host=True, skip_accept_encoding=True)
        hs = [("Host", "127.0.0.1")] + q["headers"]
        if q["body"] or q["framing"] == "cl":
            hs.append(("Content-Length", str(len(q["body"]))))
        for k, v in hs:
            conn.putheader(k, v)
        conn.endheaders(q["body"] or None)
        r = conn.getresponse()
        b = r.read()
        qq = dict(q, headers=hs, framing="none")
        check_response(qq, r.status, r.getheaders(), b, finds, n)
    conn.close()


def server_side(lanes, lo, hi, out):
    tally = {}
    for lane in lanes:
        with tempfile.TemporaryDirectory(prefix="fz20s-") as d:
            srv = KServer(lane, d)
            for seed in range(lo, hi + 1):
                case = gen20.server_case(seed)
                finds = []
                try:
                    (drive_raw if case["client"] == "raw" else drive_httpclient)(case, srv.port, finds)
                except Exception as e:  # noqa: BLE001
                    finds.append({"kind": "server-response", "problems": [f"{type(e).__name__}: {e}"]})
                if not srv.alive():
                    finds.append({"kind": "server-dead", "stderr": srv.errf.read_text()[-2000:]})
                    srv.stop()
                    srv.start()
                for f in finds:
                    f.update(side="server", lane=lane, seed=seed, end=case["end"], client=case["client"])
                    out.write(json.dumps(f, default=str) + "\n"); out.flush()
                    tally[f"server:{lane}:{f['kind']}"] = tally.get(f"server:{lane}:{f['kind']}", 0) + 1
                    print(f"server {lane} seed {seed}: {f['kind']} {f.get('problems', '')}"[:400], flush=True)
                tally[f"server:{lane}:seeds"] = tally.get(f"server:{lane}:seeds", 0) + 1
            err = srv.stop()
            if "Sanitizer" in err:
                out.write(json.dumps({"kind": "asan", "side": "server", "lane": lane, "stderr": err[-4000:]}) + "\n")
                tally[f"server:{lane}:asan"] = 1
                print(f"server {lane}: sanitizer report", flush=True)
    return tally


# --- client side ------------------------------------------------------------

class PyServer:
    def __init__(self, case):
        self.case = case
        self.by_path = {c["path"]: c for c in case["calls"]}
        self.got = []
        self.ls = socket.socket()
        self.ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.ls.bind(("127.0.0.1", 0))
        self.ls.listen(16)
        self.port = self.ls.getsockname()[1]
        threading.Thread(target=self.loop, daemon=True).start()

    def loop(self):
        while True:
            try:
                s, _ = self.ls.accept()
            except OSError:
                return
            threading.Thread(target=self.conn, args=(s,), daemon=True).start()

    def conn(self, s):
        rd = Reader(s)
        s.settimeout(30)
        try:
            while True:
                while b"\r\n\r\n" not in rd.buf:
                    rd.fill()
                h, _, rd.buf = rd.buf.partition(b"\r\n\r\n")
                lines = h.decode("latin-1").split("\r\n")
                method, target, _ = lines[0].split(" ", 2)
                hs = [tuple(x.strip() for x in l.split(":", 1)) for l in lines[1:]]
                body = rd.body(int((hget(hs, "content-length") or ["0"])[0]))
                self.got.append((method, target, hs, body))
                path = target.split("?")[0]
                final = path.endswith("/final")
                c = dict(self.by_path[path[:-6] if final else path], _final=final)
                data, close = gen20.reply(c, method, body)
                s.sendall(data)
                if close:
                    s.close()
                    return
        except (EOFError, OSError, ValueError, KeyError):
            s.close()

    def close(self):
        self.ls.close()


def check_received(case, srv):
    probs = []
    for c in case["calls"]:
        first = [g for g in srv.got if g[1] == c["path"]]
        if not first:
            probs.append(f"{c['i']}: no request for {c['path']}")
            continue
        m, t, hs, body = first[0]
        if m != c["method"] or body != c["send"].encode() or hget(hs, c["hdr"].lower()) != [f"v{c['i']}"] \
                or hget(hs, "host") != [f"127.0.0.1:{srv.port}"]:
            probs.append(f"{c['i']}: received {m} {t} {hs} {body!r}")
    return probs


def hget_ci(hs, name):
    return [v for k, v in hs if k.lower() == name]


def client_side(lanes, lo, hi, out):
    tally = {}
    for seed in range(lo, hi + 1):
        case = gen20.client_case(seed)
        want = gen20.client_expected(case)
        for lane in lanes:
            srv = PyServer(case)
            with tempfile.TemporaryDirectory(prefix="fz20c-") as d:
                (Path(d) / "client.kara").write_text(gen20.client_program(case, srv.port))
                cmds = {"interp": [[KARAC, "run", "--interp", "client.kara"]], "jit": [[KARAC, "run", "client.kara"]],
                        "build": [[KARAC, "build", "client.kara"], ["./client"]], "asan": [[KARAC, "__mir-llvm-asan", "client.kara"]]}[lane]
                f = None
                for c in cmds:
                    try:
                        p = subprocess.run(c, cwd=d, capture_output=True, timeout=180, env=ENV)
                    except subprocess.TimeoutExpired:
                        f = {"kind": "client-fail", "why": "timeout"}
                        break
                    so, se = p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
                    if "Sanitizer" in se:
                        f = {"kind": "asan", "stderr": se[-3000:]}
                        break
                    if p.returncode != 0:
                        f = {"kind": "client-fail", "rc": p.returncode, "stderr": (so + se)[-1500:]}
                        break
                else:
                    if so != want:
                        f = {"kind": "client-diff", "got": so, "want": want}
                    else:
                        pr = check_received(case, srv)
                        if pr:
                            f = {"kind": "client-received", "problems": pr}
            srv.close()
            key = f"client:{lane}:seeds"
            tally[key] = tally.get(key, 0) + 1
            if f:
                f.update(side="client", lane=lane, seed=seed, kinds=[c["kind"] for c in case["calls"]])
                out.write(json.dumps(f, default=str) + "\n"); out.flush()
                tally[f"client:{lane}:{f['kind']}"] = tally.get(f"client:{lane}:{f['kind']}", 0) + 1
                print(f"client {lane} seed {seed}: {f['kind']} {str(f.get('problems', f.get('got', f.get('stderr', ''))))[-300:]!r}", flush=True)
    return tally


def main():
    global KARAC
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeds", default="1-100")
    ap.add_argument("--lanes", default="interp,build,asan")
    ap.add_argument("--client-lanes", default="interp,jit,build,asan")
    ap.add_argument("--side", default="server,client")
    ap.add_argument("--karac", default=KARAC)
    ap.add_argument("--out", default="/tmp/kara-fuzz20")
    a = ap.parse_args()
    KARAC = a.karac
    lo, hi = (int(x) for x in a.seeds.split("-"))
    o = Path(a.out); o.mkdir(parents=True, exist_ok=True)
    tally = {}
    with open(o / "findings.jsonl", "a") as out:
        if "server" in a.side:
            tally.update(server_side(a.lanes.split(","), lo, hi, out))
        if "client" in a.side:
            tally.update(client_side(a.client_lanes.split(","), lo, hi, out))
    print(json.dumps(tally, sort_keys=True))


if __name__ == "__main__":
    main()
