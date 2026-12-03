#!/usr/bin/env python3
"""Third generator: gen3.py <seed>. Integer and float arithmetic across all
widths, with values the optimiser can and cannot see (literals vs values read
through an index offset by the runtime argument count), casts (int<->int,
float->int saturating, NaN/inf/-0.0), wrapping/checked/saturating families,
shifts, bit counts, min/max/abs_diff, and loop accumulators. Plain + - * are
used sometimes and may panic on overflow: lanes must then panic alike."""
import random, sys

INTS = {"i8": (-128, 127), "i16": (-32768, 32767), "i32": (-2**31, 2**31 - 1), "i64": (-2**63, 2**63 - 1),
        "u8": (0, 255), "u16": (0, 65535), "u32": (0, 2**32 - 1), "u64": (0, 2**64 - 1)}
BITS = {t: int(t[1:]) for t in INTS}
SIGNED = lambda t: t[0] == "i"
UNS = {"i8": "u8", "i16": "u16", "i32": "u32", "i64": "u64"}


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.vars = []   # (name, type)
        self.lines = []
        self.k = 0

    def e(self, s, ind=1):
        self.lines.append("    " * ind + s)

    def name(self):
        self.k += 1
        return f"v_{self.k}"

    def interesting(self, t):
        lo, hi = INTS[t]
        r = self.r
        c = r.random()
        if c < 0.4:
            return r.choice([lo, hi, 0, 1, lo + 1, hi - 1, -1 if SIGNED(t) else 2, (hi + 1) // 2, (hi + 1) // 2 - 1])
        if c < 0.7:
            return r.randint(-5 if SIGNED(t) else 0, 5)
        return r.randint(lo, hi)

    def lit(self, t, v=None):
        v = self.interesting(t) if v is None else v
        lo, hi = INTS[t]
        if v == lo and SIGNED(t):
            return f"{t}.MIN"
        if v == hi:
            return f"{t}.MAX"
        if v < 0:
            return f"(-{-v}{t})"
        return f"{v}{t}"

    def leaf(self, t):
        r = self.r
        same = [n for n, ty in self.vars if ty == t]
        if same and r.random() < 0.75:
            return r.choice(same)
        if self.vars and r.random() < 0.4:
            n, ty = r.choice(self.vars)
            if ty == "f64":
                return f"({n} as {t})"
            return f"({n} as {t})"
        return self.lit(t)

    def shamt(self):
        r = self.r
        if r.random() < 0.5:
            return f"{r.choice([0, 1, 7, 8, 15, 16, 31, 32, 33, 63, 64, 65, 127])}"
        ints = [n for n, ty in self.vars if ty != "f64"]
        if ints:
            return f"({r.choice(ints)} as u32)"
        return "3"

    def expr(self, t, d=0):
        r = self.r
        if t == "f64":
            return self.fexpr(d)
        if d >= 3 or r.random() < 0.25:
            return self.leaf(t)
        a = lambda: self.expr(t, d + 1)
        c = r.randint(0, 27)
        if c <= 2: return f"{a()}.wrapping_{r.choice(['add', 'sub', 'mul'])}({a()})"
        if c == 3: return f"({a()} {r.choice(['&', '|', '^'])} {a()})"
        if c == 4: return f"{a()}.wrapping_{r.choice(['shl', 'shr'])}({self.shamt()})"
        if c == 5: return f"{a()}.{r.choice(['min', 'max'])}({a()})"
        if c == 6: return f"{a()}.checked_{r.choice(['div', 'rem'])}({a()}).unwrap_or({self.lit(t)})"
        if c == 7: return f"{a()}.saturating_{r.choice(['add', 'sub', 'mul'])}({a()})"
        if c == 8: return f"({a()}.{r.choice(['count_ones', 'leading_zeros', 'trailing_zeros', 'count_zeros'])}() as {t})"
        if c == 9: return f"{a()}.wrapping_neg()"
        if c == 10:
            x, y = a(), a()
            return f"(if {x} {r.choice(['<', '<=', '==', '!=', '>', '>='])} {y} {{ {a()} }} else {{ {a()} }})"
        if c == 11:
            ot = r.choice(list(INTS))
            return f"({self.expr(ot, d + 1)} as {t})"
        if c == 12:
            return f"({self.fexpr(d + 1)} as {t})"
        if c == 13 and not SIGNED(t):
            st = {v: k for k, v in UNS.items()}.get(t)
            if st:
                return f"{self.expr(st, d + 1)}.abs_diff({self.expr(st, d + 1)})"
        if c == 14: return f"({a()} {r.choice(['+', '-', '*'])} {a()})"
        if c == 15: return f"{a()}.checked_{r.choice(['add', 'sub', 'mul'])}({a()}).unwrap_or({self.lit(t)})"
        if c == 16 and SIGNED(t): return f"{a()}.wrapping_abs()"
        if c == 17: return f"{a()}.wrapping_pow({r.randint(0, 9)})"
        if c == 18: return f"{a()}.checked_shl({self.shamt()}).unwrap_or({self.lit(t)})"
        if c == 19: return f"{a()}.checked_div({a()}).map(|q| q.wrapping_add({a()})).unwrap_or({self.lit(t)})"
        if c == 20: return f"({a()} >> {r.randint(0, BITS[t] - 1)})"
        if c == 21: return f"({a()} << {r.randint(0, BITS[t] - 1)})"
        if c == 22:
            x, y = a(), a()
            return f"(if {y} != 0{t} {{ {x}.{r.choice(['rem_euclid', 'div_euclid', 'div_ceil'])}({y}) }} else {{ {self.lit(t)} }})"
        if c == 23:
            x, y = a(), a()
            return f"(if {y} != 0{t} {{ {x} {r.choice(['/', '%'])} {y} }} else {{ {self.lit(t)} }})"
        if c == 24: return f"({a()}.checked_ilog{r.choice(['2', '10'])}().unwrap_or(0) as {t})"
        if c == 25:
            # a NaN's sign and payload are not a property of the program (design.md, F64): mask NaN
            fx = self.fexpr(d + 1)
            return f"((if ({fx}).is_nan() {{ 0.5 }} else {{ {fx} }}).to_bits() as {t})"
        if c == 26: return f"(({self.fexpr(d + 1)} as f32) as {t})"
        if c == 27: return f"{a()}.overflowing_{r.choice(['add', 'sub', 'mul'])}({a()}).0"
        return self.leaf(t)

    def fexpr(self, d=0):
        r = self.r
        fl = [n for n, ty in self.vars if ty == "f64"]
        if d >= 3 or r.random() < 0.3:
            if fl and r.random() < 0.7:
                return r.choice(fl)
            if r.random() < 0.3 and self.vars:
                n, ty = r.choice(self.vars)
                return f"({n} as f64)"
            return r.choice(["0.0", "(0.0 - 0.0)", "-0.0", "1.0", "0.5", "1e300", "-1e300", "2147483648.0", "-2147483649.0",
                             "9.3e18", "-9.3e18", "255.5", "-1.5", "4294967296.0", "1.8446744073709552e19", "0.1", "3.0"])
        a = lambda: self.fexpr(d + 1)
        c = r.randint(0, 9)
        if c <= 2: return f"({a()} {r.choice(['+', '-', '*', '/'])} {a()})"
        if c == 3: return f"{a()}.{r.choice(['floor', 'ceil', 'trunc', 'round', 'abs', 'sqrt'])}()"
        if c == 4: return f"{a()}.{r.choice(['min', 'max'])}({a()})"
        if c == 5: return f"(if {a()} {r.choice(['<', '==', '>', '!='])} {a()} {{ {a()} }} else {{ {a()} }})"
        if c == 6: return f"({a()} * {a()} + {a()})"
        if c == 7: return f"((({a()} as f32) {r.choice(['+', '-', '*', '/'])} ({a()} as f32)) as f64)"
        if c == 8: return f"{a()}.{r.choice(['rem_euclid', 'div_euclid'])}({a()})"
        return f"({a()} % {a()})"

    def program(self):
        r = self.r
        self.e("let z = (env.args().len() as i64) - 1;")
        # opaque seeds: values the optimiser cannot see
        types = list(INTS)
        for t in r.sample(types, r.randint(3, 6)):
            n = self.name(); vals = [self.lit(t) for _ in range(3)]
            self.e(f"let {n}_src: Vec[{t}] = [{', '.join(vals)}];")
            self.e(f"let {n}: {t} = {n}_src[z + {r.randint(0, 2)}];")
            self.vars.append((n, t))
        n = self.name()
        self.e(f"let {n}_src: Vec[f64] = [{self.fexpr(3)}, {self.fexpr(3)}];")
        self.e(f"let {n}: f64 = {n}_src[z + {r.randint(0, 1)}];")
        self.vars.append((n, "f64"))
        for _ in range(r.randint(8, 20)):
            t = r.choice(types + ["f64"])
            n = self.name()
            if r.random() < 0.15 and t != "f64":
                k = r.randint(1, 40)
                self.e(f"let mut {n}: {t} = {self.expr(t)};")
                self.vars.append((n, t))
                self.e(f"for kk in 0..({k} + z) {{")
                self.vars.append(("(kk as " + t + ")", t))
                self.e(f"{n} = {self.expr(t)};", 2)
                self.vars.pop()
                self.e("}")
            else:
                self.e(f"let {n}: {t} = {self.expr(t)};")
                self.vars.append((n, t))
            self.e(f"println(f\"{n}={{{n}}}\");")
        return "fn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
