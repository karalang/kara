#!/usr/bin/env python3
"""Ninth generator: gen9.py <seed> [--expected]. Text with an outside oracle:
format specs (fill, align, sign, zero pad, width, precision, x/X/o/b with
two's complement), integer and float Display at the edges (MIN, MAX,
subnormals, exponent switch points, -0.0, inf, NaN), integer and float parse
at the edges, and Unicode case mapping and lengths. Each printed line is
`L<k> <text>`; with --expected the generator prints what docs/library and
design.md say each line must be, computed in Python, instead of the program.
Values reach the program through `src[z]` (z = args.len() - 1) as well as
literals, so folded and runtime paths both meet the oracle."""
import math, random, struct, sys

INTS = {"i8": (-128, 127), "i16": (-32768, 32767), "i32": (-2**31, 2**31 - 1), "i64": (-2**63, 2**63 - 1),
        "u8": (0, 255), "u16": (0, 65535), "u32": (0, 2**32 - 1), "u64": (0, 2**64 - 1)}
FLOATS = [0.0, -0.0, 5e-324, -5e-324, 2.2250738585072014e-308, 2.2250738585072009e-308, 1e16, 9999999999999998.0,
          1e15, 123456789012345.67, 0.0001, 0.00001, 0.00009999, 1.5, -2.5, 0.125, 0.375, 2.675, 1.005, 0.1, 0.30000000000000004,
          1.7976931348623157e308, -1.7976931348623157e308, 1e300, 1e-300, 100.0, 1e21, 1e22, 123456.789, -0.5, 9.5, 10.5,
          float("inf"), float("-inf"), float("nan"), 3.0, 1e-7, 4.35, 0.045, 1234567.0, 2**53 + 0.0, 2**63 + 0.0]
STRS = ["Straße", "ΣΑΣ ΟΔΟΣ", "İstanbul", "ﬁne ﬂow", "ǅungla", "a😀b", "héllo wörld", "日本語", "", "MiXeD 123",
        "ŉ", "ΐ", "Åström", "ß", "ẞ", "i̇x", "ᾳ ᾼ"]


def fdisp(x):
    if math.isnan(x): return "NaN"
    if math.isinf(x): return "inf" if x > 0 else "-inf"
    r = repr(x)
    return r


def two(v, t):
    bits = int(t[1:])
    return v & ((1 << bits) - 1) if v < 0 else v


def pad(text, fill, align, width, numeric):
    if width is None or len(text) >= width: return text
    if align is None: align = ">" if numeric else "<"
    n = width - len(text)
    if align == "<": return text + fill * n
    if align == ">": return fill * n + text
    left = n // 2
    return fill * left + text + fill * (n - left)


def zero_pad(text, width):
    if width is None or len(text) >= width: return text
    sign = text[0] if text[:1] in "+-" else ""
    body = text[len(sign):]
    return sign + "0" * (width - len(text)) + body


def fmt_int(v, t, spec):
    fill, align, plus, zero, width, typ = spec
    if typ in ("x", "X", "o", "b"):
        u = two(v, t)
        text = {"x": format(u, "x"), "X": format(u, "X"), "o": format(u, "o"), "b": format(u, "b")}[typ]
    else:
        text = str(v)
        if plus and v >= 0: text = "+" + text
    if zero: return zero_pad(text, width)  # design.md §3 (d6e60c0d7): on a number `0` wins over fill and align
    return pad(text, fill, align, width, True)


def fmt_float(x, spec, prec):
    fill, align, plus, zero, width, _ = spec
    if math.isnan(x): text = "NaN"
    elif math.isinf(x): text = ("+" if plus and x > 0 else "") + ("inf" if x > 0 else "-inf")
    else:
        text = fdisp(x) if prec is None else format(x, f".{prec}f")
        if plus and not text.startswith("-"): text = "+" + text
    if zero: return zero_pad(text, width)  # design.md §3 (d6e60c0d7): on a number `0` wins over fill and align
    return pad(text, fill, align, width, True)


def spec_str(spec, prec):
    fill, align, plus, zero, width, typ = spec
    s = ""
    if align: s += (fill if fill != " " else "") + align if fill != " " else align
    if plus: s += "+"
    if zero: s += "0"
    if width is not None: s += str(width)
    if prec is not None: s += f".{prec}"
    if typ: s += typ
    return s


def parse_int(s, t):
    lo, hi = INTS[t]
    u = s.strip(" \t\n\r")
    if not u: return None
    sign = 1
    if u[0] in "+-":
        sign = -1 if u[0] == "-" else 1
        u = u[1:]
    if not u or not all(c in "0123456789" for c in u): return None
    v = sign * int(u)
    return v if lo <= v <= hi else None


