#!/usr/bin/env python3
"""Sixteenth generator: gen16.py <seed> [--expected]. `select`, timeouts and
deadlines (core-semantics §11.10 and §11.11, library/concurrency.md).

Prints one program of 3-6 scenarios; `--expected` prints the JSON list of
what stdout must hold, computed here: ["line", text] in order, and
["drops", [text, ...]] for drop lines whose relative order the spec leaves
open (they must all appear, as a multiset, between the lines around them).
Scenarios:
- ready: rounds of `select` over i64 recv arms (buffered, empty with a live
  sender, or closed), send arms carrying a Drop type `R` (space, full, or
  receiver gone), `after` and `default`. The source-first ready arm runs;
  with none ready, `default`, else `after(30 ms)`. Unchosen send arms'
  values drop after the chosen body, in reverse source order (afc53ef31). Buffered `R`s drop
  with their channel.
- timeouts: `recv_timeout` / `send_timeout` against a message, a timeout and
  a closed channel; `send_timeout` hands the value back either way.
- deadlines: `timeout` layers, maybe a `TaskGroup.with_deadline` innermost,
  over a body that returns at once or sleeps 10 s; the earliest deadline
  fires (durations 30 ms, 300 ms, 3 s, far apart).
- default: a `select` with `default` in a loop under `timeout(10 ms)` is not
  a cancellation point, so the loop completes; one without `default`, on an
  empty channel, is cancelled.
- relay: a `TaskGroup` task sends 1..n; `select` recv until `None`, FIFO.
Every wait the spec makes deterministic is long against its margin."""
import json, random, sys

