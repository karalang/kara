#!/usr/bin/env python3
"""Seventeenth generator: gen17.py <seed>. FFI and unsafe. Prints one JSON
object: {"files": {path: text}, "expect": {"ok", "code", "stdout", "why"}}.

The tree is a package (kara.toml with `[link] libs = ["shim"]`,
`search-paths = ["."]`) and shim.c, which run17.py compiles to libshim.so
with `cc`. main runs 3-7 of these, each printing what this file computes:
- sum: a Vec's `as_ptr()` into `const int64_t*` with a `size_t` count, or a
  `*mut` weakened with an explicit `as *const i64`
- fill: C writes n elements through `as_mut_ptr()`
- out: C writes one i64, or a `#[repr(C)]` struct, through `ptr.mut(place)`
- lossy: a C string of valid and invalid UTF-8, read with `CStr.from_ptr`;
  `to_string_lossy` (U+FFFD per maximal subpart, as Python's 'replace')
  and `to_string` (Err on invalid)
- bytes: `unsafe Vec.copy_from_raw` of a C buffer (n == 0 hands back NULL)
- handle: an opaque `type H;` from malloc, read, written through `*mut H`,
  freed by hand or by a `distinct type` wrapper's Drop
- chars: `uint8_t` (C char) in and out, byte by byte
- cstr: a `CString`'s `as_ptr()` into `strlen`-like C, and C reversing a
  byte buffer in place
- voidp: `const void*` taken as `*const u8` from an `unsafe` pointee cast
At most one seeded violation, whose code design.md §15 fixes: an
`extern "C" fn` with a body or a pointer to a function value (C callbacks,
deferred.md § Exported C ABI: E_ARCHIVED), `*mut` where `*const` is taken
(E0200), a write through `*const`, a ref-to-raw cast, `ptr.mut` of an
immutable place, a strengthening or pointee cast outside `unsafe`, an
opaque type by value, "C-unwind" (E0415), a pointer-to-int cast."""
import json, random, sys

FRAGS = [b"ab", b"x", b"\xc3\xa9", b"\xe2\x82\xac", b"\xf0\x9f\x98\x80", b"\xff", b"\xe2\x82", b"\xc0\xaf",
         b"\xed\xa0\x80", b"\x80", b"\xf4\x90\x80\x80", b"\xf0\x9f", b"zz"]

VIOLATIONS = {
    "body": ("E_ARCHIVED", 'extern "C" fn cb(x: i64) -> i64 { x + 1 }', "println(cb(1));"),
    "fnptr": ("E_ARCHIVED", "fn cbf(x: i64) -> i64 { x + 1 }", "let fv = cbf; let fp = ptr.const(fv); println(ptr.is_null(fp));"),
    "closure": ("E_ARCHIVED", "", "let cl = |x: i64| x + 1; let cp = ptr.const(cl); println(ptr.is_null(cp));"),
    "mutconst": ("E0200", "", "let mut ys: Vec[i64] = [1, 2]; println(sh_sum(ys.as_mut_ptr(), 2));"),
    "constwrite": ("E_PTR_WRITE_THROUGH_CONST", "", "let cx: i64 = 1; let cq: *const i64 = ptr.const(cx); unsafe { *cq = 5; } println(cx);"),
    "reftoraw": ("E_REF_TO_RAW_PTR_CAST_FORBIDDEN", "fn rr(r: ref i64) -> *const i64 { r as *const i64 }", "let rx: i64 = 1; println(ptr.is_null(rr(rx)));"),
    "mutplace": ("E_PTR_MUT_REQUIRES_MUTABLE_PLACE", "", "let mx: i64 = 1; sh_out0(ptr.mut(mx)); println(mx);"),
    "strengthen": ("E_PTR_CAST_REQUIRES_UNSAFE", "", "let mut sx: i64 = 1; let sp: *const i64 = ptr.const(sx); sh_out0(sp as *mut i64); println(sx);"),
    "pointee": ("E_PTR_CAST_REQUIRES_UNSAFE", "", "let px: i64 = 1; let pp: *const i64 = ptr.const(px); println(ptr.is_null(pp as *const u8));"),
    "opaque": ("E_OPAQUE_TYPE_REQUIRES_INDIRECTION", "fn byval(h: own H) {}", ""),
    "unwind": ("E0415", 'unsafe extern "C-unwind" { fn unw(); }', ""),
    "ptoint": ("E_PTR_TO_INT_CAST_FORBIDDEN", "", "let ix: i64 = 1; let ip: *const i64 = ptr.const(ix); println(ip as usize > 0);"),
}

