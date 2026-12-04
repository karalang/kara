#!/usr/bin/env python3
"""Tenth generator: gen10.py <seed>. Shared values: `shared struct` graphs
with strong `next` and `kids` edges kept acyclic (a strong edge only runs
from an older node to a newer one) and `weak` back edges in any direction,
handles copied between locals, Vecs and Map/SortedMap entries, closures that
capture handles and outlive the block, weak locals that outlive or not, and a
`shared enum` tree. Every node prints mk<id> when made and d<id> when its last
strong holder goes, so the balance oracle checks each is freed exactly once;
the ASan lane adds LeakSanitizer. Half the weak stores go in place through an
index into `kids` (`a.kids[i].back = b`), refused until B-2026-12-03-69 was fixed."""
import random, sys

PRELUDE = """shared struct N {
    id: i64,
    mut next: Option[N],
    mut back: weak N,
    mut kids: Vec[N],
}
impl Drop for N { fn drop(mut ref self) { println(f"d{self.id}"); } }
shared enum T { Leaf(i64), Br(T, T) }
fn nn(i: i64) -> N { println(f"mk{i}"); N { id: i, next: None, back: None, kids: Vec.new() } }
fn back_id(n: N) -> i64 { match n.back { Some(b) => b.id, None => -1 } }
fn next_id(n: N) -> i64 { match n.next { Some(b) => b.id, None => -1 } }
fn chain_len(n: N) -> i64 {
    let mut c = 1;
    let mut cur = n.next;
    while let Some(x) = cur { c += 1; cur = x.next; }
    c
}
fn kid_sum(n: N) -> i64 {
    let mut s = n.id;
    for k in n.kids.iter() { s += kid_sum(k); }
    s
}
fn make(n: own N) -> Fn(i64) -> i64 { |k: i64| n.id * 10 + k }
fn tsum(t: T) -> i64 { match t { T.Leaf(v) => v, T.Br(a, b) => tsum(a) + tsum(b) } }
"""


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.lines = []
        self.v = 0
        self.n = 0

    def e(self, ind, s):
        self.lines.append("    " * ind + s)

    def nm(self, p):
        self.v += 1
        return f"{p}_{self.v}"

    def block(self, ind, env, depth):
        """env: list of (name, kind, order) visible; kind N (order = creation index), VN (Vec[N]), M (Map), SM, F, W, T."""
        r = self.r
        scope = []
        for _ in range(r.randint(2, 9)):
            vis = env + scope
            ns = [x for x in vis if x[1] == "N"]
            c = r.randint(0, 19)
            if c <= 3 or not ns:
                self.n += 1
                v = self.nm("n")
                self.e(ind, f"let {v} = nn({self.n});")
                scope.append((v, "N", self.n))
            elif c == 4 and len(ns) >= 2:
                a, b = sorted(r.sample(ns, 2), key=lambda x: x[2])
                if a[2] != b[2]:
                    self.e(ind, f"{a[0]}.next = Some({b[0]});")
            elif c == 5:
                a = r.choice(ns); self.e(ind, f"{a[0]}.next = None;")
            elif c == 6 and len(ns) >= 2:
                a, b = sorted(r.sample(ns, 2), key=lambda x: x[2])
                if a[2] != b[2]:
                    self.e(ind, f"{a[0]}.kids.push({b[0]});")
            elif c == 7:
                a = r.choice(ns); self.e(ind, f"if let Some(k) = {a[0]}.kids.pop() {{ println(f\"pop {{k.id}} {{back_id(k)}}\"); }}")
            elif c == 8:
                a, b = r.choice(ns), r.choice(ns)
                if r.random() < 0.5:
                    i = r.randint(0, 2)  # in place, through an index (B-2026-12-03-69, fixed 75a3daefab)
                    self.e(ind, f"if {b[0]}.kids.len() > {i} {{ {b[0]}.kids[{i}].back = {a[0]}; }}")
                else:
                    self.e(ind, f"{b[0]}.back = {a[0]};")
            elif c == 9:
                a = r.choice(ns)
                self.e(ind, f"println(f\"{a[0]} {{back_id({a[0]})}} {{next_id({a[0]})}} {{chain_len({a[0]})}} {{kid_sum({a[0]})}} {{{a[0]}.kids.len()}}\");")
            elif c == 10:
                w = self.nm("w")
                if r.random() < 0.4:
                    self.n += 1
                    self.e(ind, f"let {w}: weak N = nn({self.n});")
                else:
                    self.e(ind, f"let {w}: weak N = {r.choice(ns)[0]};")
                scope.append((w, "W", 0))
            elif c == 11:
                ws = [x for x in vis if x[1] == "W"]
                if ws:
                    w = r.choice(ws)[0]
                    self.e(ind, f"match {w} {{ Some(x) => println(f\"w {{x.id}}\"), None => println(\"w gone\") }}")
            elif c == 12:
                f = self.nm("f")
                self.e(ind, f"let {f} = make({r.choice(ns)[0]});")
                scope.append((f, "F", 0))
            elif c == 13:
                fs = [x for x in vis if x[1] == "F"]
                if fs: self.e(ind, f"println({r.choice(fs)[0]}({r.randint(0, 9)}));")
            elif c == 14:
                ms = [x for x in vis if x[1] in ("M", "SM")]
                if not ms or r.random() < 0.4:
                    m = self.nm("m"); ty = r.choice(["Map", "SortedMap"])
                    self.e(ind, f"let mut {m}: {ty}[i64, N] = {ty}.new();")
                    scope.append((m, "M" if ty == "Map" else "SM", 0))
                else:
                    m = r.choice(ms)[0]
                    if r.random() < 0.6:
                        self.e(ind, f"{m}.insert({r.randint(0, 3)}, {r.choice(ns)[0]});")
                    else:
                        self.e(ind, f"if let Some(x) = {m}.remove({r.randint(0, 3)}) {{ println(f\"mrm {{x.id}}\"); }}")
            elif c == 15:
                vs = [x for x in vis if x[1] == "VN"]
                if not vs or r.random() < 0.4:
                    v = self.nm("vn")
                    self.e(ind, f"let mut {v}: Vec[N] = [{', '.join(x[0] for x in r.sample(ns, min(len(ns), r.randint(0, 3))))}];")
                    scope.append((v, "VN", 0))
                else:
                    v = r.choice(vs)[0]
                    c2 = r.randint(0, 3)
                    if c2 == 0: self.e(ind, f"{v}.push({r.choice(ns)[0]});")
                    elif c2 == 1: self.e(ind, f"{v}.clear();")
                    elif c2 == 2: self.e(ind, f"{v}.truncate({r.randint(0, 2)});")
                    else: self.e(ind, f"for x in {v}.iter() {{ println(f\"vn {{x.id}} {{back_id(x)}}\"); }}")
            elif c == 16:
                a = r.choice(ns); y = self.nm("cp")
                self.e(ind, f"let {y} = {a[0]};")
                scope.append((y, "N", a[2]))
            elif c == 17:
                t = self.nm("t")
                self.e(ind, f"let {t} = T.Br(T.Leaf({r.randint(0, 9)}), T.Br(T.Leaf({r.randint(0, 9)}), T.Leaf({r.randint(0, 9)})));")
                self.e(ind, f"let {t}b = {t};")
                self.e(ind, f"println(tsum({t}) + tsum({t}b));")
            elif c == 18 and depth < 3:
                self.e(ind, "{")
                self.block(ind + 1, vis, depth + 1)
                self.e(ind, "}")
                self.e(ind, f"println(\"blk{self.v}\");")
            elif c == 19 and depth < 3:
                it = self.nm("it")
                self.e(ind, f"for {it} in 0..{r.randint(1, 3)} {{")
                self.block(ind + 1, vis, depth + 1)
                self.e(ind, "}")
        # empty hash maps in key order so their end-of-scope drop order does not depend on the hash
        for name, kind, _ in scope:
            if kind == "M":
                self.e(ind, f"for kk in 0..4 {{ if let Some(x) = {name}.remove(kk) {{ println(f\"mr {{x.id}}\"); }} }}")

    def program(self):
        self.e(1, "println(\"start\");")
        self.block(1, [], 0)
        self.e(1, "println(\"end\");")
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
