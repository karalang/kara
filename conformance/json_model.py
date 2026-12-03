#!/usr/bin/env python3
"""docs/library/json.md and design.md § Serialize and Deserialize, as a model
against serde_json.

Random type families (structs with renamed, skipped and defaulted fields;
externally tagged, internally tagged and untagged enums with unit, newtype,
tuple and struct variants; a distinct type; `Option`, `Vec`, `Array[T, N]`,
`SortedMap`, `Map` and tuple fields over every scalar the library serializes,
with strings carrying escapes and non-ASCII, floats at their edges and
integers at their bounds) and random values of them are written twice: as a
Kāra program and as a Rust program over the same types with
`#[derive(Serialize, Deserialize)]` and the same `#[serde]` attributes,
built against serde_json with `preserve_order` (json.md: the text is
serde_json's). Each value is

  S  serialized: the Kāra text must equal serde_json's exactly, or, for a
     type that holds a `Map` (whose order is the per-process hash order),
     read as the same JSON;
  R  read back from that text and written again;
  V  read from other spellings of the same value and written again: pretty
     printed, struct fields reversed with unknown keys among them, every
     non-ASCII character as a `\\u` escape (surrogate pairs past the BMP),
     and with the `Option` and defaulted fields left out.

A read serde_json takes, Kāra must take with the same result; one it
refuses, Kāra must refuse. Where the text is not JSON (trailing characters,
a bad escape, nesting past the limit, the end of the text), the message and
position must be serde_json's (json.md § `Json.deserialize` errors). The
errors json.md words itself are built from the canonical text with their
expected message and position computed here: the wrong type (at the value's
first character), a missing field (top level without a position, nested
with the struct's path), a value out of range and a two-character `char`
(at the value's last character), a fixed array of the wrong length (at its
`]`), and a repeated field (at the end of the repeated name).

    python3 conformance/json_model.py [--seed N] [--types N] [--cases N] [--lanes interp,build,asan]

The Rust oracle builds offline from the crates in ~/.cargo, in
target/json-oracle.
"""

import argparse
import json
import math
import os
import random
import struct
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from harness import ROOT, Report, kara_str, run  # noqa: E402
from json_suite import esc, ryu_text  # noqa: E402

I64_MIN, I64_MAX = -(2**63), 2**63 - 1

# ── Types ─────────────────────────────────────────────────────────────

INTS = {
    "i64": (I64_MIN, I64_MAX), "i32": (-(2**31), 2**31 - 1),
    "u8": (0, 255), "u16": (0, 65535), "u32": (0, 2**32 - 1), "u64": (0, 2**64 - 1),
}
SCALARS = list(INTS) + ["bool", "f64", "f32", "String", "char"]


class T:
    """A type: kind plus parts. kinds: scalar names, opt, vec, arr, smap,
    hmap, tup, struct, enum, distinct."""

    def __init__(self, kind, *parts, n=0, d=None):
        self.kind, self.parts, self.n, self.d = kind, parts, n, d

    def kara(self):
        k = self.kind
        if k in SCALARS:
            return k
        if k == "opt":
            return f"Option[{self.parts[0].kara()}]"
        if k == "vec":
            return f"Vec[{self.parts[0].kara()}]"
        if k == "arr":
            return f"Array[{self.parts[0].kara()}, {self.n}]"
        if k == "smap":
            return f"SortedMap[String, {self.parts[0].kara()}]"
        if k == "hmap":
            return f"Map[String, {self.parts[0].kara()}]"
        if k == "tup":
            return "(" + ", ".join(p.kara() for p in self.parts) + ")"
        return self.d.name

    def rust(self):
        k = self.kind
        if k == "String":
            return "String"
        if k in SCALARS:
            return k
        if k == "opt":
            return f"Option<{self.parts[0].rust()}>"
        if k == "vec":
            return f"Vec<{self.parts[0].rust()}>"
        if k == "arr":
            return f"[{self.parts[0].rust()}; {self.n}]"
        if k == "smap":
            return f"BTreeMap<String, {self.parts[0].rust()}>"
        if k == "hmap":
            return f"HashMap<String, {self.parts[0].rust()}>"
        if k == "tup":
            return "(" + ", ".join(p.rust() for p in self.parts) + ")"
        return self.d.name

    def unordered(self):
        """Holds a `Map`, whose text order is not defined."""
        if self.kind == "hmap":
            return True
        if self.kind in ("struct", "enum", "distinct"):
            return self.d.unordered()
        return any(p.unordered() for p in self.parts)

    def has_float(self):
        if self.kind in ("f64", "f32"):
            return True
        if self.kind in ("struct", "enum", "distinct"):
            return self.d.has_float()
        return any(p.has_float() for p in self.parts)

    def has_f32(self):
        """Holds an `f32`, which json.md writes with its own digits in a
        `Number`'s layout, where serde_json lays an f32 out positionally
        from 1e-6 up to 1e13 (`0.0000015`, `1.5e+13`)."""
        if self.kind == "f32":
            return True
        if self.kind == "distinct":
            return False
        if self.kind in ("struct", "enum"):
            return self.d.has_f32()
        return any(p.has_f32() for p in self.parts)


