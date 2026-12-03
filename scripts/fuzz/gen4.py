#!/usr/bin/env python3
"""Fourth generator: gen4.py <seed>. Iterator pipelines over opaque Vec[i64]
data (read through an index offset by the runtime argument count): random
chains of map/filter/enumerate/zip/chain/skip/take/step_by/take_while/
skip_while/flat_map/rev/scan, ending in a sink (sum, count, min, max, fold,
any, all, position, last, nth, collect), also inside loops that mutate the
data between passes. Values stay small, maps wrap, so no lane should panic."""
import random, sys


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.lines = []
        self.k = 0
        self.vecs = []

    def e(self, s, ind=1):
        self.lines.append("    " * ind + s)

    def nm(self, p):
        self.k += 1
        return f"{p}_{self.k}"

    def src(self, depth=0):
        r = self.r
        c = r.randint(0, 5)
        v = r.choice(self.vecs)
        if c == 5: return f"(0..{r.choice([1000, 5000, 100000])} + z).map(|x| (x * {r.choice([7919, 31, 1000003])}) % {r.randint(50, 2000)} - {r.randint(0, 1000)})"
        if c == 0: return f"{v}.iter().map(|x| x)"
        if c == 1: return f"(0..{r.randint(0, 40)} + z)"
        if c == 2: return f"{v}.iter().rev().map(|x| x)"
        if c == 3: return f"({r.randint(-20, 0)}..{r.randint(0, 30)}).rev()"
        return f"{v}.iter().map(|x| x).step_by({r.randint(1, 4)})"

    def chain(self, depth=0):
        r = self.r
        s = self.src(depth)
        for _ in range(r.randint(0, 5)):
            c = r.randint(0, 13)
            k = r.randint(1, 7)
            if c == 0: s += f".map(|x| x.wrapping_mul({r.randint(-5, 5)}).wrapping_add({r.randint(-9, 9)}))"
            elif c == 1: s += f".filter(|x| x % {k + 1} {r.choice(['==', '!='])} {r.randint(0, k)})"
            elif c == 2: s += f".skip({r.randint(0, 6)})"
            elif c == 3: s += f".take({r.randint(0, 12)})"
            elif c == 4: s += f".step_by({k})"
            elif c == 5: s += f".take_while(|x| x {r.choice(['<', '>', '!='])} {r.randint(-50, 50)})"
            elif c == 6: s += f".skip_while(|x| x {r.choice(['<', '>', '!='])} {r.randint(-50, 50)})"
            elif c == 7: s += f".enumerate().map(|(i, x)| x.wrapping_mul(i + {r.randint(0, 3)}))"
            elif c == 8 and depth < 1: s += f".zip({self.chain(depth + 1)}).map(|(a, b)| a.wrapping_sub(b))"
            elif c == 9 and depth < 1: s += f".chain({self.chain(depth + 1)})"
            elif c == 10: s += f".flat_map(|x| 0..(x.rem_euclid({k})))"
            elif c == 11: s += ".scan(0, |acc, x| { let acc = acc.wrapping_add(x); Some((acc, acc)) })"
            elif c == 12: s += f".filter_map(|x| if x % {k + 1} == 0 {{ None }} else {{ Some(x.wrapping_neg()) }})"
            elif c == 13: s += f".inspect(|x| {{ cnt_{self.k} += 0; }})" if False else ".map(|x| x)"
        return s

    def sink(self):
        r = self.r
        ch = self.chain()
        c = r.randint(0, 11)
        if c == 0: return f"{ch}.sum()", "i64"
        if c == 1: return f"{ch}.count()", "i64"
        if c == 2: return f"{ch}.min().unwrap_or(-1)", "i64"
        if c == 3: return f"{ch}.max().unwrap_or(-1)", "i64"
        if c == 4: return f"{ch}.fold({r.randint(0, 9)}, |a, x| a.wrapping_mul(31).wrapping_add(x))", "i64"
        if c == 5: return f"{ch}.any(|x| x == {r.randint(-10, 10)})", "bool"
        if c == 6: return f"{ch}.all(|x| x > {r.randint(-60, 0)})", "bool"
        if c == 7: return f"{ch}.position(|x| x % {r.randint(2, 5)} == 0).unwrap_or(99)", "i64"
        if c == 8: return f"{ch}.last().unwrap_or(-7)", "i64"
        if c == 9: return f"{ch}.nth({r.randint(0, 8)}).unwrap_or(-8)", "i64"
        if c == 10: return f"{ch}.collect()", "Vec[i64]"
        return f"{ch}.reduce(|a, b| a.wrapping_add(b.wrapping_mul(3))).unwrap_or(-9)", "i64"

    def program(self):
        r = self.r
        self.e("let z = (env.args().len() as i64) - 1;")
        for _ in range(r.randint(2, 4)):
            v = self.nm("v"); n = r.randint(0, 30)
            vals = ", ".join(str(r.choice([r.randint(-60, 60), r.randint(-1000, 1000), 0, 1, -1])) for _ in range(n))
            self.e(f"let {v}_src: Vec[i64] = [{vals}];")
            self.e(f"let mut {v}: Vec[i64] = {v}_src.iter().skip(z as i64).map(|x| x).collect();")
            self.vecs.append(v)
        for _ in range(r.randint(4, 12)):
            if r.random() < 0.25:
                it = self.nm("it"); v = r.choice(self.vecs)
                self.e(f"for {it} in 0..{r.randint(1, 4)} {{")
                ex, ty = self.sink()
                o = self.nm("o")
                self.e(f"let {o}: {ty} = {ex};", 2)
                self.e(f"println(f\"{o}={{{o}}}\");", 2)
                self.e(f"{v}.push({it} * {r.randint(-9, 9)});", 2)
                if r.random() < 0.5:
                    self.e(f"{v}.reverse();", 2)
                self.e("}")
            else:
                ex, ty = self.sink()
                o = self.nm("o")
                self.e(f"let {o}: {ty} = {ex};")
                self.e(f"println(f\"{o}={{{o}}}\");")
        return "fn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
