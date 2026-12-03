#!/usr/bin/env python3
"""Eighth generator: gen8.py <seed>. Pattern matching: nested enums and
structs, guards over bound values, `@` bindings with ranges, constant
patterns (module int and char consts), slice patterns with a rest, or-patterns
that bind the same name in every alternative, and matches on a `ref` scrutinee
beside matches that move out of an owned one (partial moves). Every R prints
mk<id> when made and d<id> when dropped, so the harness's balance oracle sees
a partial move that drops twice or never."""
import random, sys

PRELUDE = """struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f"d{self.id}"); } }
enum Inner { Leaf(i64), Box2(R, i64), Pair(R, R) }
enum Sh { Dot, One(R), Two(R, R), Nest(Inner), Rec { a: R, n: i64 }, Opt(Option[R]) }
struct Wr { s: Sh, tag: i64, extra: R }
const LIM: i64 = 3;
const NEG: i64 = -2;
const CH: char = 'q';
fn mk(i: i64) -> R { println(f"mk{i}"); R { id: i } }
fn see(x: R) -> i64 { x.id }
fn take(x: own R) -> i64 { println(f"take{x.id}"); x.id }
"""

# arms over Sh, each (pattern, body, binds-moved). Bodies use bound names.
SH_ARMS = [
    ("Sh.Dot", 'println("dot")'),
    ("Sh.One(r)", 'println(f"one {take(r)}")'),
    ("Sh.One(r) if r.id % 2 == 0", 'println(f"one-even {see(r)}")'),
    ("Sh.Two(a, b)", 'println(f"two {take(a)} {see(b)}")'),
    ("Sh.Two(a, _)", 'println(f"two-a {take(a)}")'),
    ("Sh.Two(_, b) if b.id > @G@", 'println(f"two-b {take(b)}")'),
    ("Sh.Two(a, b) if a.id < b.id", 'println(f"two-lt {see(a)} {take(b)}")'),
    ("Sh.Nest(Inner.Leaf(LIM))", 'println("leaf-lim")'),
    ("Sh.Nest(Inner.Leaf(k @ 0..=9))", 'println(f"leaf-small {k}")'),
    ("Sh.Nest(Inner.Leaf(NEG))", 'println("leaf-neg")'),
    ("Sh.Nest(Inner.Leaf(k))", 'println(f"leaf {k}")'),
    ("Sh.Nest(Inner.Box2(r, k @ 1..=5))", 'println(f"box-small {take(r)} {k}")'),
    ("Sh.Nest(Inner.Box2(r, _))", 'println(f"box {see(r)}")'),
    ("Sh.Nest(Inner.Pair(a, b)) if a.id + b.id > @G@", 'println(f"pair-big {take(b)} {take(a)}")'),
    ("Sh.Nest(Inner.Pair(a, _))", 'println(f"pair-a {take(a)}")'),
    ("Sh.One(r) | Sh.Nest(Inner.Box2(r, _))", 'println(f"or-r {take(r)}")'),
    ("Sh.Two(r, _) | Sh.Nest(Inner.Pair(_, r))", 'println(f"or-two {see(r)}")'),
    ("Sh.Rec { a, n: LIM }", 'println(f"rec-lim {take(a)}")'),
    ("Sh.Rec { a, n } if n > @G@", 'println(f"rec-big {see(a)} {n}")'),
    ("Sh.Rec { a: _, n }", 'println(f"rec {n}")'),
    ("Sh.Opt(Some(r))", 'println(f"opt {take(r)}")'),
    ("Sh.Opt(Some(r)) if r.id % 3 == 0", 'println(f"opt3 {see(r)}")'),
    ("Sh.Opt(None)", 'println("opt-none")'),
    ("Sh.Nest(_) | Sh.Dot", 'println("nest-or-dot")'),
]
# arms safe on a `ref` scrutinee (no moves: bodies only read)
REF_BODY = lambda body: body.replace("take(", "see(")


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.lines = []
        self.n = 0
        self.v = 0

    def e(self, ind, s):
        self.lines.append("    " * ind + s)

    def nm(self, p):
        self.v += 1
        return f"{p}_{self.v}"

    def rid(self, lv):
        self.n += 1
        b = self.n * 100
        return f"{b} + {lv[0]}" if lv else str(b)

    def sh(self, lv, d=0):
        r = self.r
        c = r.randint(0, 6)
        I = lambda: f"mk({self.rid(lv)})"
        if c == 0: return "Sh.Dot"
        if c == 1: return f"Sh.One({I()})"
        if c == 2: return f"Sh.Two({I()}, {I()})"
        if c == 3:
            k = r.randint(0, 2)
            return ["Sh.Nest(Inner.Leaf(%d))" % r.choice([3, -2, 0, 5, 12, -7]),
                    f"Sh.Nest(Inner.Box2({I()}, {r.randint(0, 7)}))",
                    f"Sh.Nest(Inner.Pair({I()}, {I()}))"][k]
        if c == 4: return f"Sh.Rec {{ a: {I()}, n: {r.choice([3, 0, 9, -1])} }}"
        if c == 5: return f"Sh.Opt(Some({I()}))"
        return "Sh.Opt(None)"

    def arms(self, ref):
        r = self.r
        picks = r.sample(SH_ARMS, r.randint(1, 7))
        out = []
        for p, b in picks:
            g = str(r.randint(0, 400))
            p = p.replace("@G@", g)
            out.append((p, REF_BODY(b) if ref else b))
        out.append(("_", 'println("rest")'))
        return out

    def sn(self, ind, lv):
        r = self.r
        k = r.choice(["own", "own", "ref", "tmp", "wr", "tuple", "slice", "int", "char", "iflet", "nest"])
        if k in ("own", "ref", "tmp"):
            s = self.nm("s")
            if k != "tmp":
                self.e(ind, f"let {s} = {self.sh(lv)};")
            scrut = {"own": s, "ref": f"ref {s}", "tmp": self.sh(lv)}[k]
            self.e(ind, f"match {scrut} {{")
            for p, b in self.arms(k == "ref"):
                self.e(ind + 1, f"{p} => {b},")
            self.e(ind, "}")
            if k == "ref" and r.random() < 0.5:
                self.e(ind, f"if let Sh.One(q) = {s} {{ println(f\"after {{take(q)}}\"); }}")
        elif k == "wr":
            w = self.nm("w")
            self.e(ind, f"let {w} = Wr {{ s: {self.sh(lv)}, tag: {r.randint(0, 5)}, extra: mk({self.rid(lv)}) }};")
            c = r.randint(0, 2)
            if c == 0:
                self.e(ind, f"match {w}.s {{")
                for p, b in self.arms(False):
                    self.e(ind + 1, f"{p} => {b},")
                self.e(ind, "}")
                self.e(ind, f"println(f\"wx {{see({w}.extra)}}\");")
            elif c == 1:
                self.e(ind, f"let Wr {{ s, tag, extra }} = {w};")
                self.e(ind, f"if tag > {r.randint(0, 5)} {{ println(f\"wt {{take(extra)}}\"); }}")
                self.e(ind, "match s { Sh.One(q) => println(f\"ws {see(q)}\"), _ => println(\"ws-\") }")
            else:
                self.e(ind, f"match {w} {{ Wr {{ s: Sh.Two(a, _), tag: t @ 0..=2, extra }} => println(f\"wm {{take(a)}} {{t}} {{see(extra)}}\"), Wr {{ extra, .. }} => println(f\"wo {{take(extra)}}\") }}")
        elif k == "tuple":
            a, b = self.sh(lv), self.sh(lv)
            self.e(ind, f"match ({a}, {b}) {{")
            self.e(ind + 1, "(Sh.One(x), Sh.One(y)) => println(f\"tt {take(x)} {see(y)}\"),")
            self.e(ind + 1, "(Sh.Two(x, _), _) | (_, Sh.Two(x, _)) => println(f\"t2 {take(x)}\"),")
            self.e(ind + 1, f"(Sh.Rec {{ a, n }}, other) if n != {r.randint(0, 9)} => {{ println(f\"tr {{see(a)}}\"); match other {{ Sh.Opt(Some(z)) => println(f\"to {{take(z)}}\"), _ => {{}} }} }}")
            self.e(ind + 1, "_ => println(\"t-\"),")
            self.e(ind, "}")
        elif k == "slice":
            v = self.nm("sv"); n = r.randint(0, 6)
            self.e(ind, f"let {v}: Vec[i64] = [{', '.join(str(r.randint(-3, 9)) for _ in range(n))}];")
            self.e(ind, f"match {v}.as_slice() {{")
            pats = r.sample([("[]", '"e"'), ("[x]", 'f"1 {x}"'), ("[LIM, ..]", '"lim.."'), ("[.., LIM]", '"..lim"'),
                             ("[a, b]", 'f"2 {a + b}"'), ("[a, .., z] if a < z", 'f"az {a} {z}"'),
("[a, b, .., c]", 'f"abc {a}{b}{c}"'),
                             ("[0 | 1, ..]", '"01.."'), ("[k @ 2..=4, ..]", 'f"k {k}"')], r.randint(1, 5))
            for p, b in pats:
                self.e(ind + 1, f"{p} => println({b}),")
            self.e(ind + 1, "_ => println(\"s-\"),")
            self.e(ind, "}")
        elif k == "int":
            x = r.choice(["3", "-2", "0", "7", "15", "-100"]) if not lv else f"{lv[0]} * {r.randint(1, 5)} - 2"
            self.e(ind, f"match {x} {{ LIM => println(\"i-lim\"), NEG => println(\"i-neg\"), k @ 0..=2 => println(f\"i-small {{k}}\"), 4 | 5 | 6 => println(\"i-mid\"), k if k < 0 => println(f\"i-neg {{k}}\"), _ => println(\"i-\") }}")
        elif k == "char":
            c = r.choice(["'q'", "'a'", "'z'", "'é'", "'Q'", "'5'"])
            self.e(ind, f"match {c} {{ CH => println(\"c-ch\"), 'a'..='m' => println(\"c-am\"), 'A'..='Z' | '0'..='9' => println(\"c-up\"), c => println(f\"c {{c}}\") }}")
        elif k == "iflet":
            s = self.nm("s")
            self.e(ind, f"let {s} = {self.sh(lv)};")
            self.e(ind, f"if let Sh.Two(a, b) = {s} {{ println(f\"il {{take(b)}} {{see(a)}}\"); }} else {{ println(\"il-\"); }}")
        elif k == "nest":
            if lv:
                return self.sn(ind, lv)
            it = self.nm("it")
            self.e(ind, f"for {it} in 0..{r.randint(1, 3)} {{")
            for _ in range(r.randint(1, 3)):
                self.sn(ind + 1, [it])
            self.e(ind, "}")

    def program(self):
        self.e(1, "println(\"start\");")
        for _ in range(self.r.randint(3, 9)):
            self.sn(1, [])
        self.e(1, "println(\"end\");")
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