class Field:
    def __init__(self, name, ty, rename=None, skip=False, default=None):
        self.name, self.ty, self.rename, self.skip, self.default = name, ty, rename, skip, default

    @property
    def wire(self):
        return self.rename or self.name


class StructDef:
    def __init__(self, name, fields):
        self.name, self.fields = name, fields

    def unordered(self):
        return any(f.ty.unordered() for f in self.fields if not f.skip)

    def has_float(self):
        return any(f.ty.has_float() for f in self.fields if not f.skip)

    def has_f32(self):
        return any(f.ty.has_f32() for f in self.fields if not f.skip)


class Variant:
    def __init__(self, name, shape, parts, rename=None):
        # shape: unit | new | tup | struct; parts: [T] or [Field]
        self.name, self.shape, self.parts, self.rename = name, shape, parts, rename

    @property
    def wire(self):
        return self.rename or self.name


class EnumDef:
    def __init__(self, name, variants, tagging):
        self.name, self.variants, self.tagging = name, variants, tagging  # external | ("tag", t) | untagged

    def unordered(self):
        return any((f.ty if isinstance(f, Field) else f).unordered() for v in self.variants for f in v.parts)

    def has_float(self):
        return any((f.ty if isinstance(f, Field) else f).has_float() for v in self.variants for f in v.parts)

    def has_f32(self):
        return any((f.ty if isinstance(f, Field) else f).has_f32() for v in self.variants for f in v.parts)


class DistinctDef:
    def __init__(self, name, base):
        self.name, self.base = name, base

    def unordered(self):
        return False

    def has_float(self):
        return self.base.kind in ("f64", "f32")


DEFAULTABLE = ("i64", "bool", "String", "u8", "i32")


class Gen:
    def __init__(self, rng):
        self.rng = rng
        self.defs = []
        self.n = 0

    def name(self, p):
        self.n += 1
        return f"{p}{self.n}"

    def scalar(self):
        return T(self.rng.choice(SCALARS))

    def ty(self, depth):
        r = self.rng
        if depth <= 0 or r.random() < 0.35:
            return self.scalar()
        k = r.choice(["opt", "vec", "arr", "smap", "hmap", "struct", "struct", "enum", "enum", "distinct"])
        if k == "opt":
            inner = self.ty(depth - 1)
            # `Option[Option[T]]` writes `Some(None)` as `null`, which reads
            # back as `None` in serde as here: not a round trip, so not drawn.
            while inner.kind == "opt":
                inner = self.ty(depth - 1)
            return T("opt", inner)
        if k == "vec":
            return T("vec", self.ty(depth - 1))
        if k == "arr":
            return T("arr", self.ty(depth - 1), n=r.randrange(1, 4))
        if k in ("smap", "hmap"):
            return T(k, self.ty(depth - 1))
        if k == "struct":
            return T("struct", d=self.struct(depth - 1))
        if k == "enum":
            return T("enum", d=self.enum(depth - 1))
        base = T(r.choice(["i64", "String", "u32", "f64", "bool"]))
        d = DistinctDef(self.name("Id"), base)
        self.defs.append(d)
        return T("distinct", d=d)

    def field_ty(self, depth):
        r = self.rng
        if depth > 0 and r.random() < 0.1:
            return T("tup", self.ty(depth - 1), self.ty(depth - 1))
        return self.ty(depth)

    def fields(self, depth, k, prefix="f"):
        r = self.rng
        out = []
        used = set()
        for i in range(k):
            ty = self.field_ty(depth)
            name = f"{prefix}{i}"
            rename = None
            if r.random() < 0.15:
                rename = r.choice(["userName", "x-y", "é", "type2", "Name", "a b"]) + str(i)
            f = Field(name, ty, rename)
            if ty.kind in DEFAULTABLE and r.random() < 0.12:
                f.skip = True
            elif ty.kind in ("i64", "bool", "String") and r.random() < 0.15:
                f.default = {"i64": "7", "bool": "true", "String": None}[ty.kind]
                if f.default is None:
                    f.default = ""  # `#[serde(default)]`: the type's Default
            if f.wire in used:
                f.rename = None
            used.add(f.wire)
            out.append(f)
        return out

    def struct(self, depth):
        d = StructDef(self.name("S"), self.fields(depth, self.rng.randrange(1, 5)))
        self.defs.append(d)
        return d

    def enum(self, depth):
        r = self.rng
        tagging = r.choice(["external", "external", "internal", "untagged"])
        vs = []
        for i in range(r.randrange(1, 5)):
            name = f"V{i}"
            if tagging == "internal":
                shape = r.choice(["unit", "struct"])
            else:
                shape = r.choice(["unit", "new", "tup", "struct"])
            if shape == "unit":
                parts = []
            elif shape == "new":
                parts = [self.ty(depth)]
            elif shape == "tup":
                parts = [self.ty(depth) for _ in range(r.randrange(2, 4))]
            else:
                parts = [f for f in self.fields(depth, r.randrange(1, 3), prefix=f"g{i}_")
                         if not f.skip and f.default is None] or [Field(f"g{i}_0", T("i64"))]
                # A struct variant's field takes no `#[serde]` key (design.md §9).
                for f in parts:
                    f.skip, f.default, f.rename = False, None, None
            rename = r.choice(["kind", "Ok", "v_x"]) + str(i) if r.random() < 0.15 else None
            vs.append(Variant(name, shape, parts, rename))
        if tagging == "internal":
            # The tag must not name a field of a struct variant.
            tagging = ("tag", "type")
        d = EnumDef(self.name("E"), vs, tagging)
        self.defs.append(d)
        return d


