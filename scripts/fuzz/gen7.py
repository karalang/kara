#!/usr/bin/env python3
"""Seventh generator: gen7.py <seed>. Tasks, channels and cancellation whose
printed result is deterministic however the tasks interleave: fan-in sums
over cloned senders, ordered single-path pipelines with recv inside loops
and matches, a receiver that drops early, cancellation of tasks parked at a
wait (with a locking defer and a locking Drop body logged to a Mutex, and
try_join results), isolating groups
whose tasks panic, Mutex and Atomic counters, and nested groups. Tasks never
print; main prints after the joins, sorting anything whose order is free."""
import random, sys

PRELUDE = """import std.sync.{Atomic, Mutex, Receiver, Sender, TaskGroup, TaskFailed};

fn spin(n: i64) -> i64 {
    let mut t = 0;
    for i in 0..n { t = (t * 31 + i) % 1000003; }
    t
}
struct Tk { id: i64, log: ref Mutex[Vec[i64]] }
impl Drop for Tk {
    fn drop(mut ref self) { let mut g = self.log.lock(); g.value.push(self.id + 100); }  // a suspending Drop body (B-2026-12-03-64)
}
fn show(r: Result[i64, TaskFailed]) -> String {
    match r {
        Ok(v) => f"ok{v}",
        Err(e) => f"err[{e}]",
    }
}
"""


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.lines = []
        self.v = 0

    def e(self, s, ind=1):
        self.lines.append("    " * ind + s)

    def nm(self, p):
        self.v += 1
        return f"{p}_{self.v}"

    def sn(self, ind):
        r = self.r
        c = r.randint(0, 8)
        o = self.nm("o")
        e = lambda s, d=0: self.e(s, ind + d)
        if c == 0:   # fan-in
            k, n, cap = r.randint(1, 5), r.randint(0, 200), r.randint(1, 8)
            e("{")
            e(f"let (tx, rx): (Sender[i64], Receiver[i64]) = channel({cap});", 1)
            e("let g = TaskGroup.new();", 1)
            e("{", 1)
            e("let tx = tx;", 2)
            e(f"for p in 0..{k} {{", 2)
            e("let t = tx.clone();", 3)
            e(f"g.spawn(|| {{ for i in 0..{n} {{ let _ = t.send(p * 1000 + i + spin({r.randint(0, 50)}) % 1); }} }});", 3)
            e("}", 2)
            e("}", 1)
            e("let mut s = 0;", 1)
            e("let mut cnt = 0;", 1)
            e("for m in rx.into_iter() { s += m; cnt += 1; }", 1)
            e(f"println(f\"{o} fanin {{s}} {{cnt}}\");", 1)
            e("}")
        elif c == 1:  # ordered pipeline: stage owns tx2, a collector task drains rx2
            n, cap1, cap2 = r.randint(0, 100), r.randint(1, 5), r.randint(1, 5)
            e("{")
            e(f"let (tx1, rx1): (Sender[i64], Receiver[i64]) = channel({cap1});", 1)
            e(f"let (tx2, rx2): (Sender[i64], Receiver[i64]) = channel({cap2});", 1)
            e("let g = TaskGroup.new();", 1)
            e("g.spawn(|| {", 1)
            e("let t2 = tx2;", 2)
            e("loop {", 2)
            e("match rx1.recv() {", 3)
            e(f"Some(v) if v % {r.randint(2, 5)} == 0 => {{ if t2.send(v * 2 + spin({r.randint(0, 30)}) % 1).is_err() {{ break; }} }}", 4)
            e("Some(v) => { if t2.send(-v).is_err() { break; } }", 4)
            e("None => break,", 4)
            e("}", 3)
            e("}", 2)
            e("});", 1)
            e("let hc = g.spawn(|| { let r2 = rx2; let mut n = 0; let mut f = 0; for x in r2.into_iter() { n += 1; f = f * 7 % 1000003 + x; } (n, f) });", 1)
            e("{", 1)
            e("let tx1 = tx1;", 2)
            e(f"for i in 0..{n} {{ let _ = tx1.send(i); }}", 2)
            e("}", 1)
            e("let (cnt, fp) = hc.join();", 1)
            e(f"println(f\"{o} pipe {{cnt}} {{fp}}\");", 1)
            e("}")
        elif c == 2:  # receiver drops early (m <= n) or waits on a closed channel (m > n)
            n, m, cap = r.randint(0, 60), r.randint(0, 20), r.randint(1, 6)
            e("{")
            e(f"let (tx, rx): (Sender[i64], Receiver[i64]) = channel({cap});", 1)
            e("let g = TaskGroup.new();", 1)
            e(f"let h = g.spawn(|| {{ let rx = rx; let mut s = 0; for _ in 0..{m} {{ match rx.recv() {{ Some(v) => s += v, None => break }} }} s }});", 1)
            e("let mut ok = 0;", 1)
            e("let mut closed = 0;", 1)
            e("{", 1)
            e("let tx = tx;", 2)
            e(f"for i in 0..{n} {{ match tx.send(i) {{ Ok(_) => ok += 1, Err(_) => closed += 1 }} }}", 2)
            e("}", 1)
            e(f"println(f\"{o} early {{ok + closed}} {{ok >= {min(m, n)}}} {{h.join()}}\");", 1)
            e("}")
        elif c == 3:  # cancellation of parked tasks
            k = r.randint(1, 5)
            fed = [i for i in range(k) if r.random() < 0.4]
            e("{")
            e("let log: Mutex[Vec[i64]] = Mutex.new(Vec.new());", 1)
            e("let (ntx, nrx): (Sender[i64], Receiver[i64]) = channel(1);", 1)
            e(f"let (rtx, rrx): (Sender[i64], Receiver[i64]) = channel({k});", 1)
            e(f"let (dtx, drx): (Sender[i64], Receiver[i64]) = channel({k});", 1)
            e(f"let mut feeds: Vec[Sender[i64]] = Vec.new();", 1)
            e("let mut hs = Vec.new();", 1)
            e("{", 1)
            e("let g = TaskGroup.new();", 2)
            e(f"for id in 0..{k} {{", 2)
            e("let (ftx, frx): (Sender[i64], Receiver[i64]) = channel(1);", 3)
            e("feeds.push(ftx);", 3)
            e("let r = rtx.clone();", 3)
            e("let d = dtx.clone();", 3)
            e("hs.push(g.spawn(|| {", 3)
            e("let _t = Tk { id: id, log: ref log };", 4)
            e("defer log.lock().value.push(id);  // a locking defer: cleanup waits are not cancel points (B-2026-12-03-64)", 4)
            e("let _ = r.send(id);", 4)
            e("let v = match frx.recv() { Some(x) => x, None => -1 };", 4)
            e("let _ = d.send(id);", 4)
            e("let w = match nrx.try_recv() { Some(x) => x, None => 0 };" if False else "let w = 0;", 4)
            e("v * 10 + w", 4)
            e("}));", 3)
            e("}", 2)
            e(f"for _ in 0..{k} {{ let _ = rrx.recv(); }}", 2)
            for i in fed:
                e(f"let _ = feeds[{i}].send({i + 1});", 2)
            for _ in fed:
                e("let _ = drx.recv();", 2)
            e("g.cancel();", 2)
            e("}", 1)
            e("let mut res: Vec[String] = Vec.new();", 1)
            e("for h in hs.into_iter() { res.push(match h.try_join() { Ok(v) => f\"ok{v}\", Err(e) => f\"{e}\" }); }", 1)
            e("let mut logged = log.lock().value.clone();", 1)
            e("logged.sort();", 1)
            e(f"println(f\"{o} cancel {{res}} {{logged}}\");", 1)
            e("let _n = ntx;", 1)
            e("}")
        elif c == 4:  # isolating group, some tasks panic
            k = r.randint(1, 5); bad = r.randint(0, 5)
            e("{")
            e("let mut hs = Vec.new();", 1)
            e("{", 1)
            e("let g = TaskGroup.isolating();", 2)
            e(f"for id in 0..{k} {{", 2)
            e(f"hs.push(g.spawn(|| {{ let x = spin({r.randint(0, 200)}) % 1; 100 / (id - {bad} + x) }}));", 3)
            e("}", 2)
            e("}", 1)
            e("let res: Vec[String] = hs.into_iter().map(|h| show(h.join())).collect();", 1)
            e(f"println(f\"{o} iso {{res}}\");", 1)
            e("}")
        elif c == 5:  # mutex counter
            k, n = r.randint(1, 6), r.randint(0, 300)
            e("{")
            e("let m: Mutex[i64] = Mutex.new(0);", 1)
            e("{", 1)
            e("let g = TaskGroup.new();", 2)
            e(f"for p in 0..{k} {{ g.spawn(|| {{ for i in 0..{n} {{ let mut gd = m.lock(); *gd.value += i % (p + 2); }} }}); }}", 2)
            e("}", 1)
            e(f"println(f\"{o} mutex {{m.into_inner()}}\");", 1)
            e("}")
        elif c == 6:  # atomic counter
            k, n = r.randint(1, 6), r.randint(0, 1000)
            e("{")
            e("let a: Atomic[i64] = Atomic.new(0);", 1)
            e("{", 1)
            e("let g = TaskGroup.new();", 2)
            e(f"for p in 0..{k} {{ g.spawn(|| {{ for i in 0..{n} {{ a.fetch_add(i ^ p); }} }}); }}", 2)
            e("}", 1)
            e(f"println(f\"{o} atomic {{a.load()}}\");", 1)
            e("}")
        elif c == 7:  # nested groups, joined in order
            k, j = r.randint(1, 4), r.randint(1, 4)
            e("{")
            e("let g = TaskGroup.new();", 1)
            e("let mut hs = Vec.new();", 1)
            e(f"for a in 0..{k} {{", 1)
            e("hs.push(g.spawn(|| {", 2)
            e("let inner = TaskGroup.new();", 3)
            e(f"let ihs: Vec[TaskHandle[i64]] = (0..{j}).map(|b| inner.spawn(|| spin(a * 100 + b) % 97)).collect();" if False else "let mut ihs = Vec.new();", 3)
            e(f"for b in 0..{j} {{ ihs.push(inner.spawn(|| spin(a * 100 + b) % 97)); }}", 3)
            e("let mut t = 0;", 3)
            e("for h in ihs.into_iter() { t = t * 100 + h.join(); }", 3)
            e("t", 3)
            e("}));", 2)
            e("}", 1)
            e("let res: Vec[i64] = hs.into_iter().map(|h| h.join()).collect();", 1)
            e(f"println(f\"{o} nest {{res}}\");", 1)
            e("}")
        else:         # suspend inside a loop over a channel with break
            n, stop = r.randint(0, 50), r.randint(0, 60)
            e("{")
            e(f"let (tx, rx): (Sender[i64], Receiver[i64]) = channel({r.randint(1, 4)});", 1)
            e("let g = TaskGroup.new();", 1)
            e(f"let h = g.spawn(|| {{ let mut s = 0; for v in rx.into_iter() {{ if v == {stop} {{ break; }} s += v; }} s }});", 1)
            e("{", 1)
            e("let tx = tx;", 2)
            e(f"for i in 0..{n} {{ if tx.send(i).is_err() {{ break; }} }}", 2)
            e("}", 1)
            e(f"println(f\"{o} brk {{h.join()}}\");", 1)
            e("}")

    def program(self):
        self.e("println(\"start\");")
        for _ in range(self.r.randint(2, 6)):
            self.sn(1)
        self.e("println(\"end\");")
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
