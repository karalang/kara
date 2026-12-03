#!/usr/bin/env python3
"""Eleventh generator: gen11.py <seed> [--expected]. I/O with a lane diff
and an outside oracle: file write / read / append / seek / set_len
round-trips, `fs.read_lines` and `BufReader` `lines` / `read_line` over
mixed `\\n`, `\\r\\n` and lone `\\r` endings with and without a final
newline, the IoError kinds a program can provoke on purpose, child
processes over pipes (`cat`, `wc -c`, `sh -c 'exit N'`, a dropped stdin,
an early wait, a write to a child that has already exited) and a localhost
TCP echo between two tasks. Each printed line is `L<k> <text>`; with
--expected the generator prints what docs/library/io.md says each line must
be, computed in Python.

Every path the program names is a bare relative file name (`f<k>.txt`), and
the harness runs each lane in its own fresh temp dir as the cwd, so nothing
is written outside it. Child commands are fixed strings that write only to
their pipes. Sockets bind 127.0.0.1:0."""
import random, sys

PRELUDE = """import std.io.{File, BufReader, BufWriter, SeekFrom};
import std.process.{Command, Stdio};
import std.net.{TcpListener, TcpStream};
import std.sync.{TaskGroup};

fn esc(s: Str) -> String { s.replace("\\r", "<CR>").replace("\\n", "<LF>").replace("\\u{0}", "<NUL>") }
fn hb(b: Vec[u8]) -> i64 { let mut h = 7; for x in b.iter() { h = (h * 31 + x) % 1000003; } h }
fn txt(b: Vec[u8]) -> String { match String.from_utf8(b) { Ok(s) => esc(s), Err(_) => "<bad>".to_string() } }
"""

PIECES = ["ab", "é", "日本", " ", "x1", "Zq", "\n", "\n", "\r\n", "\r\n", "\r", "\t", "-"]


def esc(s):
    return s.replace("\r", "<CR>").replace("\n", "<LF>").replace("\0", "<NUL>")


def txt(b):
    try:
        return esc(b.decode("utf-8"))
    except UnicodeDecodeError:
        return "<bad>"


def hb(b):
    h = 7
    for x in b:
        h = (h * 31 + x) % 1000003
    return h


def lines_rule(s):
    """docs/library/io.md: split on \\n, drop the \\r of a \\r\\n; a last line with a lone \\r keeps it."""
    if s == "":
        return []
    parts = s.split("\n")
    ends = s.endswith("\n")
    if ends:
        parts = parts[:-1]
    out = []
    for i, p in enumerate(parts):
        had_nl = i < len(parts) - 1 or ends
        out.append(p[:-1] if had_nl and p.endswith("\r") else p)
    return out


def read_line_rule(s):
    """read_line keeps the line's ending: every chunk up to and including a \\n."""
    out, cur = [], ""
    for ch in s:
        cur += ch
        if ch == "\n":
            out.append(cur); cur = ""
    if cur:
        out.append(cur)
    return out