# ── Values ────────────────────────────────────────────────────────────

STR_ALPHA = list("abz09 _-/") + ['"', "\\", "\n", "\t", "\r", "\b", "\f", "\x01", "\x1f", "\x7f",
                                 "é", "ü", "€", "中", "😀", " ", "﻿", "𝄞"]
F64_EDGE = [0.0, -0.0, 1.0, -1.0, 0.1, 0.5, 1e21, 1e-7, 1e16, 1e15, 123456789012345680.0, 1e-5, 1e-6,
            5e-324, 2.2250738585072014e-308, 1.7976931348623157e308, -1.7976931348623157e308,
            float("nan"), float("inf"), float("-inf"), 3.141592653589793, 2.0**53, 2.0**53 + 2]


def f32_round(x):
    """The f32 nearest `x` (Python's pack rounds to nearest and refuses only
    past the f32 range)."""
    if not math.isfinite(x):
        return x
    try:
        return struct.unpack("<f", struct.pack("<f", x))[0]
    except OverflowError:
        return math.copysign(math.inf, x)


def f32_text(x):
    """`x` (an f32 value) as serde_json writes an f32: its own shortest
    digits, in the f64 layout."""
    if not math.isfinite(x):
        return "null"
    for p in range(1, 18):
        s = "%.*g" % (p, x)
        if f32_round(float(s)) == x:
            return ryu_text(float(s))
    return ryu_text(x)


class Val:
    """A value of a type, with its Kāra and Rust spellings and its JSON."""


def rand_value(rng, t):
    k = t.kind
    if k in INTS:
        lo, hi = INTS[k]
        c = rng.random()
        if c < 0.15:
            return lo
        if c < 0.3:
            return hi
        if c < 0.4:
            return 0
        return rng.randint(max(lo, -1000), min(hi, 100000)) if rng.random() < 0.6 else rng.randint(lo, hi)
    if k == "bool":
        return rng.random() < 0.5
    if k == "f64":
        if rng.random() < 0.5:
            return rng.choice(F64_EDGE)
        while True:
            x = struct.unpack("<d", struct.pack("<Q", rng.getrandbits(64)))[0]
            if math.isfinite(x):
                return x
    if k == "f32":
        if rng.random() < 0.5:
            return f32_round(rng.choice([0.0, -0.0, 0.1, 1.0, 3.4028234663852886e38, 1e-45, 16777217.0,
                                         float("nan"), float("inf"), 1e10, 1e-7]))
        while True:
            x = struct.unpack("<f", struct.pack("<I", rng.getrandbits(32)))[0]
            if math.isfinite(x):
                return x
    if k == "String":
        return "".join(rng.choice(STR_ALPHA) for _ in range(rng.randrange(0, 7)))
    if k == "char":
        return rng.choice(STR_ALPHA + ["x"])
    if k == "opt":
        return None if rng.random() < 0.3 else ("some", rand_value(rng, t.parts[0]))
    if k == "vec":
        return [rand_value(rng, t.parts[0]) for _ in range(rng.randrange(0, 4))]
    if k == "arr":
        return [rand_value(rng, t.parts[0]) for _ in range(t.n)]
    if k in ("smap", "hmap"):
        # Sorted: a set's order follows PYTHONHASHSEED, and the values below
        # draw from `rng` in key order, so a seed would not name one program.
        keys = sorted({"".join(rng.choice(STR_ALPHA) for _ in range(rng.randrange(0, 4))) for _ in range(rng.randrange(0, 4))})
        return {key: rand_value(rng, t.parts[0]) for key in keys}
    if k == "tup":
        return tuple(rand_value(rng, p) for p in t.parts)
    if k == "distinct":
        return rand_value(rng, t.d.base)
    if k == "struct":
        return {f.name: rand_value(rng, f.ty) for f in t.d.fields}
    if k == "enum":
        v = rng.choice(t.d.variants)
        if v.shape == "struct":
            return (v, {f.name: rand_value(rng, f.ty) for f in v.parts})
        return (v, [rand_value(rng, p) for p in v.parts])
    raise ValueError(k)


def rust_str(s):
    out = []
    for ch in s:
        if ch.isalnum() and ord(ch) < 128 or ch in " _-/":
            out.append(ch)
        else:
            out.append("\\u{%x}" % ord(ch))
    return '"' + "".join(out) + '"'


def kara_char(c):
    if c.isalnum() and ord(c) < 128:
        return f"'{c}'"
    return "'\\u{%x}'" % ord(c)


