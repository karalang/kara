#!/usr/bin/env python3
"""Writes through as_mut_ptr: gen22.py <seed>

For B-2026-12-04-60. Each program holds a few buffers of u8, i32, i64 or f64,
made four ways: a list literal (`Vec`), an `Array[T, N]` literal,
`Vec.filled(n, v)` and `Vec.new()` with `push` (the control the row says
works). Each is written through `as_mut_ptr()`: by Kāra's
`p.offset(i).write(v)`, by C's `memset` over its bytes, and by C's `memcpy`
from another buffer (a C write of a whole element, as an out-parameter is).
Then every element is printed, by index and through `as_ptr()` reads. The
oracle is the interpreter (run22.py); libc's memset and memcpy need no
`[link]`, so each program is one file."""
import os
import random
import sys

# GEN22_C_FLOATS=1 lets C write f64 buffers too, once the interpreter can pass them.
C_FLOATS = os.environ.get("GEN22_C_FLOATS") == "1"

TYPES = {"u8": (1, lambda r: str(r.randint(0, 255))),
         "i32": (4, lambda r: str(r.randint(-1000, 1000))),
         "i64": (8, lambda r: str(r.randint(-10**12, 10**12))),
         "f64": (8, lambda r: f"{r.randint(-999, 999)}.{r.randint(0, 99)}")}

HEAD = """unsafe extern "C" {
    fn memset(p: *mut u8, c: i32, n: usize) -> *mut u8;
    fn memcpy(d: *mut u8, s: *const u8, n: usize) -> *mut u8;
}
"""


def gen(seed):
    r = random.Random(seed)
    lines = [HEAD, "fn main() {"]
    for c in range(r.randint(2, 5)):
        t = r.choice(list(TYPES))
        size, val = TYPES[t]
        n = r.randint(1, 6)
        vals = [val(r) for _ in range(n)]
        src = r.choice(["lit", "arr", "filled", "push"])
        x = f"x{c}"
        if src == "lit":
            lines.append(f"    let mut {x}: Vec[{t}] = [{', '.join(vals)}];")
        elif src == "arr":
            lines.append(f"    let mut {x}: Array[{t}, {n}] = [{', '.join(vals)}];")
        elif src == "filled":
            lines.append(f"    let mut {x}: Vec[{t}] = Vec.filled({n}, {vals[0]});")
        else:
            lines.append(f"    let mut {x}: Vec[{t}] = Vec.new();")
            lines += [f"    {x}.push({v});" for v in vals]
        lines.append(f"    let p{c}: *mut {t} = {x}.as_mut_ptr();")
        for k in range(r.randint(1, 3)):
            op = r.choice(["write", "write", "memset", "memcpy"])
            if t == "f64" and not C_FLOATS:
                op = "write"  # the interpreter cannot yet pass an f64 pointer to C
            if op == "write":
                i = r.randrange(n)
                lines.append(f"    unsafe {{ p{c}.offset({i}).write({val(r)}); }}")
            elif op == "memset":
                i = r.randrange(n); m = r.randint(1, n - i)
                lines.append(f"    unsafe {{ memset(p{c}.offset({i}) as *mut u8, {r.randint(0, 255)}, {m * size} as usize); }}")
            else:
                i = r.randrange(n); m = r.randint(1, n - i)
                src_vals = [val(r) for _ in range(m)]
                lines.append(f"    let s{c}{k}: Vec[{t}] = Vec.new();")
                lines.append(f"    let mut s{c}{k} = s{c}{k};")
                lines += [f"    s{c}{k}.push({v});" for v in src_vals]
                lines.append(f"    unsafe {{ memcpy(p{c}.offset({i}) as *mut u8, s{c}{k}.as_ptr() as *const u8, {m * size} as usize); }}")
        lines.append(f"    let q{c}: *const {t} = {x}.as_ptr();")
        lines.append(f"    let mut j{c} = 0;")
        lines.append(f"    while j{c} < {n} {{")
        lines.append(f"        let via = unsafe {{ q{c}.offset(j{c}).read() }};")
        lines.append(f"        println(f\"{x} {src} {t} {{j{c}}} {{{x}[j{c}]}} {{via}}\");")
        lines.append(f"        j{c} += 1;")
        lines.append("    }")
    lines.append("}")
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    print(gen(int(sys.argv[1])), end="")
