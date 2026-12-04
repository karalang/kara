#!/usr/bin/env python3
"""Fourteenth generator: gen14.py <seed>. Packages. Prints one JSON object:
{"files": {relative path: text}, "expect": {"ok": bool, "code": "E0111" or
null, "warn": "W0328" or null, "stdout": text or null, "why": text}}. The tree is two packages: `app`
(an executable) and `lib` (a library), which app depends on by path. Optional
extras are a `tools` dependency hidden by a local module of the same name and
a `[link]` table on lib.

Content: nested modules with `pub`, default and `private` items (functions,
a struct, a generic function), `pub import` re-exports, wildcard imports,
`as` renames, and generic lib items instantiated at app types. On top of
this sits at most one deliberate violation, whose expected refusal code
comes from design.md §4:
- E0111: a private item from another directory, or a dependency's non-pub item
- E0223: an import cycle (a `_test.kara` file's imports are exempt)
- E0124: a name two wildcards both supply, used
- E0221: a non-pub type in a pub signature
A program with no violation must check, and every lane must print the
expected stdout, computed here."""
import json, random, sys

MODS = ["util", "util/text", "db", "db/conn", "db/pool", "net/http"]


def manifest(name, deps="", link=""):
    s = f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2026"\n'
    if deps:
        s += "\n[dependencies]\n" + deps
    if link:
        s += "\n[link]\n" + link
    return s


def dirof(mod):
    return mod.rsplit("/", 1)[0] if "/" in mod else ""