def f64_lit(x, lang):
    if math.isnan(x):
        return "f64.NAN" if lang == "k" else "f64::NAN"
    if math.isinf(x):
        s = "f64.INFINITY" if lang == "k" else "f64::INFINITY"
        return s if x > 0 else "-" + s
    r = repr(x)
    if "e" in r:
        m, e = r.split("e")
        if "." not in m:
            m += ".0"
        r = f"{m}e{e}"
    elif "." not in r:
        r += ".0"
    return f"({r})" if r.startswith("-") else r


def expr(t, v, lang):
    k = t.kind
    if k in INTS:
        lo, hi = INTS[k]
        if lang == "k":
            if v == lo and v != 0:
                return f"{k}.MIN"
            if v == hi:
                return f"{k}.MAX"
            return f"({v}{k})" if v < 0 else f"{v}{k}"
        return f"({v}{k})" if v < 0 else f"{v}{k}"
    if k == "bool":
        return "true" if v else "false"
    if k == "f64":
        return f64_lit(v, lang)
    if k == "f32":
        return f"({f64_lit(v, lang)} as f32)"
    if k == "String":
        return (kara_str(v) if lang == "k" else rust_str(v)) + ".to_string()"
    if k == "char":
        return kara_char(v)
    if k == "opt":
        return "None" if v is None else f"Some({expr(t.parts[0], v[1], lang)})"
    if k in ("vec", "arr"):
        items = ", ".join(expr(t.parts[0], x, lang) for x in v)
        if k == "vec":
            if lang == "k":
                return f"{{ let v: {t.kara()} = [{items}]; v }}" if v else "Vec.new()"
            return f"vec![{items}]"
        return f"[{items}]"
    if k in ("smap", "hmap"):
        if lang == "k":
            m = "SortedMap" if k == "smap" else "Map"
            ins = "".join(f" m.insert({kara_str(key)}.to_string(), {expr(t.parts[0], x, lang)});" for key, x in v.items())
            return f"{{ let mut m: {t.kara()} = {m}.new();{ins} m }}"
        m = "BTreeMap" if k == "smap" else "HashMap"
        items = ", ".join(f"({rust_str(key)}.to_string(), {expr(t.parts[0], x, lang)})" for key, x in v.items())
        return f"{{ let m: {t.rust()} = {m}::from([{items}]); m }}"
    if k == "tup":
        return "(" + ", ".join(expr(p, x, lang) for p, x in zip(t.parts, v)) + ")"
    if k == "distinct":
        return f"{t.d.name}({expr(t.d.base, v, lang)})"
    if k == "struct":
        fs = ", ".join(f"{f.name}: {expr(f.ty, v[f.name], lang)}" for f in t.d.fields)
        return f"{t.d.name} {{ {fs} }}"
    if k == "enum":
        var, payload = v
        sep = "." if lang == "k" else "::"
        head = f"{t.d.name}{sep}{var.name}"
        if var.shape == "unit":
            return head
        if var.shape == "struct":
            fs = ", ".join(f"{f.name}: {expr(f.ty, payload[f.name], lang)}" for f in var.parts)
            return f"{head} {{ {fs} }}"
        return head + "(" + ", ".join(expr(p, x, lang) for p, x in zip(var.parts, payload)) + ")"
    raise ValueError(k)


# ── The JSON a value is, as a tree the variants respell ───────────────


class Obj(list):
    """An object as (key, value) pairs; `struct` says whether its keys are a
    struct's fields (reordering them and adding unknown keys is allowed)."""

    def __init__(self, pairs, is_struct):
        super().__init__(pairs)
        self.is_struct = is_struct


class Num:
    def __init__(self, text):
        self.text = text


class NullFloat:
    """A NaN or an infinity, written `null`: it does not read back."""


def has_null_float(n):
    if isinstance(n, NullFloat):
        return True
    if isinstance(n, Obj):
        return any(has_null_float(v) for _, v in n)
    if isinstance(n, list):
        return any(has_null_float(v) for v in n)
    return False


def tree(t, v):
    k = t.kind
    if k in INTS:
        return Num(str(v))
    if k == "bool":
        return v
    if k == "f64":
        return NullFloat() if not math.isfinite(v) else Num(ryu_text(v))
    if k == "f32":
        return NullFloat() if not math.isfinite(v) else Num(f32_text(v))
    if k in ("String", "char"):
        return v
    if k == "opt":
        return None if v is None else tree(t.parts[0], v[1])
    if k in ("vec", "arr"):
        return [tree(t.parts[0], x) for x in v]
    if k == "tup":
        return [tree(p, x) for p, x in zip(t.parts, v)]
    if k in ("smap", "hmap"):
        return Obj([(key, tree(t.parts[0], v[key])) for key in sorted(v)], False)
    if k == "distinct":
        return tree(t.d.base, v)
    if k == "struct":
        return Obj([(f.wire, tree(f.ty, v[f.name])) for f in t.d.fields if not f.skip], True)
    if k == "enum":
        var, payload = v
        tg = t.d.tagging
        if var.shape == "unit":
            body = None
        elif var.shape == "struct":
            body = Obj([(f.wire, tree(f.ty, payload[f.name])) for f in var.parts], True)
        elif var.shape == "new":
            body = tree(var.parts[0], payload[0])
        else:
            body = [tree(p, x) for p, x in zip(var.parts, payload)]
        if tg == "external":
            return var.wire if var.shape == "unit" else Obj([(var.wire, body)], False)
        if tg == "untagged":
            return body
        tag = tg[1]
        if var.shape == "unit":
            return Obj([(tag, var.wire)], False)
        return Obj([(tag, var.wire)] + list(body), True)
    raise ValueError(k)