C_HEAD = """#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
int64_t sh_sum(const int64_t* p, size_t n) { int64_t s = 0; for (size_t i = 0; i < n; i++) s += p[i]; return s; }
void sh_fill(int64_t* out, size_t n, int64_t k) { for (size_t i = 0; i < n; i++) out[i] = k * (int64_t)i + 1; }
typedef struct P { int64_t a; int32_t b; } P;
typedef struct H { int64_t v; } H;
H* sh_new(int64_t v) { H* h = malloc(sizeof(H)); h->v = v; return h; }
int64_t sh_get(const H* h) { return h->v; }
void sh_set(H* h, int64_t v) { h->v = v; }
void sh_free(H* h) { free(h); }
uint8_t sh_upper(uint8_t c) { return (c >= 'a' && c <= 'z') ? c - 32 : c; }
size_t sh_len(const char* s) { size_t n = 0; while (s[n]) n++; return n; }
void sh_rev(uint8_t* b, size_t n) { for (size_t i = 0; i < n / 2; i++) { uint8_t t = b[i]; b[i] = b[n - 1 - i]; b[n - 1 - i] = t; } }
uint64_t sh_bsum(const void* p, size_t n) { const uint8_t* b = p; uint64_t s = 0; for (size_t i = 0; i < n; i++) s = s * 31 + b[i]; return s; }
"""

K_EXTERN = """unsafe extern "C" {
    type H;
    pure fn sh_sum(p: *const i64, n: usize) -> i64;
    pure fn sh_fill(out: *mut i64, n: usize, k: i64);
    fn sh_new(v: i64) -> *mut H with allocates(Heap);
    pure fn sh_get(h: *const H) -> i64;
    pure fn sh_set(h: *mut H, v: i64);
    fn sh_free(h: *mut H) with allocates(Heap);
    pure fn sh_upper(c: u8) -> u8;
    pure fn sh_len(s: *const u8) -> usize;
    pure fn sh_rev(b: *mut u8, n: usize);
    pure fn sh_bsum(p: *const u8, n: usize) -> u64;
    pure fn sh_out0(out: *mut i64);
%s}

#[repr(C)]
struct P { a: i64, b: i32 }

distinct type SafeH = *mut H;
impl Drop for SafeH {
    fn drop(mut ref self) { sh_free(self.raw()); }
}
"""


def cbytes(b):
    return "{" + ", ".join(str(x) for x in b) + ", 0}"