def dotted(mod):
    return mod.replace("/", ".")


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.files = {}
        self.items = {}   # (pkg, mod) -> list of (name, vis, value)
        self.uses = []    # (expr, value) for main
        self.imports = []
        self.expect = {"ok": True, "code": None, "why": ""}
        self.k = 0

    def fresh(self, p):
        self.k += 1
        return f"{p}{self.k}"

    def add_fn(self, pkg, mod, vis, value=None):
        name = self.fresh("fn")
        value = self.r.randint(1, 99) if value is None else value
        self.items.setdefault((pkg, mod), []).append((name, vis, value))
        return name, value

    def violate(self, code, why):
        if self.expect["ok"] and code == self.target:
            self.expect = {"ok": False, "code": code, "why": why}
            return True
        return False

    def visible(self, vis, from_pkg, from_mod, pkg, mod):
        if vis == "pub":
            return True
        if from_pkg != pkg:
            return False
        if vis == "":
            return True
        return dirof(from_mod) == dirof(mod)  # private: same directory; main/lib entries are in src/

    def build(self):
        r = self.r
        # the one violation this seed may carry (None: a clean program)
        self.target = r.choice([None] * 5 + ["E0111"] * 2 + ["E0124", "E0221", "E0223"])
        mods = r.sample(MODS, r.randint(2, 4))
        lib_mods = r.sample(["inner/deep", "inner", "algo", "algo/sort"], r.randint(1, 2))
        # items in app modules and lib modules
        for m in mods:
            for _ in range(r.randint(1, 3)):
                self.add_fn("app", m, r.choice(["pub", "", "private"]))
        for m in lib_mods:
            for _ in range(r.randint(1, 3)):
                self.add_fn("lib", m, r.choice(["pub", "pub", "", "private"]))
        lib_root = [self.add_fn("lib", "", "pub") for _ in range(r.randint(0, 2))]
        main_src = []
        lib_src_extra = []
        # main imports: visible ones always, plus maybe one invisible (E0111)
        for (pkg, mod), its in list(self.items.items()):
            for name, vis, val in its:
                if pkg == "app":
                    path = (dotted(mod) + "." if mod else "") + name
                else:
                    path = "lib." + (dotted(mod) + "." if mod else "") + name
                ok = self.visible(vis, "app", "main", pkg, mod)
                if ok and r.random() < 0.7:
                    alias = self.fresh("al") if r.random() < 0.3 else None
                    self.imports.append(f"import {path}" + (f" as {alias}" if alias else "") + ";")
                    self.uses.append((f"{alias or name}()", val))
                elif not ok and r.random() < 0.15:
                    if self.violate("E0111", f"main imports {vis or 'default'} {path} from {pkg}"):
                        self.imports.append(f"import {path};")
                        self.uses.append((f"{name}()", val))
        # cross-module calls inside app: a module calls another's item
        for m in mods:
            others = [(mm, it) for (pk, mm), its in self.items.items() if pk == "app" and mm != m for it in its]
            if not others or r.random() < 0.4:
                continue
            mm, (name, vis, val) = r.choice(others)
            if self.reaches(mm, m):
                continue  # an edge m -> mm would close a cycle
            ok = self.visible(vis, "app", m, "app", mm)
            if not ok and not self.violate("E0111", f"{m} imports private {mm}.{name} from another directory"):
                continue
            wrapper = self.fresh("w")
            self.files.setdefault(("app", m), []).append(f"import {dotted(mm)}.{name};")
            self.items.setdefault(("app", m), []).append((wrapper, "", val))
            self.extra_fn(("app", m), f"fn {wrapper}() -> i64 {{ {name}() }}")
            self.imports.append(f"import {dotted(m)}.{wrapper};")
            self.uses.append((f"{wrapper}()", val))
            self.edges.add((m, mm))
        # re-export from lib root
        if r.random() < 0.6:
            cand = [(m, it) for (pk, m), its in self.items.items() if pk == "lib" and m for it in its]
            if cand:
                m, (name, vis, val) = r.choice(cand)
                ok = self.visible(vis, "lib", "lib", "lib", m)
                if ok and vis != "pub":
                    # design.md § Re-exports: a re-export never widens
                    # visibility. The `pub import` warns W0328, and a
                    # dependent's import of it is E0111.
                    lib_src_extra.append(f"pub import {dotted(m)}.{name} as re_{name};")
                    self.warn = "W0328"
                    if r.random() < 0.7 and self.violate("E0111", f"app imports lib's re-export of {vis or 'default'} {m}.{name}"):
                        # B-2026-12-04-2: the E0111 names the re-export and the definition
                        self.expect["sites"] = [f"`lib.re_{name}` re-exports `{name}` from `lib.{dotted(m)}`",
                                                "lib/src/lib.kara", f"{m}.kara"]
                        self.imports.append(f"import lib.re_{name};")
                        self.uses.append((f"re_{name}()", val))
                elif ok or self.violate("E0111", f"lib re-exports {vis or 'default'} {m}.{name} it cannot see"):
                    lib_src_extra.append(f"pub import {dotted(m)}.{name} as re_{name};")
                    self.imports.append(f"import lib.re_{name};")
                    self.uses.append((f"re_{name}()", val))
        # wildcard pair
        if r.random() < (0.9 if self.target == "E0124" else 0.35) and len(mods) >= 2:
            a, b = r.sample(mods, 2)
            va, vb = r.randint(1, 50), r.randint(51, 99)
            self.extra_fn(("app", a), "pub fn dup() -> i64 { %d }" % va)
            self.extra_fn(("app", b), "pub fn dup() -> i64 { %d }" % vb)
            self.imports += [f"import {dotted(a)}.*;", f"import {dotted(b)}.*;"]
            if self.target != "E0124" and r.random() < 0.5 or self.target == "E0124" and r.random() < 0.2:
                self.imports.append(f"import {dotted(a)}.dup;")
                self.uses.append(("dup()", va))
            elif self.violate("E0124", f"dup from both {a}.* and {b}.*"):
                self.uses.append(("dup()", va))
        # generic lib items at app types
        g = r.random() < 0.6
        if g:
            lib_src_extra.append("pub fn twice[T: Clone](x: own T) -> (T, T) { (x.clone(), x) }")
            lib_src_extra.append("pub struct Boxed[T] { pub v: T }")
            lib_src_extra.append("pub fn unbox[T](b: own Boxed[T]) -> T { b.v }")
            self.imports.append("import lib.{twice, unbox, Boxed};")
            self.app_types = True
            self.uses.append(("{ let (p, q) = twice(4); p + q }", 8))
            self.uses.append(("{ let (s, t) = twice(\"ab\".to_string()); s.len() + t.len() }", 4))
            self.uses.append(("unbox(Boxed { v: Local { n: 6 } }).n", 6))
        # E0221
        if r.random() < 0.5 and self.violate("E0221", "lib's pub fn returns its default-visibility type"):
            lib_src_extra.append("struct Hidden { n: i64 }\npub fn hidden() -> Hidden { Hidden { n: 1 } }")
        # cycle, maybe through a test file (exempt)
        if r.random() < (0.9 if self.target == "E0223" else 0.3) and len(mods) >= 2:
            a, b = r.sample(mods, 2)
            if self.reaches(b, a):
                a, b = b, a
            fa, _ = self.add_fn("app", a, "pub", 1)
            fb, _ = self.add_fn("app", b, "pub", 2)
            if r.random() < (0.8 if self.target == "E0223" else 0.2):
                self.files.setdefault(("app", a), []).append(f"import {dotted(b)}.{fb};")
                self.extra_fn(("app", a), f"fn use_{fa}() -> i64 {{ {fb}() }}")
                self.files.setdefault(("app", b), []).append(f"import {dotted(a)}.{fa};")
                self.extra_fn(("app", b), f"fn use_{fb}() -> i64 {{ {fa}() }}")
                if not self.violate("E0223", f"{a} and {b} import each other"):
                    self.files[("app", a)].pop(); self.files[("app", b)].pop()
                    self.fns[("app", a)].pop(); self.fns[("app", b)].pop()
            else:  # a imports b; b's test file imports a: exempt
                self.files.setdefault(("app", a), []).append(f"import {dotted(b)}.{fb};")
                self.extra_fn(("app", a), f"fn use_{fa}() -> i64 {{ {fb}() }}")
                self.edges.add((a, b))
                self.test_files[b] = f"import {dotted(a)}.{fa};\n\ntest \"cycle through a test is exempt\" {{\n    assert_eq({fa}(), 1);\n}}\n"
        # local module hides the dependency `tools`
        if r.random() < 0.3:
            self.tools = True
            self.extra_fn(("app", "tools"), "pub fn which() -> i64 { 1 }")
            self.imports.append("import tools.which;")
            self.uses.append(("which()", 1))
        # [link] on lib
        if r.random() < 0.25:
            self.link = r.choice(["z", "m"])
            if self.link == "z":
                lib_src_extra.append('unsafe extern "C" { pure fn compressBound(n: u64) -> u64; }\npub fn bound(n: i64) -> i64 { unsafe { compressBound(n as u64) as i64 } }')
                self.imports.append("import lib.bound;")
                n = r.choice([0, 100, 5000, 1 << 20])
                self.uses.append((f"bound({n})", n + (n >> 12) + (n >> 14) + (n >> 25) + 13))
            else:
                # glibc's libm.so is a GNU ld script: `karac run` must follow it (B-2026-12-03-90)
                lib_src_extra.append('unsafe extern "C" { pure fn lround(x: f64) -> i64; }\npub fn rnd(n: i64) -> i64 { unsafe { lround(n as f64 / 4.0) } }')
                self.imports.append("import lib.rnd;")
                n = r.choice([-10, -6, -2, 0, 2, 6, 9, 10, 1001])
                q, rem = divmod(abs(n), 4)
                self.uses.append((f"rnd({n})", (1 if n >= 0 else -1) * (q + (1 if rem >= 2 else 0))))
        return self.render(lib_src_extra)

    def reaches(self, x, y):
        seen, todo = set(), [x]
        while todo:
            n = todo.pop()
            if n == y:
                return True
            if n not in seen:
                seen.add(n)
                todo += [b for a, b in self.edges if a == n]
        return False

    def extra_fn(self, key, text):
        self.fns.setdefault(key, []).append(text)

    def render(self, lib_src_extra):
        files = {}
        for (pkg, mod), its in self.items.items():
            body = list(self.files.get((pkg, mod), []))
            body += [f"{vis + ' ' if vis else ''}fn {n}() -> i64 {{ {v} }}" for n, vis, v in its
                     if not any(t.startswith(f"fn {n}()") for t in self.fns.get((pkg, mod), []))]
            body += self.fns.get((pkg, mod), [])
            if pkg == "lib" and mod == "":
                continue
            files[f"{pkg}/src/{mod}.kara"] = "\n".join(body) + "\n"
        for (pkg, mod), fs in self.fns.items():
            if (pkg, mod) not in self.items:
                files[f"{pkg}/src/{mod}.kara"] = "\n".join(list(self.files.get((pkg, mod), [])) + fs) + "\n"
        root = [f"pub fn {n}() -> i64 {{ {v} }}" for n, _, v in self.items.get(("lib", ""), [])]
        files["lib/src/lib.kara"] = "\n".join(lib_src_extra + root) + "\n"
        for m, t in self.test_files.items():
            files[f"app/src/{m}_test.kara"] = t
        deps = 'lib = { path = "../lib" }\n'
        if self.tools:
            deps += 'tools = { path = "../tools" }\n'
            files["tools/kara.toml"] = manifest("tools")
            files["tools/src/lib.kara"] = "pub fn which() -> i64 { 2 }\n"
        files["app/kara.toml"] = manifest("app", deps)
        files["lib/kara.toml"] = manifest("lib", link=f'libs = ["{self.link}"]\n' if self.link else "")
        main = list(dict.fromkeys(self.imports))
        main.append("struct Local { n: i64 }")
        main.append("fn main() {")
        main.append("    let mut total = 0;")
        for i, (e, v) in enumerate(self.uses):
            main.append(f"    let v{i}: i64 = {e};")
            main.append(f"    println(f\"u{i} {{v{i}}}\");")
            main.append(f"    total += v{i};")
        main.append("    println(f\"total {total}\");")
        main.append("}")
        files["app/src/main.kara"] = "\n".join(main) + "\n"
        exp = dict(self.expect)
        exp["warn"] = self.warn
        if exp["ok"]:
            vals = [v for _, v in self.uses]
            exp["stdout"] = "".join(f"u{i} {v}\n" for i, v in enumerate(vals)) + f"total {sum(vals)}\n"
        else:
            exp["stdout"] = None
        return {"files": files, "expect": exp}


def generate(seed):
    g = Gen(seed)
    g.fns, g.test_files, g.edges = {}, {}, set()
    g.tools = g.link = False
    g.warn = None
    return g.build()


if __name__ == "__main__":
    print(json.dumps(generate(int(sys.argv[1])), indent=1, ensure_ascii=False))