HEAD = """import std.sync.{Receiver, Sender, SendError, TaskGroup, TaskFailed, RecvTimeoutError, SendTimeoutError};
import std.time.{Duration, timeout, TimedOut, sleep};

struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f"drop {self.id}"); } }
"""


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.exp = []
        self.rid = 0

    def line(self, t):
        self.exp.append(["line", t])

    def drops(self, ids):
        if ids:
            self.exp.append(["drops", [f"drop {i}" for i in ids]])

    def new_r(self):
        self.rid += 1
        return self.rid

    # --- ready -----------------------------------------------------------
    def ready(self, s):
        r = self.r
        out = []
        nrecv, nsend = r.randint(0, 3), r.randint(0, 3)
        if nrecv + nsend == 0:
            nrecv = 1
        rc = []  # recv channels: {"buf": [ints], "cap", "closed"}
        for i in range(nrecv):
            cap = r.randint(1, 3)
            buf = [r.randint(1, 99) for _ in range(r.randint(0, cap))]
            rc.append({"buf": buf, "cap": cap, "closed": False})
            out.append(f"    let (a{i}, b{i}): (Sender[i64], Receiver[i64]) = channel({cap});")
            out += [f"    let _ = a{i}.send({v});" for v in buf]
        sc = []  # send channels: {"buf": [ids], "cap", "gone"}
        for i in range(nsend):
            cap = r.randint(1, 2)
            buf = [self.new_r() for _ in range(r.randint(0, cap))]
            sc.append({"buf": buf, "cap": cap, "gone": False})
            out.append(f"    let (c{i}, d{i}): (Sender[R], Receiver[R]) = channel({cap});")
            out += [f"    let _ = c{i}.send(R {{ id: {v} }});" for v in buf]
        self.line(f"== {s}")
        out.insert(0, f'    println("== {s}");')
        for rnd in range(r.randint(1, 4)):
            # maybe close something before the round
            if rc and r.random() < 0.3:
                i = r.randrange(len(rc))
                if not rc[i]["closed"]:
                    rc[i]["closed"] = True
                    out.append(f"    drop(a{i});")
            if sc and r.random() < 0.3:
                i = r.randrange(len(sc))
                if not sc[i]["gone"]:
                    sc[i]["gone"] = True
                    out.append(f"    drop(d{i});")
                    self.drops(sc[i]["buf"])  # the receiver drops its buffered messages
                    out.append(f'    println("{s} gone {i}");')
                    self.line(f"{s} gone {i}")
                    sc[i]["buf"] = []
            arms = [("recv", i) for i in range(nrecv)] + [("send", i) for i in range(nsend)]
            r.shuffle(arms)
            arms = arms[:r.randint(1, len(arms))]
            vals = {}
            for k, (kind, i) in enumerate(arms):
                if kind == "send":
                    vals[k] = self.new_r()
            ready = [k for k, (kind, i) in enumerate(arms)
                     if (kind == "recv" and (rc[i]["buf"] or rc[i]["closed"]))
                     or (kind == "send" and (sc[i]["gone"] or len(sc[i]["buf"]) < sc[i]["cap"]))]
            use_default = r.random() < 0.3
            use_after = not ready and not use_default or r.random() < 0.3
            after_ms = 30 if not ready and not use_default else 10000
            if ready and r.random() < 0.3:
                after_ms = 10000
            text = [f"    select {{"]
            for k, (kind, i) in enumerate(arms):
                if kind == "recv":
                    text.append(f'        m{k} = b{i}.recv() => match m{k} {{ Some(v) => println(f"{s} r{rnd} recv{i} {{v}}"), None => println("{s} r{rnd} recv{i} none") }},')
                else:
                    text.append(f'        m{k} = c{i}.send(R {{ id: {vals[k]} }}) => match m{k} {{ Ok(_) => println("{s} r{rnd} send{i} ok"), '
                                f'Err(SendError.Closed(v)) => println(f"{s} r{rnd} send{i} closed {{v.id}}"), Err(_) => println("{s} r{rnd} send{i} other") }},')
            if use_after:
                text.append(f'        _ = after(Duration.ms({after_ms})) => println("{s} r{rnd} after"),')
            if use_default:
                text.append(f'        default => println("{s} r{rnd} default"),')
            text.append("    }")
            text.append(f'    println("{s} r{rnd} end");')
            out += text
            chosen = ready[0] if ready else None
            # unchosen send values drop after the chosen body, in reverse
            # source order (core-semantics §11.11 at afc53ef31)
            unchosen = [vals[k] for k in sorted(vals, reverse=True) if k != chosen]
            if chosen is not None:
                kind, i = arms[chosen]
                if kind == "recv":
                    if rc[i]["buf"]:
                        self.line(f"{s} r{rnd} recv{i} {rc[i]['buf'].pop(0)}")
                    else:
                        self.line(f"{s} r{rnd} recv{i} none")
                elif sc[i]["gone"]:
                    self.line(f"{s} r{rnd} send{i} closed {vals[chosen]}")
                    self.line(f"drop {vals[chosen]}")  # v drops with the arm's match, inside the body
                else:
                    sc[i]["buf"].append(vals[chosen])
                    self.line(f"{s} r{rnd} send{i} ok")
            else:
                self.line(f"{s} r{rnd} {'default' if use_default else 'after'}")
            for v in unchosen:
                self.line(f"drop {v}")
            self.line(f"{s} r{rnd} end")
            self.merge_drops()
        out.append(f'    println("{s} done");')
        self.line(f"{s} done")
        self.drops([v for c in sc for v in c["buf"]])  # channels drop at scope end
        return out

    def merge_drops(self):
        # two adjacent drop groups are one group
        e = self.exp
        while len(e) >= 2 and e[-1][0] == "drops" and e[-2][0] == "drops":
            e[-2][1] += e.pop()[1]

    # --- timeouts --------------------------------------------------------
    def timeouts(self, s):
        r = self.r
        out = [f'    println("== {s}");']
        self.line(f"== {s}")
        case = r.choice(["msg", "timeout", "closed"])
        out.append("    let (ta, ra): (Sender[i64], Receiver[i64]) = channel(1);")
        if case == "msg":
            out.append("    let _ = ta.send(5);")
            self.line(f"{s} recv ok 5")
        elif case == "closed":
            out.append("    drop(ta);")
            self.line(f"{s} recv closed")
        else:
            self.line(f"{s} recv timedout")
        out.append(f'    match ra.recv_timeout(Duration.ms(20)) {{ Ok(v) => println(f"{s} recv ok {{v}}"), '
                   f'Err(RecvTimeoutError.TimedOut) => println("{s} recv timedout"), Err(RecvTimeoutError.Closed) => println("{s} recv closed") }}')
        case = r.choice(["space", "full", "gone"])
        out.append("    let (tb, rb): (Sender[R], Receiver[R]) = channel(1);")
        held = []
        if case != "space":
            first = self.new_r()
            out.append(f"    let _ = tb.send(R {{ id: {first} }});")
            held = [first]
        if case == "gone":
            out.append("    drop(rb);")
            self.drops(held)
            held = []
        v = self.new_r()
        out.append(f'    match tb.send_timeout(R {{ id: {v} }}, Duration.ms(20)) {{ Ok(_) => println("{s} send ok"), '
                   f'Err(SendTimeoutError.TimedOut(x)) => println(f"{s} send timedout {{x.id}}"), Err(SendTimeoutError.Closed(x)) => println(f"{s} send closed {{x.id}}") }}')
        if case == "space":
            self.line(f"{s} send ok")
            held = [v]
        else:
            self.line(f"{s} send {'timedout' if case == 'full' else 'closed'} {v}")
            self.drops([v])  # handed back, dropped with the arm
        out.append(f'    println("{s} done");')
        self.line(f"{s} done")
        self.drops(held)
        return out

    # --- deadlines -------------------------------------------------------
    def deadlines(self, s):
        r = self.r
        depth = r.randint(1, 3)
        ds = r.sample([30, 300], 1) if depth == 1 else r.sample([30, 300, 3000], depth)  # distinct: no ties
        group = r.random() < 0.4  # the innermost layer is a group with a deadline
        quick = r.random() < 0.3
        expr = "42" if quick else "{ sleep(Duration.secs(10)); 42 }"
        for k in range(depth, 0, -1):  # layer 1 is outermost
            d = ds[k - 1]
            if k == depth and group:
                expr = (f"{{ let g = TaskGroup.new().with_deadline(Duration.ms({d})); let h = g.spawn(|| {expr}); "
                        f"match h.try_join() {{ Ok(v) => v, Err(_) => -{k} }} }}")
            else:
                expr = f"match timeout(Duration.ms({d}), || {expr}) {{ Ok(v) => v, Err(_) => -{k} }}"
        if quick:
            want = 42
        else:
            want = -(ds.index(min(ds)) + 1)  # the earliest deadline fires
        self.line(f"== {s}")
        self.line(f"{s} {want}")
        return [f'    println("== {s}");', f"    let x: i64 = {expr};", f'    println(f"{s} {{x}}");']

    # --- default ---------------------------------------------------------
    def default(self, s):
        r = self.r
        n = r.choice([1000, 100000, 400000])
        self.line(f"== {s}")
        self.line(f"{s} loop {n}")
        self.line(f"{s} wait -1")
        return [f'    println("== {s}");',
                "    let (te, re): (Sender[i64], Receiver[i64]) = channel(1);",
                "    let a = timeout(Duration.ms(10), || {",
                "        let mut n = 0;",
                f"        while n < {n} {{ select {{ v = re.recv() => {{ n += 1000000000; }}, default => {{ n += 1; }} }} }}",
                "        n",
                "    });",
                f'    match a {{ Ok(v) => println(f"{s} loop {{v}}"), Err(_) => println("{s} loop cancelled") }}',
                "    let (tf, rf): (Sender[i64], Receiver[i64]) = channel(1);",
                "    let b = timeout(Duration.ms(30), || { select { v = rf.recv() => 1, } });",
                f'    match b {{ Ok(v) => println(f"{s} wait {{v}}"), Err(_) => println("{s} wait -1") }}',
                "    drop(te);", "    drop(tf);"]

    # --- relay -----------------------------------------------------------
    def relay(self, s):
        r = self.r
        n, cap = r.randint(1, 20), r.randint(1, 4)
        self.line(f"== {s}")
        for v in range(1, n + 1):
            self.line(f"{s} got {v}")
        self.line(f"{s} closed")
        return [f'    println("== {s}");',
                f"    let (tg, rg): (Sender[i64], Receiver[i64]) = channel({cap});",
                "    let grp = TaskGroup.new();",
                f"    let _h = grp.spawn(|| {{ let t = tg; for v in 1..{n + 1} {{ let _ = t.send(v); }} }});",
                "    loop {",
                f'        let more = select {{ m = rg.recv() => match m {{ Some(v) => {{ println(f"{s} got {{v}}"); true }}, None => {{ println("{s} closed"); false }} }}, '
                f'_ = after(Duration.secs(20)) => {{ println("{s} stall"); false }}, }};',
                "        if not more { break; }",
                "    }"]

    def build(self):
        r = self.r
        kinds = [r.choice(["ready", "ready", "timeouts", "deadlines", "default", "relay"]) for _ in range(r.randint(3, 6))]
        fns, calls = [], []
        for j, k in enumerate(kinds):
            s = f"s{j}"
            body = getattr(self, k)(s)
            fns.append(f"fn {s}() {{\n" + "\n".join(body) + "\n}")
            calls.append(f"    {s}();")
        src = HEAD + "\n".join(fns) + "\nfn main() {\n" + "\n".join(calls) + "\n}\n"
        return src, self.exp


def generate(seed):
    return Gen(seed).build()


def matches(stdout, exp):
    """True when stdout holds exp: lines in order, drop groups as multisets."""
    got = stdout.split("\n")
    if got and got[-1] == "":
        got.pop()
    i = 0
    for kind, v in exp:
        if kind == "line":
            if i >= len(got) or got[i] != v:
                return False, i
            i += 1
        else:
            n = len(v)
            if sorted(got[i:i + n]) != sorted(v):
                return False, i
            i += n
    return i == len(got), i


if __name__ == "__main__":
    src, exp = generate(int(sys.argv[1]))
    if len(sys.argv) > 2 and sys.argv[2] == "--expected":
        print(json.dumps(exp))
    else:
        sys.stdout.write(src)
