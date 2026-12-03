#!/usr/bin/env python3
"""Second generator: gen2.py <seed>. Composes self-contained parametric
snippets (each known to check) under random loops and conditions, so the
control flow around each drop varies: loop-carried moves, Result/? with
defer/errdefer, shared handles, Option fields, partial moves, escaping
closures, while-let, labeled blocks, early return from loops, Map/SortedMap
overwrite and remove, Vec index assignment, guards over moved bindings.
Every R and S prints d<id> / dS<id> when dropped."""
import random, sys

PRELUDE = """struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f"d{self.id}"); } }
shared struct S { id: i64 }
impl Drop for S { fn drop(mut ref self) { println(f"dS{self.id}"); } }
struct Holder { slot: Option[R], other: R }
enum E { Zero, One(R), Two(R, R) }
fn mk(i: i64) -> R { println(f"mk{i}"); R { id: i } }
fn see(x: R) -> i64 { x.id }
fn take(x: own R) -> i64 { println(f"take{x.id}"); x.id }
fn chk(r: own R, ok: bool, tag: i64) -> Result[R, String] {
    errdefer println(f"ed{tag}");
    defer println(f"df{tag}");
    let t = mk(tag);
    if ok { Ok(r) } else { Err(f"e{see(t)}") }
}
fn chain(a: own R, b: own R, f1: bool, f2: bool, tag: i64) -> Result[i64, String] {
    errdefer println(f"edc{tag}");
    let x = chk(a, f1, tag * 10 + 1)?;
    let y = chk(b, f2, tag * 10 + 2)?;
    Ok(x.id + y.id)
}
fn find(v: own Vec[R], k: i64) -> Option[R] {
    for r in v.into_iter() {
        if r.id % k == 0 { return Some(r); }
        println(f"skip{r.id}");
    }
    None
}
fn make(t: own R) -> Fn(i64) -> i64 {
    |k: i64| see(t) * 10 + k
}
fn pick(a: own R, b: own R, first: bool) -> R {
    if first { return a; }
    b
}
fn opt_take(h: mut ref Holder) -> Option[R] { h.slot.take() }
"""


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.n = 0
        self.lines = []
        self.v = 0

    def rid(self):
        self.n += 1
        return self.n

    def nm(self, p):
        self.v += 1
        return f"{p}_{self.v}"

    def e(self, ind, s):
        self.lines.append("    " * ind + s)

    def ide(self, loopvars):
        """An id expression: unique base, offset by enclosing loop vars."""
        b = self.rid() * 1000
        return " + ".join([str(b)] + [f"{lv} * {10 ** (k + 1)}" for k, lv in enumerate(loopvars)]) if loopvars else str(b)

    def cond(self, loopvars):
        r = self.r
        if loopvars and r.random() < 0.7:
            lv = r.choice(loopvars)
            return f"{lv} % {r.randint(2, 3)} == {r.randint(0, 1)}"
        return r.choice(["true", "false", f"{self.n} % 2 == 0"])

    def snippet(self, ind, lv):
        r = self.r
        k = r.choice(["carry", "chain", "shared", "holder", "tuple", "closure", "whilelet",
                      "label", "find", "map", "smap", "vecidx", "guard", "pick", "contin", "nest", "nest"])
        I = lambda: self.ide(lv)
        if k == "carry":
            c = self.nm("cur"); j = self.nm("j")
            self.e(ind, f"let mut {c} = mk({I()});")
            self.e(ind, f"for {j} in 0..{r.randint(1, 4)} {{")
            self.e(ind + 1, f"if {j} % {r.randint(2, 3)} == {r.randint(0, 1)} {{ println(f\"t{{take({c})}}\"); {c} = mk({I()} + {j}); }} else {{ println(f\"s{{see({c})}}\"); }}")
            if r.random() < 0.4:
                self.e(ind + 1, f"if {j} == {r.randint(0, 3)} {{ break; }}")
            self.e(ind, "}")
        elif k == "chain":
            res = self.nm("res")
            self.e(ind, f"let {res} = chain(mk({I()}), mk({I()}), {self.cond(lv)}, {self.cond(lv)}, {self.rid()});")
            self.e(ind, f"match {res} {{ Ok(v) => println(f\"ok{{v}}\"), Err(m) => println(f\"err{{m}}\") }}")
        elif k == "shared":
            s, h, vv = self.nm("s"), self.nm("h"), self.nm("sv")
            self.e(ind, f"let {s} = S {{ id: {I()} }};")
            self.e(ind, f"let mut {vv}: Vec[S] = Vec.new();")
            self.e(ind, "{")
            self.e(ind + 1, f"let {h} = {s};")
            self.e(ind + 1, f"{vv}.push({h});")
            self.e(ind + 1, f"if {self.cond(lv)} {{ {vv}.push({s}); }}")
            self.e(ind, "}")
            self.e(ind, f"println(f\"sh{{{vv}.len()}}\");")
            if r.random() < 0.5:
                self.e(ind, f"{vv}.clear();"); self.e(ind, "println(\"cleared\");")
        elif k == "holder":
            h = self.nm("hd")
            self.e(ind, f"let mut {h} = Holder {{ slot: Some(mk({I()})), other: mk({I()}) }};")
            ops = r.sample(["none", "some", "take", "other"], r.randint(1, 3))
            for o in ops:
                if o == "none": self.e(ind, f"{h}.slot = None; println(\"hn\");")
                elif o == "some": self.e(ind, f"{h}.slot = Some(mk({I()})); println(\"hs\");")
                elif o == "take": self.e(ind, f"if let Some(q) = opt_take(mut {h}) {{ println(f\"ht{{see(q)}}\"); }}")
                elif o == "other": self.e(ind, f"{h}.other = mk({I()}); println(\"ho\");")
            if r.random() < 0.5:
                q = self.nm("q"); self.e(ind, f"let {q} = {h}.other; println(f\"hq{{see({q})}}\");")
        elif k == "tuple":
            t, x = self.nm("tp"), self.nm("x")
            self.e(ind, f"let {t} = (mk({I()}), mk({I()}), mk({I()}));")
            i = r.randint(0, 2)
            self.e(ind, f"let {x} = {t}.{i};")
            if r.random() < 0.5:
                self.e(ind, f"if {self.cond(lv)} {{ println(f\"tt{{take({x})}}\"); }}")
            self.e(ind, f"println(\"tup\");")
        elif k == "closure":
            g = self.nm("g")
            self.e(ind, f"let {g} = make(mk({I()}));")
            self.e(ind, f"println(f\"cl{{{g}({r.randint(0, 9)})}}\");")
            if r.random() < 0.5:
                g2 = self.nm("g"); self.e(ind, f"let {g2} = {g}; println(f\"cl{{{g2}(1)}}\");")
        elif k == "whilelet":
            vv = self.nm("wv"); n = r.randint(0, 4)
            items = ", ".join(f"mk({I()})" for _ in range(n))
            self.e(ind, f"let mut {vv}: Vec[R] = [{items}];" if n else f"let mut {vv}: Vec[R] = Vec.new();")
            self.e(ind, f"while let Some(w) = {vv}.pop() {{")
            self.e(ind + 1, f"if w.id % {r.randint(2, 5)} == 0 {{ println(\"wb\"); break; }}")
            self.e(ind + 1, f"println(f\"w{{see(w)}}\");")
            self.e(ind, "}")
            self.e(ind, f"println(f\"wl{{{vv}.len()}}\");")
        elif k == "label":
            x = self.nm("lb"); a = self.nm("la")
            self.e(ind, f"let {x} = 'blk: {{")
            self.e(ind + 1, f"let {a} = mk({I()});")
            self.e(ind + 1, f"if {self.cond(lv)} {{ break 'blk see({a}) + 1; }}")
            self.e(ind + 1, f"take({a})")
            self.e(ind, "};")
            self.e(ind, f"println(f\"lb{{{x}}}\");")
        elif k == "find":
            n = r.randint(0, 4); items = ", ".join(f"mk({I()} + {i})" for i in range(n))
            f = self.nm("fd")
            self.e(ind, f"let {f} = find([{items}], {r.randint(2, 4)});" if n else f"let {f} = find(Vec.new(), 2);")
            self.e(ind, f"if let Some(z) = {f} {{ println(f\"f{{see(z)}}\"); }} else {{ println(\"fnone\"); }}")
        elif k in ("map", "smap"):
            ty = "Map" if k == "map" else "SortedMap"
            m = self.nm("m"); keys = r.randint(1, 4)
            self.e(ind, f"let mut {m}: {ty}[i64, R] = {ty}.new();")
            for i in range(keys):
                self.e(ind, f"{m}.insert({r.randint(0, 3)}, mk({I()}));")
            if r.random() < 0.6:
                self.e(ind, f"{m}[{r.randint(0, 3)}] = mk({I()});")
            if r.random() < 0.6:
                self.e(ind, f"if let Some(z) = {m}.remove({r.randint(0, 3)}) {{ println(f\"rm{{see(z)}}\"); }}")
            self.e(ind, f"println(f\"ml{{{m}.len()}}\");")
            if ty == "Map":
                # end-of-scope order of a Map is per-hash; empty it in key order
                self.e(ind, f"for kk in 0..4 {{ if let Some(z) = {m}.remove(kk) {{ println(f\"mr{{see(z)}}\"); }} }}")
        elif k == "vecidx":
            vv = self.nm("vi"); n = r.randint(1, 3)
            self.e(ind, f"let mut {vv}: Vec[R] = [{', '.join(f'mk({I()})' for _ in range(n))}];")
            self.e(ind, f"{vv}[{r.randint(0, n - 1)}] = mk({I()});")
            if r.random() < 0.5:
                self.e(ind, f"let z = {vv}.remove({r.randint(0, n - 1)}); println(f\"vr{{see(z)}}\");")
            self.e(ind, f"println(f\"vi{{{vv}.len()}}\");")
        elif k == "guard":
            ev = self.nm("ev")
            ch = r.randint(0, 2)
            mkE = ["E.Zero", f"E.One(mk({I()}))", f"E.Two(mk({I()}), mk({I()}))"][ch]
            self.e(ind, f"let {ev} = {mkE};")
            self.e(ind, f"match {ev} {{")
            self.e(ind + 1, f"E.Two(a, b) if a.id % 2 == 0 => {{ println(f\"g2{{take(b)}}\"); }}")
            self.e(ind + 1, f"E.Two(a, _) => {{ println(f\"g2b{{see(a)}}\"); }}")
            self.e(ind + 1, f"E.One(a) if {self.cond(lv)} => {{ println(f\"g1{{take(a)}}\"); }}")
            self.e(ind + 1, "_ => println(\"gz\"),")
            self.e(ind, "}")
        elif k == "pick":
            p = self.nm("pk")
            self.e(ind, f"let {p} = pick(mk({I()}), mk({I()}), {self.cond(lv)});")
            self.e(ind, f"println(f\"pk{{see({p})}}\");")
        elif k == "contin":
            j = self.nm("cj")
            self.e(ind, f"for {j} in 0..{r.randint(1, 4)} {{")
            self.e(ind + 1, f"let cr = mk({I()} + {j});")
            self.e(ind + 1, f"if {j} % 2 == {r.randint(0, 1)} {{ println(\"cont\"); continue; }}")
            if r.random() < 0.5:
                self.e(ind + 1, f"println(f\"ct{{take(cr)}}\");")
            else:
                self.e(ind + 1, "println(f\"cs{see(cr)}\");")
            self.e(ind, "}")
        elif k == "nest":
            if len(lv) >= 2:
                return self.snippet(ind, lv)
            j = self.nm("it")
            self.e(ind, f"for {j} in 0..{r.randint(1, 3)} {{")
            for _ in range(r.randint(1, 3)):
                if r.random() < 0.3:
                    self.e(ind + 1, f"if {self.cond(lv + [j])} {{")
                    self.snippet(ind + 2, lv + [j])
                    self.e(ind + 1, "}")
                else:
                    self.snippet(ind + 1, lv + [j])
            self.e(ind, "}")
            self.e(ind, f"println(\"n{j}\");")

    def program(self):
        self.e(1, "println(\"start\");")
        for _ in range(self.r.randint(3, 8)):
            if self.r.random() < 0.3:
                self.e(1, "{"); self.snippet(2, []); self.e(1, "}"); self.e(1, "println(\"blk\");")
            else:
                self.snippet(1, [])
        self.e(1, "println(\"end\");")
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
