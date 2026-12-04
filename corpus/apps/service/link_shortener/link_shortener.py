"""Mirror of link_shortener.kara: the same store protocol, pool, API and
client, over real sockets (socketserver, http.server, urllib). Its output
is expected.out."""
import json
import queue
import socket
import socketserver
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

API_HOST, API_PORT = "127.0.0.1", 23790
STORE_HOST, STORE_PORT = "127.0.0.1", 23791
API = "http://127.0.0.1:23790"
ADMIN_TOKEN = "fake-admin-token-0001"
ALPHABET = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"

# ---------------------------------------------------------------- the store

DATA = {}
DATA_LOCK = threading.Lock()
ACCEPTED = [0]
ACCEPTED_LOCK = threading.Lock()


def store_reply(line):
    parts = line.split(" ", 2)
    cmd = parts[0]
    key = parts[1] if len(parts) > 1 else ""
    with DATA_LOCK:
        if cmd == "PING":
            return "PONG"
        if cmd == "GET":
            return f"VALUE {DATA[key]}" if key in DATA else "NONE"
        if cmd == "SET" and len(parts) == 3:
            DATA[key] = parts[2]
            return "OK"
        if cmd == "SETNX" and len(parts) == 3:
            if key in DATA:
                return "EXISTS"
            DATA[key] = parts[2]
            return "OK"
        if cmd == "DEL":
            return "OK" if DATA.pop(key, None) is not None else "NONE"
        if cmd == "INCR":
            try:
                n = int(DATA[key]) + 1 if key in DATA else 1
            except ValueError:
                n = 1
            DATA[key] = str(n)
            return f"INT {n}"
        if cmd == "SCAN":
            return " ".join(["KEYS"] + sorted(k for k in DATA if k.startswith(key)))
        return f"ERR unknown command {cmd}"


class StoreHandler(socketserver.StreamRequestHandler):
    def handle(self):
        with ACCEPTED_LOCK:
            ACCEPTED[0] += 1
        for raw in self.rfile:
            line = raw.decode().rstrip("\n").rstrip("\r")
            self.wfile.write((store_reply(line) + "\n").encode())