def kstr(xs):
    return "[" + ", ".join(str(x) for x in xs) + "]"


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.c = [C_HEAD, "void sh_out0(int64_t* out) { *out = 1; }"]
        self.kext = []
        self.body = []
        self.out = []
        self.k = 0

    def fresh(self, p):
        self.k += 1
        return f"{p}{self.k}"

    def op(self, kind):
        r, b, o = self.r, self.body, self.out
        if kind == "sum":
            xs = [r.randint(-1000, 1000) for _ in range(r.randint(1, 6))]
            v = self.fresh("xs")
            if r.random() < 0.5:
                b.append(f"let {v}: Vec[i64] = {kstr(xs)};")
                b.append(f"println(sh_sum({v}.as_ptr(), {len(xs)}));")
            else:
                b.append(f"let mut {v}: Vec[i64] = {kstr(xs)};")
                b.append(f"println(sh_sum({v}.as_mut_ptr() as *const i64, {len(xs)}));")
            o.append(str(sum(xs)))
        elif kind == "fill":
            n, kk = r.randint(1, 6), r.randint(-9, 9)
            v = self.fresh("buf")
            b.append(f"let mut {v}: Vec[i64] = Vec.filled({n}, 0);")
            b.append(f"sh_fill({v}.as_mut_ptr(), {n}, {kk});")
            b.append(f"println({v});")
            o.append(kstr([kk * i + 1 for i in range(n)]))
        elif kind == "out":
            f = self.fresh("sh_out")
            if r.random() < 0.5:
                c = r.randint(-10**12, 10**12)
                self.c.append(f"void {f}(int64_t* out) {{ *out = {c}LL; }}")
                self.kext.append(f"    pure fn {f}(out: *mut i64);")
                v = self.fresh("x")
                b.append(f"let mut {v}: i64 = 0;")
                b.append(f"{f}(ptr.mut({v}));")
                b.append(f"println({v});")
                o.append(str(c))
            else:
                a, bb = r.randint(-10**9, 10**9), r.randint(-2**31, 2**31 - 1)
                self.c.append(f"void {f}(P* out) {{ out->a = {a}LL; out->b = {bb}; }}")
                self.kext.append(f"    pure fn {f}(out: *mut P);")
                v = self.fresh("pt")
                b.append(f"let mut {v} = P {{ a: 0, b: 0 }};")
                b.append(f"{f}(ptr.mut({v}));")
                b.append(f'println(f"{{{v}.a}} {{{v}.b}}");')
                o.append(f"{a} {bb}")
        elif kind == "lossy":
            raw = b"".join(r.choice(FRAGS) for _ in range(r.randint(1, 5)))
            f = self.fresh("sh_str")
            self.c.append(f"static const unsigned char {f}_d[] = {cbytes(raw)};\nconst char* {f}(void) {{ return (const char*){f}_d; }}")
            self.kext.append(f"    pure fn {f}() -> *const u8;")
            v = self.fresh("cs")
            b.append(f"let {v} = unsafe {{ CStr.from_ptr({f}()) }};")
            b.append(f"println({v}.to_string_lossy());")
            b.append(f'match {v}.to_string() {{ Ok(t) => println(f"ok {{t.len()}}"), Err(_) => println("invalid") }}')
            dec = raw.decode("utf-8", "replace")
            o.append(dec)
            try:
                raw.decode("utf-8")
                o.append(f"ok {len(raw)}")  # String.len() is bytes
            except UnicodeDecodeError:
                o.append("invalid")
        elif kind == "bytes":
            data = [r.randint(0, 255) for _ in range(r.choice([0, 1, 3, 8]))]
            f = self.fresh("sh_bytes")
            if data:
                self.c.append(f"static const uint8_t {f}_d[] = {{{', '.join(map(str, data))}}};\n"
                              f"const uint8_t* {f}(size_t* n) {{ *n = {len(data)}; return {f}_d; }}")
            else:
                self.c.append(f"const uint8_t* {f}(size_t* n) {{ *n = 0; return NULL; }}")
            self.kext.append(f"    pure fn {f}(n: *mut usize) -> *const u8;")
            n, p = self.fresh("n"), self.fresh("p")
            b.append(f"let mut {n}: usize = 99;")
            b.append(f"let {p} = {f}(ptr.mut({n}));")
            b.append(f"let {p}v: Vec[u8] = unsafe {{ Vec.copy_from_raw({p}, {n} as i64) }};")
            b.append(f"println({p}v);")
            o.append(kstr(data))
        elif kind == "handle":
            v0, v1 = r.randint(-10**6, 10**6), r.randint(-10**6, 10**6)
            h = self.fresh("h")
            if r.random() < 0.5:
                b.append(f"let {h} = sh_new({v0});")
                b.append(f"println(sh_get({h} as *const H));")
                b.append(f"sh_set({h}, {v1});")
                b.append(f"println(sh_get({h} as *const H));")
                b.append(f"sh_free({h});")
            else:
                b.append(f"let {h} = SafeH(sh_new({v0}));")
                b.append(f"println(sh_get({h}.raw() as *const H));")
                b.append(f"sh_set({h}.raw(), {v1});")
                b.append(f"println(sh_get({h}.raw() as *const H));")
            o += [str(v0), str(v1)]
        elif kind == "chars":
            s = "".join(r.choice("abcXYZ09 _-") for _ in range(r.randint(1, 8)))
            v = self.fresh("cb")
            b.append(f'let {v}: Vec[u8] = "{s}".bytes().iter().map(|c| sh_upper(c)).collect();')
            b.append(f"println({v});")
            o.append(kstr([ord(c) - 32 if "a" <= c <= "z" else ord(c) for c in s]))
        elif kind == "cstr":
            s = "".join(r.choice("abcdefgh") for _ in range(r.randint(0, 9)))
            v = self.fresh("cz")
            b.append(f'match "{s}".to_string().to_cstring() {{ Ok({v}) => println(sh_len({v}.as_ptr())), Err(_) => println("nul") }}')
            o.append(str(len(s)))
            w = self.fresh("rb")
            b.append(f'let mut {w}: Vec[u8] = "{s}".bytes().to_vec();')
            b.append(f"sh_rev({w}.as_mut_ptr(), {len(s)});")
            b.append(f"println({w});")
            o.append(kstr(list(s.encode()[::-1])))
        elif kind == "voidp":
            xs = [r.randint(-2**40, 2**40) for _ in range(r.randint(1, 4))]
            v = self.fresh("vs")
            b.append(f"let {v}: Vec[i64] = {kstr(xs)};")
            b.append(f"let {v}p: *const u8 = unsafe {{ {v}.as_ptr() as *const u8 }};")
            b.append(f"println(sh_bsum({v}p, {8 * len(xs)}));")
            s = 0
            for x in xs:
                for byte in x.to_bytes(8, "little", signed=True):
                    s = (s * 31 + byte) % 2**64
            o.append(str(s))

    def build(self):
        r = self.r
        kinds = [r.choice(["sum", "fill", "out", "lossy", "bytes", "handle", "chars", "cstr", "voidp"]) for _ in range(r.randint(3, 7))]
        for k in kinds:
            self.op(k)
        expect = {"ok": True, "code": None, "why": ""}
        top = []
        if r.random() < 0.3:
            name = r.choice(sorted(VIOLATIONS))
            code, item, stmt = VIOLATIONS[name]
            expect = {"ok": False, "code": code, "why": name}
            if item:
                top.append(item)
            if stmt:
                self.body.insert(r.randint(0, len(self.body)), stmt)
        main = (K_EXTERN % "".join(l + "\n" for l in self.kext) + "\n".join(top) +
                "\nfn main() {\n" + "".join(f"    {l}\n" for l in self.body) + "}\n")
        expect["stdout"] = "".join(l + "\n" for l in self.out) if expect["ok"] else None
        files = {
            "kara.toml": '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2026"\n\n[link]\nlibs = ["shim"]\nsearch-paths = ["."]\n',
            "shim.c": "\n".join(self.c) + "\n",
            "src/main.kara": main,
        }
        return {"files": files, "expect": expect}


def generate(seed):
    return Gen(seed).build()


if __name__ == "__main__":
    print(json.dumps(generate(int(sys.argv[1])), indent=1))
