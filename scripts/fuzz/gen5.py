#!/usr/bin/env python3
"""Fifth generator: gen5.py <seed>. Traits with default methods, an
associated type, generic functions and generic impls picked by bound
(`impl[T: Shape] Tag for Wrap[T]` beside `impl Tag for i64`), dyn values in
Vec, Map and SortedMap whose Drop bodies print, and string work over
multi-byte UTF-8 cut at char boundaries (from char_indices). Every Sq/Rect
prints mk<id> when made and d<id> when dropped."""
import random, sys

PRELUDE = 'trait Shape {\n    fn area(self) -> i64;\n    fn grow(mut ref self, k: i64);\n    fn name(self) -> String { f"shape{self.area()}" }\n}\ntrait Conv {\n    type Out;\n    fn conv(self) -> Self.Out;\n}\ntrait Tag { fn tag(self) -> String; }\nstruct Sq { s: i64, id: i64 }\nimpl Drop for Sq { fn drop(mut ref self) { println(f"d{self.id}"); } }\nimpl Shape for Sq {\n    fn area(self) -> i64 { self.s * self.s }\n    fn grow(mut ref self, k: i64) { self.s += k; }\n}\nstruct Rect { w: i64, h: i64, id: i64 }\nimpl Drop for Rect { fn drop(mut ref self) { println(f"d{self.id}"); } }\nimpl Shape for Rect {\n    fn area(self) -> i64 { self.w * self.h }\n    fn grow(mut ref self, k: i64) { self.w += k; }\n    fn name(self) -> String { f"rect{self.w}x{self.h}" }\n}\nstruct Unit {}\nimpl Shape for Unit {\n    fn area(self) -> i64 { 0 }\n    fn grow(mut ref self, k: i64) {}\n}\nstruct Wrap[T] { inner: T, k: i64 }\nimpl[T: Shape] Shape for Wrap[T] {\n    fn area(self) -> i64 { self.inner.area() * self.k }\n    fn grow(mut ref self, k: i64) { self.inner.grow(k); self.k += 1; }\n}\nimpl[T: Shape] Tag for Wrap[T] { fn tag(self) -> String { f"<w {self.inner.name()}>" } }\nimpl Tag for i64 { fn tag(self) -> String { f"<i {self}>" } }\nimpl Tag for String { fn tag(self) -> String { f"<s {self.len()}>" } }\nimpl Conv for Sq { type Out = i64; fn conv(self) -> i64 { self.s + 1000 } }\nimpl Conv for Rect { type Out = String; fn conv(self) -> String { f"r{self.w}" } }\nfn sq(s: i64, id: i64) -> Sq { println(f"mk{id}"); Sq { s: s, id: id } }\nfn rect(w: i64, h: i64, id: i64) -> Rect { println(f"mk{id}"); Rect { w: w, h: h, id: id } }\nfn total[T: Shape](xs: Vec[T]) -> i64 {\n    let mut s = 0;\n    for x in xs.iter() { s += x.area(); }\n    s\n}\nfn describe[T: Shape](x: T) -> String { x.name() }\nfn tags[T: Tag](x: T) -> String { x.tag() }\nfn conv_show[T: Conv](x: T) -> String where T.Out: Display { f"{x.conv()}" }\nfn dyn_sum(xs: Vec[dyn Shape]) -> i64 { xs.iter().map(|x| x.area()).sum() }\n'