class ThreadingTCP(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


# ------------------------------------------------------- the store's client

class StoreConn:
    def __init__(self):
        self.sock = socket.create_connection((STORE_HOST, STORE_PORT))
        self.file = self.sock.makefile("rb")
        self.healthy = True

    def call(self, command):
        try:
            self.sock.sendall((command + "\n").encode())
        except OSError:
            self.healthy = False
            raise StoreError("store write failed")
        line = self.file.readline().decode()
        if not line.endswith("\n"):
            self.healthy = False
            raise StoreError("store closed the connection")
        return line.rstrip()


class StoreError(Exception):
    pass


class Pool:
    """At most `size` connections; idle ones are reused after their check."""

    def __init__(self, size):
        self.size = size
        self.made = 0
        self.idle = queue.LifoQueue()
        self.lock = threading.Lock()
        self.free = threading.Semaphore(size)

    def acquire(self):
        self.free.acquire()
        while True:
            try:
                conn = self.idle.get_nowait()
            except queue.Empty:
                break
            if conn.healthy:
                return conn
        return StoreConn()

    def release(self, conn):
        self.idle.put(conn)
        self.free.release()


POOL = Pool(2)

# ------------------------------------------------------------------ the API


def dumps(v):
    return json.dumps(v, separators=(",", ":"), ensure_ascii=False)


def error(status, message):
    return status, dumps({"error": message}), []


def base62(n):
    out = []
    while True:
        out.append(ALPHABET[n % 62])
        n //= 62
        if n == 0:
            break
    return "".join(reversed(out))


def valid_slug(s):
    return 0 < len(s) <= 32 and all(c.isascii() and (c.isalnum() or c in "-_") for c in s)


def load_link(conn, code):
    reply = conn.call(f"GET link:{code}")
    if reply == "NONE":
        return None
    link = json.loads(reply[len("VALUE "):])
    hits = conn.call(f"GET hits:{code}")
    link["hits"] = int(hits[len("VALUE "):]) if hits.startswith("VALUE ") else 0
    return link


def serde_error(body):
    """serde_json's words for the two malformed bodies the client sends."""
    try:
        v = json.loads(body)
    except json.JSONDecodeError:
        return f"EOF while parsing a value at line 1 column {len(body)}"
    if not isinstance(v, dict) or "url" not in v:
        return "missing field `url`"
    return None


def create(conn, body):
    bad = serde_error(body)
    if bad:
        return error(400, f"bad request body: {bad}")
    req = json.loads(body)
    url, slug = req["url"], req.get("slug")
    if not (url.startswith("http://") or url.startswith("https://")):
        return error(422, "url must start with http:// or https://")
    if slug is not None:
        if not valid_slug(slug):
            return error(422, "slug may hold letters, digits, - and _ (at most 32)")
        code = slug
    else:
        n = conn.call("INCR seq")
        code = base62(1000 + int(n[len("INT "):]))
    text = dumps({"code": code, "url": url, "hits": 0})
    if conn.call(f"SETNX link:{code} {text}") == "EXISTS":
        return error(409, f"the code {code} is taken")
    return 201, text, []


def stats(conn):
    keys = conn.call("SCAN link:").split(" ")[1:]
    links = [l for l in (load_link(conn, k[len("link:"):]) for k in keys) if l]
    links.sort(key=lambda l: (-l["hits"], l["code"]))
    top = [{"code": l["code"], "hits": l["hits"]} for l in links[:3]]
    body = {"links": len(links), "visits": sum(l["hits"] for l in links), "top": top}
    return 200, dumps(body), []


def route(conn, method, path, headers, body):
    if path == "/api/links":
        if method != "POST":
            return error(405, "use POST")
        return create(conn, body)
    if path == "/api/stats":
        return stats(conn)
    if path.startswith("/api/links/"):
        code = path[len("/api/links/"):]
        if method == "GET":
            link = load_link(conn, code)
            return (200, dumps(link), []) if link else error(404, f"no link {code}")
        if method == "DELETE":
            if headers.get("Authorization") != f"Bearer {ADMIN_TOKEN}":
                return error(401, "a bearer token is required")
            if conn.call(f"DEL link:{code}") == "NONE":
                return error(404, f"no link {code}")
            conn.call(f"DEL hits:{code}")
            return 204, "", []
        return error(405, "use GET or DELETE")
    if path.startswith("/landing/"):
        return 200, f"landing page {path[len('/landing/'):]}", []
    code = path[1:] if path.startswith("/") else ""
    if method == "GET" and valid_slug(code):
        link = load_link(conn, code)
        if link:
            conn.call(f"INCR hits:{code}")
            return 302, "", [("location", link["url"])]
    return error(404, f"nothing at {path}")


class ApiHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def answer(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n).decode() if n else ""
        path = self.path.split("?", 1)[0]
        conn = POOL.acquire()
        try:
            status, text, headers = route(conn, self.command, path, self.headers, body)
        except StoreError as e:
            status, text, headers = error(503, str(e))
        finally:
            POOL.release(conn)
        data = text.encode()
        self.send_response(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_DELETE = answer


# --------------------------------------------------------------- the client


def call(method, path, body, token):
    data = body.encode() if body else None
    req = urllib.request.Request(API + path, data=data, method=method)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req) as resp:
            return f"{resp.status} {resp.read().decode()}"
    except urllib.error.HTTPError as e:
        return f"{e.code} {e.read().decode()}"


def show(what, got):
    print(f"{what}: {got}")


def wait_up():
    for _ in range(100):
        try:
            urllib.request.urlopen(API + "/landing/up").read()
            return True
        except OSError:
            time.sleep(0.02)
    return False


def visit(code, times, out, i):
    landed = 0
    for _ in range(times):
        try:
            with urllib.request.urlopen(f"{API}/{code}") as resp:
                if resp.read().decode().startswith("landing page "):
                    landed += 1
        except urllib.error.HTTPError:
            pass
    out[i] = landed


def main():
    store = ThreadingTCP((STORE_HOST, STORE_PORT), StoreHandler)
    threading.Thread(target=store.serve_forever, daemon=True).start()
    api = ThreadingHTTPServer((API_HOST, API_PORT), ApiHandler)
    api.daemon_threads = True
    threading.Thread(target=api.serve_forever, daemon=True).start()
    print(f"servers up: {str(wait_up()).lower()}")

    print("== create")
    show("docs", call("POST", "/api/links", f'{{"url": "{API}/landing/docs"}}', ""))
    show("blog", call("POST", "/api/links", f'{{"url": "{API}/landing/blog"}}', ""))
    show("slug", call("POST", "/api/links", f'{{"url": "{API}/landing/launch", "slug": "launch"}}', ""))
    show("taken", call("POST", "/api/links", '{"url": "https://example.com/", "slug": "launch"}', ""))
    show("bad slug", call("POST", "/api/links", '{"url": "https://example.com/", "slug": "no spaces"}', ""))
    show("ftp", call("POST", "/api/links", '{"url": "ftp://example.com/file"}', ""))
    show("no url", call("POST", "/api/links", '{"slug": "x"}', ""))
    show("not json", call("POST", "/api/links", '{"url": ', ""))
    show("wrong method", call("PUT", "/api/links", "", ""))

    print("== read")
    show("get docs", call("GET", "/api/links/g9", "", ""))
    show("get missing", call("GET", "/api/links/zzz", "", ""))
    show("follow launch", call("GET", "/launch", "", ""))
    show("follow missing", call("GET", "/nope", "", ""))

    print("== visits from 4 tasks")
    out = [0, 0, 0, 0]
    jobs = [("g9", 5), ("ga", 3), ("launch", 4), ("g9", 2)]
    threads = [threading.Thread(target=visit, args=(c, n, out, i)) for i, (c, n) in enumerate(jobs)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    print(f"landed {sum(out)}")
    show("stats", call("GET", "/api/stats", "", ""))
    show("get launch", call("GET", "/api/links/launch", "", ""))

    print("== delete")
    show("no token", call("DELETE", "/api/links/ga", "", ""))
    show("wrong token", call("DELETE", "/api/links/ga", "", "fake-wrong-token"))
    show("delete blog", call("DELETE", "/api/links/ga", "", ADMIN_TOKEN))
    show("delete again", call("DELETE", "/api/links/ga", "", ADMIN_TOKEN))
    show("follow deleted", call("GET", "/ga", "", ""))
    show("stats", call("GET", "/api/stats", "", ""))
    print(f"store connections at most 2: {str(ACCEPTED[0] <= 2).lower()}")
    api.shutdown()
    store.shutdown()
    print("done")


main()