def parse_float(s):
    u = s.strip(" \t\n\r")
    if "_" in u or not u: return None
    try:
        return float(u)
    except ValueError:
        return None


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.prog = []
        self.exp = []
        self.k = 0
        self.srcs = {}

    def line(self, code_expr, expected):
        self.k += 1
        self.prog.append(f'    println(f"L{self.k} {{{code_expr}}}");')
        self.exp.append(f"L{self.k} {expected}")

    def flit(self, x):
        if math.isnan(x): return "(z_f - z_f) / (z_f - z_f)"
        if math.isinf(x): return "(1.0 / (z_f - z_f))" if x > 0 else "(-1.0 / (z_f - z_f))"
        r = repr(x)
        if "e" not in r and "." not in r: r += ".0"
        return f"({r})" if x < 0 or r.startswith("-") else r

    def ilit(self, v, t):
        lo, hi = INTS[t]
        if v == lo and t[0] == "i": return f"{t}.MIN"
        if v == hi: return f"{t}.MAX"
        return f"({v}{t})" if v < 0 else f"{v}{t}"

    def opaque(self, lit, ty):
        # route through a Vec read at a runtime index so nothing folds
        self.k += 0
        n = f"o{len(self.srcs)}"
        self.srcs[n] = (lit, ty)
        return f"{n}[z]"

    def rand_spec(self, numeric, typ_ok):
        r = self.r
        fill = r.choice([" ", " ", "*", "_", "é", "0"])
        align = r.choice([None, None, "<", ">", "^"])
        if fill != " " and align is None: fill = " "
        plus = numeric and r.random() < 0.25
        zero = numeric and r.random() < 0.25
        width = r.choice([None, None, 0, 1, 3, 8, 12, 25] if numeric else [None, None, 1, 3, 8, 12, 25])
        typ = r.choice([None, None, None, "x", "X", "o", "b", "d"]) if typ_ok else None
        if typ in ("x", "X", "o", "b"): plus = False
        return (fill, align, plus, zero, width, typ)

    def int_case(self):
        r = self.r
        t = r.choice(list(INTS))
        lo, hi = INTS[t]
        v = r.choice([lo, hi, 0, 1, -1 if lo < 0 else 2, lo + 1, hi - 1, r.randint(lo, hi), r.randint(-300, 300) if lo < 0 else r.randint(0, 300)])
        v = max(lo, min(hi, v))
        spec = self.rand_spec(True, True)
        lit = self.ilit(v, t)
        expr = self.opaque(lit, t) if r.random() < 0.5 else lit
        s = spec_str(spec, None)
        e = f"{expr}:{s}" if s else expr
        if expr == lit and not s:
            e = f"{lit}"
        self.line(e if s else expr, fmt_int(v, t, spec))

    def float_case(self):
        r = self.r
        x = r.choice(FLOATS)
        spec = self.rand_spec(True, False)
        prec = r.choice([None, None, 0, 1, 2, 3, 6, 17])
        lit = self.flit(x)
        expr = self.opaque(lit, "f64") if r.random() < 0.6 else lit
        s = spec_str(spec, prec)
        self.line(f"{expr}:{s}" if s else expr, fmt_float(x, spec, prec))

    def parse_case(self):
        r = self.r
        if r.random() < 0.5:
            t = r.choice(list(INTS))
            lo, hi = INTS[t]
            s = r.choice([str(lo), str(hi), str(lo - 1), str(hi + 1), "-0", "+0", "+5", "-", "+", "", " 7\n", "1-2", "0x10",
                          "007", " -128", "\t255 ", "256", "-1", "1 2", "١٢", "12a", "+-1", "9" * 25, "-" + "9" * 20])
            v = parse_int(s, t)
            exp = f"ok {v}" if v is not None else "err"
            esc = s.replace("\\", "\\\\").replace("\n", "\\n").replace("\t", "\\t").replace('"', '\\"')
            self.k += 1
            self.prog.append(f'    match {t}.parse("{esc}") {{ Ok(v) => println(f"L{self.k} ok {{v}}"), Err(_) => println("L{self.k} err") }}')
            self.exp.append(f"L{self.k} {exp}")
        else:
            s = r.choice(["1.5", " 2.5\n", "-0", "-0.0", "1e308", "1e309", "-1e309", "4.9e-324", "2e-324", "1e-400", "inf", "-INF", "Infinity",
                          "nan", "NaN", "+nan", ".5", "5.", ".", "e5", "1e", "1e+5", "+1E-5", "0x1p3", "1_000.0", "", "  ", "1.7976931348623157e308",
                          "1.7976931348623159e308", "0.1", "123456789012345678901234567890", "2.2250738585072011e-308", "--1", "1.2.3"])
            v = parse_float(s)
            exp = f"ok {fdisp(v)}" if v is not None else "err"
            esc = s.replace("\n", "\\n")
            self.k += 1
            self.prog.append(f'    match f64.parse("{esc}") {{ Ok(v) => println(f"L{self.k} ok {{v}}"), Err(_) => println("L{self.k} err") }}')
            self.exp.append(f"L{self.k} {exp}")

    def text_case(self):
        r = self.r
        s = r.choice(STRS)
        c = r.randint(0, 5)
        lit = f'"{s}"'
        if c == 0: self.line(f"{lit}.to_uppercase()", s.upper())
        elif c == 1: self.line(f"{lit}.to_lowercase()", s.lower())
        elif c == 2: self.line(f"{lit}.len()", str(len(s.encode())))
        elif c == 3: self.line(f"{lit}.char_count()", str(len(s)))
        elif c == 4:
            spec = self.rand_spec(False, False)
            sp = spec_str(spec, None)
            self.line(f"{lit}:{sp}" if sp else lit, pad(s, spec[0], spec[1], spec[4], False))
        else:
            self.line(f"{lit}.to_ascii_uppercase()", "".join(ch.upper() if "a" <= ch <= "z" else ch for ch in s))

    def build(self):
        r = self.r
        for _ in range(r.randint(10, 30)):
            c = r.random()
            if c < 0.35: self.int_case()
            elif c < 0.7: self.float_case()
            elif c < 0.85: self.parse_case()
            else: self.text_case()
        head = ["fn main() {", "    let z = (env.args().len() as i64) - 1;", "    let z_f = z as f64;"]
        for n, (lit, ty) in self.srcs.items():
            head.append(f"    let {n}: Vec[{ty}] = [{lit}];")
        return "\n".join(head + self.prog + ["}"]) + "\n", "\n".join(self.exp) + "\n"


if __name__ == "__main__":
    prog, exp = Gen(int(sys.argv[1])).build()
    sys.stdout.write(exp if "--expected" in sys.argv else prog)