def ascii_esc(s):
    out = ['"']
    for ch in s:
        o = ord(ch)
        if ch in '"\\' or o < 0x20:
            out.append(esc(ch)[1:-1])
        elif o < 0x80:
            out.append(ch)
        elif o < 0x10000:
            out.append("\\u%04X" % o)
        else:
            o -= 0x10000
            out.append("\\u%04x\\u%04x" % (0xD800 + (o >> 10), 0xDC00 + (o & 0x3FF)))
    out.append('"')
    return "".join(out)


UNKNOWN = '"zz_unknown":[1,{"a":null,"b":[true,"x\\u00e9"]},-0.5e3]'


def render(n, mode="compact", ind=0, drop_optional=None):
    """`n` as text. modes: compact, pretty, shuffled (struct fields
    reversed, an unknown key first and last), ascii (\\u escapes)."""
    s = (lambda x: ascii_esc(x)) if mode == "ascii" else esc
    if n is None or isinstance(n, NullFloat):
        return "null"
    if n is True:
        return "true"
    if n is False:
        return "false"
    if isinstance(n, Num):
        return n.text
    if isinstance(n, str):
        return s(n)
    nl, pad, pad1 = ("\n", "  " * ind, "  " * (ind + 1)) if mode == "pretty" else ("", "", "")
    if isinstance(n, Obj):
        pairs = list(n)
        if mode == "shuffled" and n.is_struct:
            pairs = pairs[::-1]
        parts = [f"{pad1}{s(k)}:{' ' if mode == 'pretty' else ''}{render(v, mode, ind + 1)}" for k, v in pairs]
        if mode == "shuffled" and n.is_struct:
            parts = [UNKNOWN] + parts + [UNKNOWN.replace("zz_", "zy_")]
        if not parts:
            return "{}"
        return "{" + nl + ("," + nl).join(parts) + nl + pad + "}"
    if isinstance(n, list):
        if not n:
            return "[]"
        return "[" + nl + ("," + nl).join(pad1 + render(x, mode, ind + 1) for x in n) + nl + pad + "]"
    raise ValueError(n)


def drop_optional(t, v_tree):
    """The top-level struct's text without its `Option` fields that are
    `None` and its defaulted fields: both read back as left out."""
    if t.kind != "struct" or not isinstance(v_tree, Obj):
        return None
    keep = []
    dropped = False
    for f, (k, x) in zip([f for f in t.d.fields if not f.skip], v_tree):
        if (f.ty.kind == "opt" and x is None) or f.default is not None:
            dropped = True
            continue
        keep.append((k, x))
    return Obj(keep, True) if dropped else None


# ── Programs ─────────────────────────────────────────────────────────


def kara_defs(defs):
    out = []
    for d in defs:
        out.append("#[derive(Serialize, Deserialize)]")
        if isinstance(d, DistinctDef):
            out.append(f"distinct type {d.name} = {d.base.kara()};")
        elif isinstance(d, StructDef):
            out.append(f"struct {d.name} {{")
            for f in d.fields:
                if f.rename:
                    out.append(f"    #[serde(rename: {kara_str(f.rename)})]")
                if f.skip:
                    out.append("    #[serde(skip)]")
                if f.default is not None:
                    out.append("    #[serde(default)]" if f.default == "" else f"    #[serde(default: {f.default})]")
                out.append(f"    {f.name}: {f.ty.kara()},")
            out.append("}")
        else:
            if d.tagging == "untagged":
                out.append("#[serde(untagged)]")
            elif d.tagging != "external":
                out.append(f"#[serde(tag: {kara_str(d.tagging[1])})]")
            out.append(f"enum {d.name} {{")
            for v in d.variants:
                if v.rename:
                    out.append(f"    #[serde(rename: {kara_str(v.rename)})]")
                if v.shape == "unit":
                    out.append(f"    {v.name},")
                elif v.shape == "struct":
                    fs = ", ".join(("" if not f.rename else f"#[serde(rename: {kara_str(f.rename)})] ")
                                   + f"{f.name}: {f.ty.kara()}" for f in v.parts)
                    out.append(f"    {v.name} {{ {fs} }},")
                else:
                    out.append(f"    {v.name}(" + ", ".join(p.kara() for p in v.parts) + "),")
            out.append("}")
    return "\n".join(out)


