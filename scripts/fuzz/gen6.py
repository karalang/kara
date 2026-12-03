#!/usr/bin/env python3
"""Sixth generator: gen6.py <seed>. Loops shaped for automatic parallelism:
associative reductions (+, wrapping, bitwise, min, max, f64 +), disjoint
indexed writes (flat and nested, `out[i * k + c]`), early exits, statement
groups of pure calls, loops that must stay in order (prefix sums, indirect
writes), panics inside a candidate loop, and TaskGroup workers over chunks
joined in order. Data is opaque (read through the runtime argument count).
Nothing prints inside a loop, so the cost gate is the only thing deciding."""
import random, sys

PRELUDE = """import std.sync.TaskGroup;

fn mix(x: i64, k: i64) -> i64 { (x * 31 + k * 17) % 1009 - 504 }
fn work_sum(v: Vec[i64], k: i64) -> i64 {
    let mut s = 0;
    for i in 0..v.len() { s += mix(v[i], k); }
    s
}
fn work_xor(v: Vec[i64], k: i64) -> i64 {
    let mut s = 0;
    for i in 0..v.len() { s = s ^ (v[i] * k + i); }
    s
}
fn work_max(v: Vec[i64], k: i64) -> i64 {
    let mut s = i64.MIN;
    for i in 0..v.len() { s = max(s, mix(v[i], k)); }
    s
}
fn chunk_sum(v: own Vec[i64], lo: i64, hi: i64) -> i64 {
    let mut s = 0;
    for i in lo..hi { s += v[i] * (i % 7); }
    s
}
fn checksum(v: Vec[i64]) -> i64 {
    let mut h = 7;
    for x in v.iter() { h = h.wrapping_mul(1000003).wrapping_add(x); }
    h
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

    def elem(self, d, i):
        r = self.r
        return r.choice([f"{d}[{i}]", f"mix({d}[{i}], {r.randint(0, 9)})", f"({d}[{i}] % {r.randint(2, 50)})",
                         f"({d}[{i}] * {i} % 97)", f"({d}[{i}] ^ {i})"])

    def shape(self, d):
        r = self.r
        n = f"{d}.len()"
        i = self.nm("i")
        c = r.randint(0, 11)
        o = self.nm("o")
        if c <= 2:   # reduction
            op = r.choice(["+", "^", "|", "&", "min", "max", "wadd", "wmul", "+", "*small"])
            init = {"&": "-1", "min": "i64.MAX", "max": "i64.MIN", "wmul": "1", "*small": "1"}.get(op, str(r.randint(0, 5)))
            self.e(f"let mut {o}: i64 = {init};")
            self.e(f"for {i} in 0..{n} {{")
            x = self.elem(d, i)
            if op in ("+", "^", "|", "&"): self.e(f"{o} = {o} {op} {x};", 2)
            elif op in ("min", "max"): self.e(f"{o} = {op}({o}, {x});", 2)
            elif op == "wadd": self.e(f"{o} = {o}.wrapping_add({x});", 2)
            elif op == "wmul": self.e(f"{o} = {o}.wrapping_mul({x} | 1);", 2)
            else: self.e(f"{o} = ({o} * (({x}) % 3 + 1)) % 1000000007;", 2)
            self.e("}")
            self.e(f"println(f\"{o}={{{o}}}\");")
        elif c <= 4:   # disjoint writes
            k = r.randint(1, 4)
            self.e(f"let mut {o}: Vec[i64] = Vec.filled({n} * {k}, 0);")
            self.e(f"for {i} in 0..{n} {{")
            if k == 1:
                self.e(f"{o}[{i}] = {self.elem(d, i)} + {r.randint(0, 9)};", 2)
            else:
                cc = self.nm("c")
                self.e(f"for {cc} in 0..{k} {{ {o}[{i} * {k} + {cc}] = {self.elem(d, i)} * ({cc} + 1); }}", 2)
            self.e("}")
            self.e(f"println(f\"{o}={{checksum({o})}}\");")
        elif c == 5:   # early exit
            t = r.randint(-500, 500)
            self.e(f"let mut {o}: i64 = -1;")
            self.e(f"for {i} in 0..{n} {{ if mix({d}[{i}], 3) {r.choice(['==', '>', '<'])} {t} {{ {o} = {i}; break; }} }}")
            self.e(f"println(f\"{o}={{{o}}}\");")
        elif c == 6:   # statement group
            a, b, cc = self.nm("ga"), self.nm("gb"), self.nm("gc")
            self.e(f"let {a} = work_sum({d}, {r.randint(0, 9)});")
            self.e(f"let {b} = work_xor({d}, {r.randint(0, 9)});")
            self.e(f"let {cc} = work_max({d}, {r.randint(0, 9)});")
            self.e(f"println(f\"{o}={{{a}}} {{{b}}} {{{cc}}}\");")
        elif c == 7:   # must stay in order
            self.e(f"let mut {o}: Vec[i64] = Vec.filled({n} + 1, 0);")
            if r.random() < 0.5:
                self.e(f"for {i} in 0..{n} {{ {o}[{i} + 1] = {o}[{i}].wrapping_add({self.elem(d, i)}); }}")
            else:
                self.e(f"for {i} in 0..{n} {{ let j = ({i} * {r.choice([3, 7, 2])}) % ({n} + 1); {o}[j] = {o}[j] * 3 + {i}; }}")
            self.e(f"println(f\"{o}={{checksum({o})}}\");")
        elif c == 8:   # panic inside a candidate loop (or not)
            t = r.randint(-504, 504)
            self.e(f"let mut {o}: i64 = 0;")
            self.e(f"for {i} in 0..{n} {{ {o} += 100000 / (mix({d}[{i}], 1) - ({t})); }}")
            self.e(f"println(f\"{o}={{{o}}}\");")
        elif c == 9:   # float reduction: order must hold
            self.e(f"let mut {o}: f64 = 0.0;")
            self.e(f"for {i} in 0..{n} {{ {o} += ({d}[{i}] as f64) * 0.1 + 1e-7 * ({i} as f64); }}")
            self.e(f"println(f\"{o}={{{o}}}\");")
        elif c == 10:  # nested reduction
            j = self.nm("j")
            m = r.randint(2, 40)
            self.e(f"let mut {o}: i64 = 0;")
            self.e(f"for {i} in 0..{n} {{ for {j} in 0..{m} {{ {o} += ({d}[{i}] * {j}) % 13; }} }}")
            self.e(f"println(f\"{o}={{{o}}}\");")
        else:          # tasks over chunks, joined in order
            parts = r.randint(2, 5)
            hs = self.nm("hs"); g = self.nm("tg")
            self.e(f"let {g} = TaskGroup.new();")
            self.e(f"let mut {hs} = Vec.new();")
            self.e(f"for p in 0..{parts} {{")
            self.e(f"let lo = {n} * p / {parts};", 2)
            self.e(f"let hi = {n} * (p + 1) / {parts};", 2)
            self.e(f"let cp: Vec[i64] = {d}.iter().map(|x| x).collect();", 2)
            self.e(f"{hs}.push({g}.spawn(|| chunk_sum(cp, lo, hi)));", 2)
            self.e("}")
            self.e(f"let mut {o}: i64 = 0;")
            self.e(f"for h in {hs}.into_iter() {{ {o} = {o} * 3 + h.join(); }}")
            self.e(f"println(f\"{o}={{{o}}}\");")

    def program(self):
        r = self.r
        self.e("let z = (env.args().len() as i64) - 1;")
        ds = []
        for _ in range(r.randint(1, 2)):
            d = self.nm("d")
            n = r.choice([0, 1, 7, 64, 1000, 5000, 50000, 200000])
            self.e(f"let {d}: Vec[i64] = (0..{n} + z).map(|x| (x * {r.choice([7919, 104729, 31])} + {r.randint(0, 99)}) % {r.randint(50, 5000)} - {r.randint(0, 2500)}).collect();")
            ds.append(d)
        for _ in range(r.randint(3, 8)):
            self.shape(r.choice(ds))
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