STRS = ["a😀bé日本", "héllo wörld", "日本語テキスト", "ascii only", "", "ß→∑ ok", "é x", "zz😀😀zz", "a b  c", "Ωmega"]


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

    def idx(self, lv):
        self.n += 1
        b = self.n * 100
        return " + ".join([str(b)] + [f"{x} * {10 ** (i + 1)}" for i, x in enumerate(lv)][:1]) if lv else str(b)

    def shape(self, lv, dyn=True):
        r = self.r
        c = r.randint(0, 3 if dyn else 0)
        if c == 0: return f"sq({r.randint(0, 9)}, {self.idx(lv)})"
        if c == 1: return f"rect({r.randint(0, 9)}, {r.randint(0, 9)}, {self.idx(lv)})"
        if c == 2: return "Unit {}"
        return f"Wrap {{ inner: sq({r.randint(0, 5)}, {self.idx(lv)}), k: {r.randint(1, 3)} }}"

    def sn(self, ind, lv):
        r = self.r
        k = r.choice(["dvec", "dvec", "dmap", "smap", "gen", "str", "str", "nest"])
        if k == "dvec":
            d = self.nm("ds"); n = r.randint(0, 4)
            self.e(ind, f"let mut {d}: Vec[dyn Shape] = Vec.new();")
            for _ in range(n): self.e(ind, f"{d}.push({self.shape(lv)});")
            size = n
            for _ in range(r.randint(1, 5)):
                c = r.randint(0, 8)
                if c == 0 and size: self.e(ind, f"{d}[{r.randint(0, size - 1)}].grow({r.randint(-2, 4)});")
                elif c == 1 and size: self.e(ind, f"let x = {d}.remove({r.randint(0, size - 1)}); println(f\"rm {{x.name()}}\");"); size -= 1
                elif c == 2: self.e(ind, f"if let Some(x) = {d}.pop() {{ println(f\"pop {{x.area()}}\"); }}"); size = max(0, size - 1)
                elif c == 3: self.e(ind, f"{d}.reverse();")
                elif c == 4: self.e(ind, f"println(f\"sum {{dyn_sum({d})}} n {{{d}.len()}}\");")
                elif c == 5: self.e(ind, f"for x in {d}.iter() {{ println(f\"{{x.name()}}:{{x.area()}}\"); }}")
                elif c == 6: self.e(ind, f"{d}.truncate({r.randint(0, 3)});"); size = min(size, 3)
                elif c == 7: self.e(ind, f"{d}.insert({r.randint(0, size)}, {self.shape(lv)});"); size += 1
                elif c == 8: self.e(ind, f"{d}.clear(); println(\"clr\");"); size = 0
        elif k in ("dmap", "smap"):
            ty = "Map" if k == "dmap" else "SortedMap"
            m = self.nm("dm")
            self.e(ind, f"let mut {m}: {ty}[i64, dyn Shape] = {ty}.new();")
            for _ in range(r.randint(1, 5)):
                c = r.randint(0, 3)
                if c <= 1: self.e(ind, f"{m}.insert({r.randint(0, 3)}, {self.shape(lv)});")
                elif c == 2: self.e(ind, f"if let Some(x) = {m}.remove({r.randint(0, 3)}) {{ println(f\"mrm {{x.name()}}\"); }}")
                else: self.e(ind, f"if {m}.contains_key({r.randint(0, 3)}) {{ {m}[{r.randint(0, 3)}].grow(1); }}" if False else f"println(f\"ml {{{m}.len()}}\");")
            if ty == "SortedMap":
                self.e(ind, f"for x in {m}.values() {{ println(f\"sv {{x.name()}}\"); }}")
            else:
                self.e(ind, f"for kk in 0..4 {{ if let Some(x) = {m}.remove(kk) {{ println(f\"mr {{x.area()}}\"); }} }}")
        elif k == "gen":
            c = r.randint(0, 5)
            if c == 0:
                v = self.nm("gv"); n = r.randint(0, 3)
                self.e(ind, f"let {v}: Vec[Sq] = [{', '.join(self.shape(lv, False) for _ in range(n))}];")
                self.e(ind, f"println(f\"tot {{total({v})}}\");")
            elif c == 1:
                w = self.nm("w")
                self.e(ind, f"let mut {w} = Wrap {{ inner: {r.choice([self.shape(lv, False), f'rect(2, 3, {self.idx(lv)})'])}, k: {r.randint(1, 4)} }};")
                self.e(ind, f"{w}.grow({r.randint(0, 3)});")
                self.e(ind, f"println(f\"{{{w}.area()}} {{{w}.name()}} {{tags({w})}} {{describe({w})}}\");")
            elif c == 2:
                self.e(ind, f"println(f\"{{tags({r.randint(-9, 99)})}} {{tags(\"{r.choice(STRS)}\".to_string())}}\");")
            elif c == 3:
                self.e(ind, f"println(conv_show({self.shape(lv, False)}));")
                self.e(ind, f"println(conv_show(rect({r.randint(0, 9)}, 1, {self.idx(lv)})));")
            elif c == 4:
                v = self.nm("wv")
                self.e(ind, f"let {v}: Vec[Wrap[Rect]] = [Wrap {{ inner: rect(1, 2, {self.idx(lv)}), k: 3 }}];")
                self.e(ind, f"println(f\"wt {{total({v})}}\");")
            else:
                self.e(ind, f"println(describe({self.shape(lv, False)}));")
        elif k == "str":
            s = self.nm("st"); ci = self.nm("ci")
            txt = r.choice(STRS)
            self.e(ind, f"let {s}: String = \"{txt}\".to_string();")
            self.e(ind, f"let {ci}: Vec[i64] = {s}.char_indices().map(|(i, c)| i).collect();")
            for _ in range(r.randint(1, 4)):
                c = r.randint(0, 11)
                a, b = r.randint(0, 6), r.randint(0, 6)
                if c == 0: self.e(ind, f"if {ci}.len() > {max(a, b)} {{ println(f\"cut[{{{s}[{ci}[{min(a, b)}]..{ci}[{max(a, b)}]]}}]\"); }}")
                elif c == 1: self.e(ind, f"println(f\"rev {{{s}.chars().rev().collect::[String]()}}\");" if False else f"let rv: String = {s}.chars().rev().collect(); println(f\"rev {{rv}}\");")
                elif c == 2: self.e(ind, f"println(f\"up {{{s}.to_uppercase()}} lo {{{s}.to_lowercase()}}\");")
                elif c == 3: self.e(ind, f"println(f\"rep {{{s}.replace(\"{r.choice(['é', 'a', '😀', ' ', 'z'])}\", \"{r.choice(['', '--', '日'])}\")}}\");")
                elif c == 4: self.e(ind, f"println(f\"n {{{s}.char_count()}} b {{{s}.len()}} at {{{s}.char_at({a})}}\");")
                elif c == 5: self.e(ind, f"println(f\"fd {{{s}.find(\"{r.choice(['é', 'b', '本', ' ', ''])}\")}}\");")
                elif c == 6: self.e(ind, f"let parts: Vec[String] = {s}.split(\" \").map(|p| p.to_string()).collect(); println(f\"sp {{parts.len()}} {{parts.join(\"|\")}}\");")
                elif c == 7: self.e(ind, f"if {ci}.len() > {a} {{ let (l, rr) = {s}.split_at({ci}[{a}]); println(f\"sa {{l}}/{{rr}}\"); }}")
                elif c == 8: self.e(ind, f"println(f\"ss {{{s}.substring({a}, {a + b})}}\");")  # may panic inside a code point (spec)
                elif c == 9: self.e(ind, f"println(f\"tr [{{{s}.trim()}}] rp {{{s}.repeat({r.randint(0, 2)})}}\");")
                elif c == 10: self.e(ind, f"let cs: Vec[char] = {s}.chars().collect(); println(f\"cs {{cs.len()}} {{cs.iter().filter(|c| c.is_alphabetic()).count()}}\");")
                else: self.e(ind, f"println(f\"sw {{{s}.starts_with(\"{txt[:2]}\")}} ew {{{s}.ends_with(\"{txt[-1:]}\")}}\");")
        elif k == "nest":
            if lv:
                return self.sn(ind, lv)
            it = self.nm("it")
            self.e(ind, f"for {it} in 0..{r.randint(1, 3)} {{")
            for _ in range(r.randint(1, 3)): self.sn(ind + 1, lv + [it])
            self.e(ind, "}")

    def program(self):
        self.e(1, "println(\"start\");")
        for _ in range(self.r.randint(3, 8)):
            self.sn(1, [])
        self.e(1, "println(\"end\");")
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