def rust_defs(defs):
    out = []
    dflt = []
    for d in defs:
        out.append("#[derive(Serialize, Deserialize)]")
        if isinstance(d, DistinctDef):
            out.append("#[serde(transparent)]")
            out.append(f"struct {d.name}({d.base.rust()});")
        elif isinstance(d, StructDef):
            out.append(f"struct {d.name} {{")
            for f in d.fields:
                attrs = []
                if f.rename:
                    attrs.append(f"rename = {rust_str(f.rename)}")
                if f.skip:
                    attrs.append("skip")
                if f.default == "":
                    attrs.append("default")
                elif f.default is not None:
                    fn = f"dflt_{d.name}_{f.name}"
                    dflt.append(f"fn {fn}() -> {f.ty.rust()} {{ {f.default} }}")
                    attrs.append(f'default = "{fn}"')
                if attrs:
                    out.append(f"    #[serde({', '.join(attrs)})]")
                out.append(f"    {f.name}: {f.ty.rust()},")
            out.append("}")
        else:
            if d.tagging == "untagged":
                out.append("#[serde(untagged)]")
            elif d.tagging != "external":
                out.append(f"#[serde(tag = {rust_str(d.tagging[1])})]")
            out.append(f"enum {d.name} {{")
            for v in d.variants:
                if v.rename:
                    out.append(f"    #[serde(rename = {rust_str(v.rename)})]")
                if v.shape == "unit":
                    out.append(f"    {v.name},")
                elif v.shape == "struct":
                    fs = ", ".join(("" if not f.rename else f"#[serde(rename = {rust_str(f.rename)})] ")
                                   + f"{f.name}: {f.ty.rust()}" for f in v.parts)
                    out.append(f"    {v.name} {{ {fs} }},")
                else:
                    out.append(f"    {v.name}(" + ", ".join(p.rust() for p in v.parts) + "),")
            out.append("}")
    return "\n".join(out + dflt)


def kara_case(i, t, v, reads):
    """`reads`: (label, text) pairs read into `t` and written again."""
    lines = ["    {", f"        let v: {t.kara()} = {expr(t, v, 'k')};",
             "        let s = Json.serialize(v);", f'        println(f"{i} S {{s}}");',
             f"        let r: Result[{t.kara()}, DeserializeError] = Json.deserialize(s);",
             f'        match r {{ Ok(b) => println(f"{i} R {{Json.serialize(b)}}"), Err(e) => println(f"{i} R E {{e}}") }}']
    for label, text in reads:
        lines += [f"        let r: Result[{t.kara()}, DeserializeError] = Json.deserialize({kara_str(text)});",
                  f'        match r {{ Ok(b) => println(f"{i} {label} {{Json.serialize(b)}}"), '
                  f'Err(e) => println(f"{i} {label} E {{e}}") }}']
    lines.append("    }")
    return "\n".join(lines)


def rust_case(i, t, v, reads):
    lines = ["    {", f"        let v: {t.rust()} = {expr(t, v, 'r')};",
             "        let s = serde_json::to_string(&v).unwrap();", f'        println!("{i} S {{}}", s);',
             f"        let r: Result<{t.rust()}, _> = serde_json::from_str(&s);",
             f'        match r {{ Ok(b) => println!("{i} R {{}}", serde_json::to_string(&b).unwrap()), '
             f'Err(e) => println!("{i} R E {{}}", e) }}']
    for label, text in reads:
        lines += [f"        let r: Result<{t.rust()}, _> = serde_json::from_str({rust_str(text)});",
                  f'        match r {{ Ok(b) => println!("{i} {label} {{}}", serde_json::to_string(&b).unwrap()), '
                  f'Err(e) => println!("{i} {label} E {{}}", e) }}']
    lines.append("    }")
    return "\n".join(lines)


ORACLE_TOML = """[package]
name = "json_oracle"
version = "0.1.0"
edition = "2021"
publish = false

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = { version = "1", features = ["preserve_order", "float_roundtrip"] }

[workspace]
"""


def run_oracle(src):
    d = Path(os.environ.get("JSON_ORACLE_DIR", ROOT / "target/json-oracle"))
    (d / "src").mkdir(parents=True, exist_ok=True)
    (d / "Cargo.toml").write_text(ORACLE_TOML)
    (d / "src/main.rs").write_text(src)
    r = subprocess.run(["cargo", "run", "--offline", "--release", "-q"], cwd=d, capture_output=True,
                       text=True, timeout=1800)
    if r.returncode != 0:
        sys.exit("the serde_json oracle did not run:\n" + r.stderr[-4000:])
    return r.stdout


# ── Errors json.md words itself ──────────────────────────────────────


def col(prefix):
    """The 1-based byte column just past `prefix`, on line 1."""
    return len(prefix.encode()) + 1


WANT = {"i64": "an integer", "i32": "an integer", "u8": "an unsigned integer", "u16": "an unsigned integer",
        "u32": "an unsigned integer", "u64": "an unsigned integer", "bool": "a boolean", "f64": "a number",
        "f32": "a number", "String": "a string", "char": "a string"}
WRONG = {"a string": '"w"', "a boolean": "true", "null": "null", "an object": "{}", "an array": "[1]", "12": "12",
         "-3.5": "-3.5"}


def scalar_kind_of(text):
    return {"\"": "a string", "t": "a boolean", "f": "a boolean", "n": "null", "{": "an object",
            "[": "an array"}.get(text[0])