def lit(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n").replace("\r", "\\r").replace("\t", "\\t") + '"'


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.prog = []
        self.exp = []
        self.k = 0
        self.f = 0

    def L(self):
        self.k += 1
        return f"L{self.k}"

    def p(self, s, ind=1):
        self.prog.append("    " * ind + s)

    def x(self, s):
        self.exp.append(s)

    def text(self, lo=0, hi=12, ascii_only=False):
        ps = [p for p in PIECES if not ascii_only or p.isascii()]
        s = "".join(self.r.choice(ps) for _ in range(self.r.randint(lo, hi)))
        if self.r.random() < 0.15 and s:
            s = s * self.r.randint(2, 40)  # longer than small buffers
        return s

    def fname(self):
        self.f += 1
        return f"f{self.f}.txt"

    # --- files -------------------------------------------------------------
    def roundtrip(self):
        n, s = self.fname(), self.text()
        self.p(f"let _ = fs.write({lit(n)}, {lit(s)});")
        k = self.L()
        self.p(f'match fs.read_to_string({lit(n)}) {{ Ok(s) => println(f"{k} {{esc(s)}} {{s.len()}}"), Err(e) => println(f"{k} err {{e}}") }}')
        self.x(f"{k} {esc(s)} {len(s.encode())}")
        k = self.L()
        self.p(f'match fs.read_lines({lit(n)}) {{ Ok(v) => {{ for l in v.iter() {{ println(f"{k} [{{esc(l)}}]"); }} }}, Err(e) => println(f"{k} err {{e}}") }}')
        for l in lines_rule(s):
            self.x(f"{k} [{esc(l)}]")
        k = self.L()
        self.p(f'println(f"{k} {{hb(fs.read_bytes({lit(n)}).unwrap())}} {{fs.metadata({lit(n)}).unwrap().len}}");')
        self.x(f"{k} {hb(s.encode())} {len(s.encode())}")

    def append(self):
        n = self.fname()
        a = self.text()
        self.p(f"let _ = fs.write({lit(n)}, {lit(a)});")
        whole = a
        for _ in range(self.r.randint(1, 4)):
            b = self.text(0, 6)
            how = self.r.randint(0, 2)
            if how == 0:
                self.p(f"{{ let f = File.append({lit(n)}).unwrap(); let _ = f.write_all({lit(b)}.bytes()); }}")
            elif how == 1:
                self.p(f"{{ let f = File.options().append(true).open({lit(n)}).unwrap(); let _ = f.write_all({lit(b)}.bytes()); let _ = f.flush(); }}")
            else:
                self.p(f"{{ let w = BufWriter.with_capacity(File.append({lit(n)}).unwrap(), {self.r.randint(1, 8)}); let _ = w.write_all({lit(b)}.bytes()); }}")
            whole += b
        k = self.L()
        self.p(f'println(f"{k} {{esc(fs.read_to_string({lit(n)}).unwrap())}}");')
        self.x(f"{k} {esc(whole)}")

    def seek(self):
        n = self.fname()
        s = self.text(0, 10).encode()
        data = bytearray(s)
        pos = 0
        self.p("{")
        self.p(f"let _ = fs.write({lit(n)}, {lit(s.decode())});", 2)
        self.p(f"let g = File.options().read(true).write(true).open({lit(n)}).unwrap();", 2)
        for _ in range(self.r.randint(1, 6)):
            c = self.r.randint(0, 6)
            k = self.L()
            if c == 0:  # seek Start, maybe negative
                off = self.r.choice([0, 1, len(data), len(data) + 2, -1, self.r.randint(0, max(0, len(data)))])
                self.p(f'match g.seek(SeekFrom.Start, {off}) {{ Ok(p) => println(f"{k} {{p}}"), Err(e) => println(f"{k} err {{e}}") }}', 2)
                if off < 0:
                    self.x(f"{k} err invalid input")
                else:
                    pos = off; self.x(f"{k} {pos}")
            elif c == 1:  # seek End
                off = -self.r.randint(0, len(data)) if self.r.random() < 0.8 else self.r.randint(0, 3)
                self.p(f'match g.seek(SeekFrom.End, {off}) {{ Ok(p) => println(f"{k} {{p}}"), Err(e) => println(f"{k} err {{e}}") }}', 2)
                pos = len(data) + off; self.x(f"{k} {pos}")
            elif c == 2:  # seek Current
                off = self.r.randint(-pos, 3)
                self.p(f'match g.seek(SeekFrom.Current, {off}) {{ Ok(p) => println(f"{k} {{p}}"), Err(e) => println(f"{k} err {{e}}") }}', 2)
                pos = pos + off; self.x(f"{k} {pos}")
            elif c == 3:  # read_exact n
                m = self.r.randint(0, 5)
                self.p(f"let mut b{k}: Vec[u8] = Vec.filled({m}, 0u8);", 2)
                self.p(f'match g.read_exact(mut b{k}) {{ Ok(_) => println(f"{k} {{txt(b{k})}}"), Err(e) => println(f"{k} err {{e}}") }}', 2)
                if m == 0 or pos + m <= len(data):
                    self.x(f"{k} {txt(bytes(data[pos:pos + m]))}"); pos += m
                else:
                    self.x(f"{k} err unexpected end of file"); pos = max(pos, len(data))
            elif c == 4:  # write at the cursor
                t = self.text(0, 4).encode()
                self.p(f'match g.write_all({lit(t.decode())}.bytes()) {{ Ok(_) => println("{k} w"), Err(e) => println(f"{k} err {{e}}") }}', 2)
                if t and pos > len(data):  # a write of no bytes writes nothing, so leaves no gap
                    data.extend(b"\0" * (pos - len(data)))
                if t:
                    data[pos:pos + len(t)] = t
                pos += len(t)
                self.x(f"{k} w")
            elif c == 5:  # set_len, cursor stays
                m = self.r.choice([0, 1, 3, len(data), len(data) + 2, -1])
                self.p(f'match g.set_len({m}) {{ Ok(_) => println(f"{k} {{g.seek(SeekFrom.Current, 0).unwrap()}}"), Err(e) => println(f"{k} err {{e}}") }}', 2)
                if m < 0:
                    self.x(f"{k} err invalid input")
                else:
                    data = data[:m] if m <= len(data) else data + bytearray(m - len(data))
                    self.x(f"{k} {pos}")
            else:
                self.p(f'println(f"{k} {{g.metadata().unwrap().len}}");', 2)
                self.x(f"{k} {len(data)}")
        self.p("}")
        k = self.L()
        self.p(f'println(f"{k} {{hb(fs.read_bytes({lit(n)}).unwrap())}} {{txt(fs.read_bytes({lit(n)}).unwrap())}}");')
        self.x(f"{k} {hb(bytes(data))} {txt(bytes(data))}")

    def buflines(self):
        n, s = self.fname(), self.text(0, 16)
        cap = self.r.choice([None, 1, 2, 3, 5, 64])
        mk = f"BufReader.new(File.open({lit(n)}).unwrap())" if cap is None else f"BufReader.with_capacity(File.open({lit(n)}).unwrap(), {cap})"
        self.p(f"let _ = fs.write({lit(n)}, {lit(s)});")
        k = self.L()
        if self.r.random() < 0.6:
            self.p(f'for line in {mk}.lines() {{ match line {{ Ok(l) => println(f"{k} [{{esc(l)}}]"), Err(e) => println(f"{k} err {{e}}") }} }}')
            for l in lines_rule(s):
                self.x(f"{k} [{esc(l)}]")
        else:
            self.p("{")
            self.p(f"let r = {mk};", 2)
            self.p("loop {", 2)
            self.p("let mut b = String.new();", 3)
            self.p(f'match r.read_line(mut b) {{ Ok(0) => break, Ok(c) => println(f"{k} {{c}} [{{esc(b)}}]"), Err(e) => {{ println(f"{k} err {{e}}"); break; }} }}', 3)
            self.p("}", 2)
            self.p("}")
            for l in read_line_rule(s):
                self.x(f"{k} {len(l.encode())} [{esc(l)}]")

    def errs(self):
        c = self.r.randint(0, 3)
        k = self.L()
        if c == 0:
            self.p(f'match fs.read_to_string("missing{k}.txt") {{ Ok(_) => println("{k} ok"), Err(e) => println(f"{k} {{e}} {{e == IoError.NotFound}}") }}')
            self.x(f"{k} not found true")
        elif c == 1:
            n = self.fname()
            self.p(f"let _ = fs.write({lit(n)}, \"x\");")
            self.p(f'match File.options().write(true).create_new(true).open({lit(n)}) {{ Ok(_) => println("{k} ok"), Err(e) => println(f"{k} {{e}}") }}')
            self.x(f"{k} already exists")
        elif c == 2:
            self.p(f'match File.options().truncate(true).open("never{k}.txt") {{ Ok(_) => println("{k} ok"), Err(e) => println(f"{k} {{e}} {{fs.exists(\"never{k}.txt\")}}") }}'.replace('\\"', '"'))
            self.x(f"{k} invalid input false")
        else:
            self.p(f'match fs.remove_file("gone{k}.txt") {{ Ok(_) => println("{k} ok"), Err(e) => println(f"{k} {{e}}") }}')
            self.x(f"{k} not found")

    # --- processes ---------------------------------------------------------
    def cat(self):
        s = self.text(0, 14)
        how = self.r.randint(0, 3)
        k = self.L()
        self.p("{")
        self.p("let c = Command.new(\"cat\").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap();", 2)
        if how == 0:
            self.p(f"{{ let i = c.stdin().unwrap(); let _ = i.write_all({lit(s)}.bytes()); }}", 2)
        elif how == 1:
            self.p(f"{{ let w = BufWriter.with_capacity(c.stdin().unwrap(), {self.r.randint(1, 8)}); let _ = w.write_all({lit(s)}.bytes()); }}", 2)
        elif how == 2:
            self.p("{ let _i = c.stdin().unwrap(); }", 2)  # dropped without a write
            s = ""
        else:
            self.p(f"let i = c.stdin().unwrap(); let _ = i.write_all({lit(s)}.bytes()); let _ = i.close(); let _ = i.close();", 2)
        if self.r.random() < 0.5:
            self.p("let o = c.wait_with_output().unwrap();", 2)
            self.p(f'println(f"{k} {{o.status.code().unwrap_or(-1)}} {{txt(o.stdout)}}");', 2)
            self.x(f"{k} 0 {esc(s)}")
        else:
            self.p("let mut b = String.new();", 2)
            self.p("let n = c.stdout().unwrap().read_to_string(mut b).unwrap();", 2)
            self.p(f'println(f"{k} {{n}} {{esc(b)}} {{c.wait().unwrap().success()}}");', 2)
            self.x(f"{k} {len(s.encode())} {esc(s)} true")
        self.p("}")

    def wc(self):
        s = self.text(0, 14)
        k = self.L()
        if self.r.random() < 0.5:
            self.p(f"{{ let w = Command.new(\"wc\").arg(\"-c\").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap(); {{ let i = w.stdin().unwrap(); let _ = i.write_all({lit(s)}.bytes()); }} let o = w.wait_with_output().unwrap(); println(f\"{k} {{txt(o.stdout).replace(\" \", \"\")}}\"); }}")
        else:
            n = self.fname()
            self.p(f"let _ = fs.write({lit(n)}, {lit(s)});")
            self.p(f"{{ let w = Command.new(\"wc\").arg(\"-c\").stdin(Stdio.from_file(File.open({lit(n)}).unwrap())).output().unwrap(); println(f\"{k} {{txt(w.stdout).replace(\" \", \"\")}}\"); }}")
        self.x(f"{k} {len(s.encode())}<LF>")

    def exit_code(self):
        c = self.r.randint(0, 2)
        code = self.r.choice([0, 1, 2, 3, 7, 42, 126, 127, 255, self.r.randint(0, 255)])
        k = self.L()
        cmd = f'Command.new("sh").arg("-c").arg("exit {code}")'
        if c == 0:
            self.p(f'{{ let s = {cmd}.status().unwrap(); println(f"{k} {{s.code().unwrap_or(-1)}} {{s.success()}}"); }}')
        elif c == 1:
            self.p(f'{{ let ch = {cmd}.spawn().unwrap(); let s = ch.wait().unwrap(); let t = ch.wait().unwrap(); println(f"{k} {{s.code().unwrap_or(-1)}} {{t.success()}}"); }}')
        else:
            self.p(f'{{ let o = {cmd}.output().unwrap(); println(f"{k} {{o.status.code().unwrap_or(-1)}} {{o.status.success()}}"); }}')
        self.x(f"{k} {code} {'true' if code == 0 else 'false'}")

    def dead_pipe(self):
        code = self.r.randint(0, 9)
        size = self.r.choice([1, 4, 4096, 70000])
        k = self.L()
        self.p(f'{{ let d = Command.new("sh").arg("-c").arg("exit {code}").stdin(Stdio.piped()).spawn().unwrap(); let di = d.stdin().unwrap(); let s = d.wait().unwrap(); let big: Vec[u8] = Vec.filled({size}, 65u8); let w = di.write_all(big.as_slice()); println(f"{k} {{s.code().unwrap_or(-1)}} {{w.is_err()}}"); }}')
        self.x(f"{k} {code} true")

    def early_wait(self):
        k = self.L()
        self.p(f'{{ let c = Command.new("cat").stdin(Stdio.piped()).stdout(Stdio.piped()).spawn().unwrap(); let s = c.wait().unwrap(); println(f"{k} {{s.success()}} {{c.try_wait().unwrap().is_some()}}"); }}')
        self.x(f"{k} true true")

    # --- tcp ---------------------------------------------------------------
    def tcp(self):
        s = self.text(0, 14)
        mode = self.r.randint(0, 1)
        chunks = [s[i:i + 3] for i in range(0, len(s), 3)] if self.r.random() < 0.5 else [s]
        k = self.L()
        self.p("{")
        self.p('let l = TcpListener.bind("127.0.0.1:0").unwrap();', 2)
        self.p("let at = l.local_addr().unwrap();", 2)
        self.p("let grp = TaskGroup.new();", 2)
        if mode == 0:  # byte echo, per read
            self.p("let srv = grp.spawn(|| { let conn = l.accept().unwrap(); let mut buf: Vec[u8] = Vec.filled(7, 0u8); let mut n = 0; loop { match conn.read(mut buf) { Ok(0) => break, Ok(c) => { n += c; let _ = conn.write_all(buf[0..c]); } Err(_) => break } } n });", 2)
            want = s
            srv = str(len(s.encode()))
        else:          # line server: replies with each line's byte length
            self.p("let srv = grp.spawn(|| { let conn = l.accept().unwrap(); let w = conn.try_clone().unwrap(); let mut n = 0; for line in BufReader.new(conn).lines() { match line { Ok(t) => { n += 1; let _ = w.write_all(f\"{t.len()};\".bytes()); } Err(_) => break } } n });", 2)
            ls = lines_rule(s)
            want = "".join(f"{len(x.encode())};" for x in ls)
            srv = str(len(ls))
        body = " ".join(f"let _ = s.write_all({lit(c)}.bytes());" for c in chunks)
        self.p(f"let cl = grp.spawn(|| {{ let s = TcpStream.connect(at).unwrap(); {body} let _ = s.shutdown_write(); let mut back: Vec[u8] = Vec.new(); let _ = s.read_to_end(mut back); txt(back) }});", 2)
        self.p(f'println(f"{k} {{srv.join()}} {{cl.join()}}");', 2)
        self.p("}")
        self.x(f"{k} {srv} {esc(want)}")

    def build(self):
        kinds = [self.roundtrip, self.append, self.seek, self.buflines, self.errs,
                 self.cat, self.wc, self.exit_code, self.dead_pipe, self.early_wait, self.tcp]
        for _ in range(self.r.randint(3, 9)):
            self.r.choice(kinds)()
        prog = PRELUDE + "\nfn main() {\n" + "\n".join(self.prog) + "\n}\n"
        return prog, "\n".join(self.exp) + "\n"


if __name__ == "__main__":
    prog, exp = Gen(int(sys.argv[1])).build()
    sys.stdout.write(exp if "--expected" in sys.argv else prog)
