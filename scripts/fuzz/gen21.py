#!/usr/bin/env python3
"""16-aligned values through call temporaries: gen21.py <seed>

For B-2026-12-04-55: an enum and a struct holding `i128` / `u128` (align
16) passed `own` and by `ref` through several levels of calls, where the
callee's inlined `ref` parameters are assumed 16-aligned. A temporary slot
of align 8 faults only where it lands at 8 mod 16, so each level first
makes a random number of locals of random sizes (fixed arrays, tuples with
an `i128`, strings) that shift the frame. The program prints a digest of
what it built; the oracle is the interpreter (run21.py)."""
import random
import sys

PRELUDE = """#[derive(Clone)]
enum V {
    Nil,
    Int(i128),
    Str(String),
    Pair(i128, i128),
    Big(u128, String),
}

#[derive(Clone)]
struct S {
    tag: i64,
    w: u128,
    name: String,
}

fn same(a: ref V, b: ref V) -> bool {
    match (a, b) {
        (V.Nil, V.Nil) => true,
        (V.Int(x), V.Int(y)) => x == y,
        (V.Str(x), V.Str(y)) => x == y,
        (V.Pair(x, y), V.Pair(p, q)) => x == p and y == q,
        (V.Big(x, s), V.Big(y, t)) => x == y and s == t,
        _ => false,
    }
}

fn find(d: ref Vec[V], k: ref V) -> Option[i64] {
    let mut i = 0;
    while i < d.len() {
        if same(d[i], k) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn set(d: mut ref Vec[V], k: own V, v: own V) {
    match find(d, k) {
        Some(i) => d[i] = v,
        None => {
            d.push(k);
            d.push(v);
        }
    }
}

fn sfind(ss: ref Vec[S], s: ref S) -> Option[i64] {
    let mut i = 0;
    while i < ss.len() {
        if ss[i].w == s.w and ss[i].name == s.name {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn sset(ss: mut ref Vec[S], s: own S) {
    match sfind(ss, s) {
        Some(i) => ss[i].tag += s.tag,
        None => ss.push(s),
    }
}

fn keep(ss: mut ref Vec[S], s: ref S) {
    sset(mut ss, s.clone());
}

fn vnum(v: ref V) -> i128 {
    match v {
        V.Nil => 0,
        V.Int(x) => x,
        V.Str(s) => s.len() as i128,
        V.Pair(x, y) => x - y,
        V.Big(x, s) => (x % 1000003) as i128 + s.len() as i128,
    }
}
"""


def gen(seed):
    r = random.Random(seed)
    levels = r.randint(2, 5)
    out = [PRELUDE]
    vexprs = [
        "V.Int(n as i128 * {k}000000000000)",
        "V.Str(f\"s{{n % {k}}}\")",
        "V.Pair(n as i128 << {k}, {k} as i128)",
        "V.Big((n as u128) << 70 | {k} as u128, f\"b{{n % 3}}\")",
        "V.Nil",
    ]
    for j in range(levels):
        body = []
        acc = []
        for p in range(r.randint(0, 5)):
            kind = r.randrange(4)
            if kind == 0:
                k = r.choice([1, 2, 3, 5, 7])
                body.append(f"    let p{p}: Array[i64, {k}] = [n + {p}; {k}];")
                acc.append(f"p{p}[{r.randrange(k)}]")
            elif kind == 1:
                body.append(f"    let p{p} = (n, n as i128 * {p + 2});")
                acc.append(f"p{p}.0 + (p{p}.1 % 7) as i64")
            elif kind == 2:
                body.append(f"    let p{p} = f\"x{{n}}{'y' * p}\";")
                acc.append(f"p{p}.len()")
            else:
                body.append(f"    let p{p}: i64 = n * {p + 1};")
                acc.append(f"p{p}")
        calls = []
        for _ in range(r.randint(1, 3)):
            c = r.randrange(5)
            ve = r.choice(vexprs).format(k=r.randint(1, 9))
            ve2 = r.choice(vexprs).format(k=r.randint(1, 9))
            if c == 0:
                calls.append(f"    set(mut d, {ve}, {ve2});")
            elif c == 1:
                calls.append(f"    let t = {ve};\n    set(mut d, t.clone(), {ve2});\n    acc += vnum(t) as i64 % 1000;")
            elif c == 2:
                calls.append(f"    sset(mut ss, S {{ tag: n, w: (n as u128) << {r.randint(1, 100)}, name: f\"n{{n % {r.randint(1, 5)}}}\" }});")
            elif c == 3:
                calls.append(f"    let s = S {{ tag: 1, w: {r.randint(0, 9)} as u128, name: \"k\".to_string() }};\n    keep(mut ss, s);")
            else:
                calls.append(f"    match find(d, {ve}) {{ Some(i) => acc += i, None => acc += 1 }}")
        if j > 0:
            calls.append(f"    acc += l{j - 1}(mut d, mut ss, n + {r.randint(1, 3)});")
        out.append(f"fn l{j}(d: mut ref Vec[V], ss: mut ref Vec[S], n: i64) -> i64 {{")
        out += body
        out.append(f"    let mut acc: i64 = {' + '.join(['0'] + [f'({a}) as i64' for a in acc])};")
        out += calls
        out.append("    acc")
        out.append("}")
        out.append("")
    top = levels - 1
    out.append("fn main() {")
    out.append("    let mut d: Vec[V] = Vec.new();")
    out.append("    let mut ss: Vec[S] = Vec.new();")
    out.append("    let mut total: i64 = 0;")
    out.append("    let mut n = 0;")
    out.append(f"    while n < {r.choice([5, 20, 60])} {{")
    out.append(f"        total += l{top}(mut d, mut ss, n);")
    out.append("        n += 1;")
    out.append("    }")
    out.append("    let mut h: i128 = 0;")
    out.append("    for v in d.iter() {")
    out.append("        h = (h * 31 + vnum(v)) % 1000000007;")
    out.append("    }")
    out.append("    let mut sh: u128 = 0;")
    out.append("    for s in ss.iter() {")
    out.append("        sh = (sh * 31 + s.w % 1000003 + s.tag as u128 + s.name.len() as u128) % 1000000007;")
    out.append("    }")
    out.append('    println(f"{total} {d.len()} {h} {ss.len()} {sh}");')
    out.append("}")
    return "\n".join(out) + "\n"


if __name__ == "__main__":
    print(gen(int(sys.argv[1])), end="")