def error_cases(rng, t, v, canon_tree):
    """(label, text, expected message) for the errors json.md words, built
    on a top-level struct's canonical text."""
    if t.kind != "struct" or not isinstance(canon_tree, Obj):
        return []
    fields = [f for f in t.d.fields if not f.skip]
    pairs = list(canon_tree)
    out = []

    def text_with(idx, new_val):
        pre = "{" + ",".join(f"{esc(k)}:{render(x)}" for k, x in pairs[:idx])
        pre += ("," if idx else "") + f"{esc(pairs[idx][0])}:"
        post = ",".join([""] + [f"{esc(k)}:{render(x)}" for k, x in pairs[idx + 1:]]) + "}"
        return pre, pre + new_val + post

    for idx, f in enumerate(fields):
        k = f.ty.kind
        if k == "distinct":
            k = f.ty.d.base.kind
        if k in WANT:
            want = WANT[k]
            # A number where another number belongs is not a wrong kind: json.md
            # words no message for `-3.5` read as an integer.
            choices = [w for w in WRONG if w != want and not (want in ("a number", "an integer",
                                                                       "an unsigned integer") and w in ("12", "-3.5"))]
            w = rng.choice(choices)
            pre, text = text_with(idx, WRONG[w])
            out.append(("W", text, f"{f.wire}: expected {want}, found {w} at line 1 column {col(pre)}"))
        if k in ("u8", "u16", "u32"):
            big = INTS[k][1] + 1
            pre, text = text_with(idx, str(big))
            out.append(("O", text, f"{f.wire}: {big} is out of range for {k} at line 1 column {col(pre) + len(str(big)) - 1}"))
        if k == "i32":
            big = INTS[k][1] + 1
            pre, text = text_with(idx, str(big))
            out.append(("O", text, f"{f.wire}: {big} is out of range for i32 at line 1 column {col(pre) + len(str(big)) - 1}"))
        if k == "char":
            pre, text = text_with(idx, '"xy"')
            out.append(("C", text, f'{f.wire}: expected one character, found "xy" at line 1 column {col(pre) + 3}'))
        if k == "arr":
            n = f.ty.n
            m = n + 1 if rng.random() < 0.5 or n == 1 else n - 1
            elem = render(tree(f.ty.parts[0], rand_value(rng, f.ty.parts[0])))
            arr = "[" + ",".join([elem] * m) + "]"
            if True:
                pre, text = text_with(idx, arr)
                out.append(("A", text, f"{f.wire}: expected an array of {n} elements, found {m} at line 1 column {col(pre) + len(arr.encode()) - 1}"))
        if f.default is None and k != "opt":
            text = "{" + ",".join(f"{esc(kk)}:{render(x)}" for j, (kk, x) in enumerate(pairs) if j != idx) + "}"
            out.append(("M", text, f"missing field `{f.wire}`"))
        if k == "struct":
            inner = [g for g in f.ty.d.fields if not g.skip and g.default is None and g.ty.kind != "opt"]
            if inner:
                g = rng.choice(inner)
                sub = Obj([(kk, x) for kk, x in pairs[idx][1] if kk != g.wire], True)
                _, text = text_with(idx, render(sub))
                out.append(("N", text, f"{f.wire}: missing field `{g.wire}`"))
    if pairs:
        # A repeated field, at the end of its second name.
        k0, x0 = pairs[0]
        body = ",".join(f"{esc(k)}:{render(x)}" for k, x in pairs)
        pre = "{" + body + "," + esc(k0)
        out.append(("D", pre + ":" + render(x0) + "}", f"duplicate field `{k0}` at line 1 column {col(pre) - 1}"))
    return out


def syntax_cases(canon):
    """Texts that are not JSON: (label, text, expected message or None for
    serde_json's)."""
    out = [("T", canon + " x"), ("T", canon + "1"), ("U", canon[:-1])]
    # A bad escape in the last string value, where a field path is being
    # read: text that is not JSON reads as `parse` reports it (json.md).
    j = canon.rfind(':"')
    if j >= 0:
        out.append(("X", canon[:j + 2] + "\\q" + canon[j + 2:]))
    i = canon.find('"')
    if i >= 0:
        out.append(("X", canon[:i + 1] + "\\q" + canon[i + 1:]))
        out.append(("X", canon[:i + 1] + "\\u12g4" + canon[i + 1:]))
        out.append(("X", canon[:i + 1] + "\x01" + canon[i + 1:]))
    if canon.startswith("{") and len(canon) > 2:
        # Nesting past 127 is text `Json.parse` refuses, at the container
        # that opens the 128th level, so `Json.deserialize` refuses it with
        # that message whatever the type (json.md). serde_json refuses it
        # only where it buffers the value (an internally tagged or untagged
        # enum) and skips it under an unknown key of a struct.
        deep = "[" * 130 + "]" * 130
        ok = "[" * 120 + "]" * 120
        pre = '{"zz_deep":'
        out.append(("Y", pre + deep + "," + canon[1:],
                    f"recursion limit exceeded at line 1 column {len(pre) + 127}"))
        out.append(("Y", pre + ok + "," + canon[1:]))
    return [x if len(x) == 3 else (*x, None) for x in out]


# ── Main ─────────────────────────────────────────────────────────────


