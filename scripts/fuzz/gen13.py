#!/usr/bin/env python3
"""Thirteenth generator: gen13.py <family> <N>. Compile-time scaling: one
program per construct family whose size grows linearly with N. run13.py
times `karac check` and `karac build --release` across N and fits the growth
exponent. Every program prints a checksum, so a build that runs can be
compared with `__mir-run` too."""
import sys


def longfn(n):
    body = ["    let x0: i64 = 1;"]  # typed: an untyped chain past 683 statements is B-2026-12-03-83
    for k in range(1, n):
        body.append(f"    let x{k} = (x{k - 1} * 3 + {k}) % 1000003;")
    body.append(f"    println(x{n - 1});")
    return "fn main() {\n" + "\n".join(body) + "\n}\n"


def longfn_if(n):  # straight-line, but with a branch per statement
    body = ["    let mut s: i64 = 0;", "    let a = env.args().len() as i64;"]
    for k in range(n):
        body.append(f"    if a + {k} > {k % 7} {{ s = (s * 7 + {k}) % 1000003; }} else {{ s += 1; }}")
    body.append("    println(s);")
    return "fn main() {\n" + "\n".join(body) + "\n}\n"


def nest(n):
    lines = ["fn main() {", "    let a = env.args().len() as i64;", "    let mut s = 0;"]
    for k in range(n):
        lines.append("    " + " " * k + f"if a < {k + 2} {{ s += {k};")
    for k in range(n - 1, -1, -1):
        lines.append("    " + " " * k + "}")
    lines += ["    println(s);", "}"]
    return "\n".join(lines) + "\n"


def nest_expr(n):  # one expression nested n deep
    e = "a"
    for k in range(n):
        e = f"({e} + {k % 10})"
    return f"fn main() {{\n    let a = env.args().len() as i64;\n    println({e});\n}}\n"


def manyfns(n):
    out = ["fn fn_0(x: i64) -> i64 { x + 1 }"]
    for k in range(1, n):
        out.append(f"fn fn_{k}(x: i64) -> i64 {{ (fn_{k - 1}(x) * 3 + {k}) % 1000003 }}")
    out.append(f"fn main() {{ println(fn_{n - 1}(env.args().len() as i64)); }}")
    return "\n".join(out) + "\n"


def bigmatch(n):
    arms = "\n".join(f"        {k} => {k * 7 % 1000}," for k in range(n))
    return f"fn pick(x: i64) -> i64 {{\n    match x {{\n{arms}\n        _ => -1,\n    }}\n}}\nfn main() {{\n    let mut s = 0;\n    for i in 0..{n} {{ s += pick(i); }}\n    println(s);\n}}\n"


def bigmatch_enum(n):
    vs = ", ".join(f"V{k}(i64)" for k in range(n))
    arms = "\n".join(f"        E.V{k}(v) => v + {k}," for k in range(n))
    return f"enum E {{ {vs} }}\nfn pick(e: E) -> i64 {{\n    match e {{\n{arms}\n    }}\n}}\nfn main() {{\n    println(pick(E.V{n // 2}(3)) + pick(E.V0(1)));\n}}\n"


def chain(n):
    ops = "".join(f".map(|x| x + {k % 5})" for k in range(n))
    return f"fn main() {{\n    let v: Vec[i64] = [1, 2, 3];\n    let w: Vec[i64] = v.iter(){ops}.collect();\n    println(w[2]);\n}}\n"


def chain_str(n):  # a long chain on one value, no closures
    ops = "".join(".trim().to_string()" for _ in range(n))
    return f"fn main() {{\n    let s = \" x \".to_string(){ops};\n    println(s.len());\n}}\n"


def impls(n):
    out = ["trait Sh { fn area(self) -> i64; }"]
    for k in range(n):
        out.append(f"struct S{k} {{ v: i64 }}\nimpl Sh for S{k} {{ fn area(self) -> i64 {{ self.v * {k % 9 + 1} }} }}")
    out.append("fn total[T: Sh](x: T) -> i64 { x.area() }")
    calls = " + ".join(f"total(S{k} {{ v: {k % 4} }})" for k in range(0, n, max(1, n // 50)))
    out.append(f"fn main() {{\n    let shapes: Vec[dyn Sh] = [{', '.join(f'S{k} {{ v: 1 }}' for k in range(0, n, max(1, n // 50)))}];\n    let mut s = 0;\n    for x in shapes.iter() {{ s += x.area(); }}\n    println(s + {calls});\n}}")
    return "\n".join(out) + "\n"


def generics(n):  # n generic fns, each instantiated at 3 types
    out = ["fn g0[T: Clone](x: T) -> T { x.clone() }"]
    for k in range(1, n):
        out.append(f"fn g{k}[T: Clone](x: T) -> T {{ g{k - 1}(x) }}")
    out.append(f"fn main() {{\n    println(g{n - 1}(5));\n    println(g{n - 1}(\"s\".to_string()));\n    println(g{n - 1}(2.5));\n}}")
    return "\n".join(out) + "\n"


def generic_depth(n):  # a type nested n/20 deep, so 1600 is 80 levels
    d = max(1, n // 20)
    ty, val = "i64", "1"
    for _ in range(d):
        ty, val = f"W[{ty}]", f"W {{ v: {val} }}"
    get = "x" + ".v" * d
    return f"struct W[T] {{ v: T }}\nfn main() {{\n    let x: {ty} = {val};\n    println({get});\n}}\n"


def closures(n):
    body = ["    let a = env.args().len() as i64;", "    let mut s = 0;"]
    for k in range(n):
        body.append(f"    let c{k} = |y: i64| y * {k % 13} + a;")
        body.append(f"    s = (s + c{k}({k})) % 1000003;")
    body.append("    println(s);")
    return "fn main() {\n" + "\n".join(body) + "\n}\n"


def fstring(n):
    holes = " ".join(f"{{a + {k}}}" for k in range(n))
    return f"fn main() {{\n    let a = env.args().len() as i64;\n    let s = f\"{holes}\";\n    println(s.len());\n}}\n"


def consts(n):
    out = [f"const KK_{k}: i64 = {k * 31 % 1009};" for k in range(n)]
    out.append(f"const TBL: Array[i64, {n}] = [{', '.join(str(k * 7 % 101) for k in range(n))}];")
    out.append(f"fn main() {{\n    let mut s = 0;\n    for i in 0..{n} {{ s += TBL[i]; }}\n    println(s + KK_{n - 1} + KK_0);\n}}")
    return "\n".join(out) + "\n"


def structs(n):  # one struct with n fields, built and summed
    fields = ", ".join(f"f{k}: i64" for k in range(n))
    init = ", ".join(f"f{k}: {k}" for k in range(n))
    total = " + ".join(f"p.f{k}" for k in range(n))
    return f"struct P {{ {fields} }}\nfn main() {{\n    let p = P {{ {init} }};\n    println({total});\n}}\n"


FAMILIES = {f.__name__: f for f in [longfn, longfn_if, nest, nest_expr, manyfns, bigmatch, bigmatch_enum, chain, chain_str,
                                    impls, generics, generic_depth, closures, fstring, consts, structs]}

if __name__ == "__main__":
    sys.stdout.write(FAMILIES[sys.argv[1]](int(sys.argv[2])))