def equivalent(a, b):
    try:
        return json.loads(a) == json.loads(b)
    except ValueError:
        return False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--types", type=int, default=24, help="top-level types per program")
    ap.add_argument("--cases", type=int, default=3, help="values per type")
    ap.add_argument("--depth", type=int, default=2)
    ap.add_argument("--lanes", default="interp,build")
    ap.add_argument("--keep", help="write the two programs here")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    g = Gen(rng)
    tops = []
    for _ in range(args.types):
        tops.append(T("struct", d=g.struct(args.depth)) if rng.random() < 0.7 else g.ty(args.depth))
    k_cases, r_cases, meta = [], [], {}
    i = 0
    for t in tops:
        for _ in range(args.cases):
            v = rand_value(rng, t)
            tr = tree(t, v)
            canon = render(tr)
            reads = [("VP", render(tr, "pretty")), ("VS", render(tr, "shuffled")), ("VA", render(tr, "ascii"))]
            dropped = drop_optional(t, tr)
            if dropped is not None:
                reads.append(("VO", render(dropped)))
            errs = error_cases(rng, t, v, tr) if not t.unordered() and not has_null_float(tr) else []
            for n, (lab, text, want) in enumerate(errs):
                reads.append((f"E{lab}{n}", text))
            syn = syntax_cases(canon)
            for n, (lab, text, _) in enumerate(syn):
                reads.append((f"Q{lab}{n}", text))
            k_cases.append(kara_case(i, t, v, reads))
            r_cases.append(rust_case(i, t, v, reads))
            errwant = {f"E{lab}{n}": want for n, (lab, _, want) in enumerate(errs)}
            errwant.update({f"Q{lab}{n}": want for n, (lab, _, want) in enumerate(syn) if want})
            meta[i] = (t, canon, errwant)
            i += 1
    defs = g.defs
    kara = "import std.json.{Json};\n\n" + kara_defs(defs) + "\n\nfn main() {\n" + "\n".join(k_cases) + "\n}\n"
    rust = ("#![allow(dead_code, non_camel_case_types, unused_variables, unused_parens, clippy::all)]\n"
            "use serde::{Deserialize, Serialize};\nuse std::collections::{BTreeMap, HashMap};\n\n"
            + rust_defs(defs) + "\n\nfn main() {\n" + "\n".join(r_cases) + "\n}\n")
    if args.keep:
        Path(args.keep).mkdir(parents=True, exist_ok=True)
        (Path(args.keep) / "main.kara").write_text(kara)
        (Path(args.keep) / "main.rs").write_text(rust)
    oracle = {}
    for line in run_oracle(rust).split("\n"):
        if not line:
            continue
        n, label, rest = line.split(" ", 2)
        oracle[(int(n), label)] = rest
    rep = Report("json_model")
    # The model's own text must be serde_json's, or its error positions are
    # computed on the wrong text.
    for n, (t, canon, _) in meta.items():
        got = oracle[(n, "S")]
        if not t.unordered() and not t.has_f32() and got != canon:
            rep.failed.append(f"[model] case {n}: the model's text {canon!r} is not serde_json's {got!r}")
    res = run(kara, backends=tuple(args.lanes.split(",")), timeout=1800)
    if res["check"][0] != 0:
        rep.failed.append("check refused the program:\n" + res["check"][1] + res["check"][2][-4000:])
        rep.finish()
    for lane in ("interp", "build", "asan"):
        for code, stdout, stderr in res.get(lane, []):
            if code != 0:
                rep.failed.append(f"[{lane}] exit {code}: {stderr[-2000:]}")
            got = {}
            for line in stdout.split("\n"):
                if not line:
                    continue
                n, label, rest = line.split(" ", 2)
                got[(int(n), label)] = rest
            for key, want in oracle.items():
                n, label = key
                t, canon, errwant = meta[n]
                have = got.get(key)
                tag = f"[{lane}] case {n} {label} ({t.kara()})"
                if have is None:
                    rep.failed.append(f"{tag}: no line")
                    continue
                if label in errwant:
                    w = "E " + errwant[label]
                    if have == w:
                        rep.passed += 1
                    else:
                        rep.failed.append(f"{tag}: got {have!r}, want {w!r} (serde_json: {want!r})")
                    continue
                if want.startswith("E "):
                    msg = want[2:]
                    semantic = msg.startswith(("invalid type", "invalid value", "missing field", "duplicate field",
                                               "invalid length", "unknown variant", "data did not match",
                                               "unknown field", "expected value", "invalid number"))
                    if not have.startswith("E "):
                        rep.failed.append(f"{tag}: got {have!r}, serde_json refuses it: {msg!r}")
                    elif not semantic and have[2:] != msg:
                        rep.failed.append(f"{tag}: got {have!r}, want serde_json's {msg!r}")
                    else:
                        rep.passed += 1
                    continue
                if t.has_f32() and not t.unordered() and label == "S":
                    # json.md's text, not serde_json's: the model's.
                    if have == canon:
                        rep.passed += 1
                    else:
                        rep.failed.append(f"{tag}: got {have!r}, want json.md's {canon!r} (serde_json: {want!r})")
                    continue
                if have == want or ((t.unordered() or t.has_f32()) and equivalent(have, want)):
                    rep.passed += 1
                else:
                    rep.failed.append(f"{tag}: got {have!r}, want {want!r}")
    rep.finish()


if __name__ == "__main__":
    main()
