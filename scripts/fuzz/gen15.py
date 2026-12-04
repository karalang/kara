#!/usr/bin/env python3
"""Fifteenth generator: gen15.py <seed>. Effects. Prints one JSON object:
{"source": text, "expect": {"sets": {fn: [atom]}, "e0400": [pub fn],
"errors": {code: count}, "why": [text]}}.

A call graph of private functions f<i>(n: i64) over leaves whose effects
design.md §12 and the library pages fix (println, fs reads and writes, the
clock, sleep, a Mutex lock and a channel recv on locals, `pure`, declared
and undeclared `extern` functions, env, user resources behind `pub fn`s,
a Pool whose factory reaches a node, `acquire` adding `suspends`). Edges are direct calls, closures and
named functions through a private higher-order function with no clause or
with a spelled clause, trait methods through a bound with and without a
clause, std function values (B-2026-12-03-49) and pool factories. Calls
are guarded by `if n > 0` and pass `n - 1`, so cycles are allowed and the
sets are a least fixed point. pub functions declare a clause that is the
computed set, a superset, or a set missing one atom (E0400 for that fn).

The oracle is the computed set, without the default-permitted atoms
(allocates, panics): `karac query effects` must infer it for every f<i>,
p<j> and main, and `karac check` must refuse with E0400 exactly the pub
fns whose clause does not cover it (a declared `blocks` covers
`suspends`). A spelled slot (closure clause, trait ceiling) that the
argument or impl exceeds is E0404 or E0230, and those seeds expect it."""
import json, random, sys

TOP = "*"  # every effect: an undeclared extern (core-semantics §12 item 2)

# name -> (definition, atoms)
LEAVES = {
    "l_print": ("fn l_print() { println(1); }", {"writes(Stdout)"}),
    "l_read": ('fn l_read() -> bool { fs.read_to_string("nope").is_ok() }', {"reads(FileSystem)", "blocks"}),
    "l_write": ('fn l_write() -> bool { fs.write("nope", "x").is_ok() }', {"writes(FileSystem)", "blocks"}),
    "l_sleep": ("fn l_sleep() { time.sleep(Duration.ms(0)); }", {"reads(Clock)", "suspends"}),
    "l_now": ("fn l_now() -> bool { Instant.now().elapsed().as_ns() >= 0 }", {"reads(Clock)"}),
    "l_mutex": ("fn l_mutex() -> i64 { let m = Mutex.new(1); let g = m.lock(); g.value }", {"suspends"}),
    "l_recv": ("fn l_recv() -> i64 { let (tx, rx): (Sender[i64], Receiver[i64]) = channel(1); let _ = tx.send(1); rx.recv().unwrap_or(0) }", {"suspends"}),
    "l_pure": ("fn l_pure() -> i64 { unsafe { labs(-1) } }", set()),
    "l_extd": ("fn l_extd() -> i64 { unsafe { llabs(-1) } }", {"reads(R0)"}),
    "l_ext": ("fn l_ext() -> i32 { unsafe { abs(-1) } }", {TOP}),
    "l_env": ("fn l_env() -> i64 { env.args().len() }", {"reads(Env)"}),
    "l_u1": ("fn l_u1() { uw1(); }", {"writes(R1)"}),
    "l_u2": ("fn l_u2() { ur2(); }", {"reads(R2)"}),
    "l_u3": ("fn l_u3() { uw3(); ur1(); }", {"writes(R3)", "reads(R1)"}),
}
# std function values: a value's type keeps the function's effects (§12 Function values)
STDVAL = ('{ let sv = fs.read_to_string; let _ = sv("nope"); }', {"reads(FileSystem)", "blocks"})

HEADER = """import std.time.{Duration, Instant};
import std.time;
import std.sync.{Mutex, Receiver, Sender};
import std.pool.{Pool, PoolError};
effect resource R0;
effect resource R1;
effect resource R2;
effect resource R3;
pub fn uw1() with writes(R1) { }
pub fn ur1() with reads(R1) { }
pub fn ur2() with reads(R2) { }
pub fn uw3() with writes(R3) { }
unsafe extern "C" { pure fn labs(x: i64) -> i64; fn abs(x: i32) -> i32; fn llabs(x: i64) -> i64 with reads(R0); }
struct Conn { id: i64 }
fn hof(f: Fn()) { f(); }
fn hof_named(f: Fn(i64), n: i64) { f(n); }
"""

# atoms a clause can spell (no TOP)
SPELLABLE = ["writes(Stdout)", "reads(FileSystem)", "writes(FileSystem)", "blocks", "reads(Clock)",
             "suspends", "reads(R0)", "reads(Env)", "writes(R1)", "reads(R2)", "writes(R3)", "reads(R1)"]


def clause(atoms):
    if not atoms:
        return ""
    by = {}
    bare = []
    for a in sorted(atoms):
        if "(" in a:
            v, r = a[:-1].split("(")
            by.setdefault(v, []).append(r)
        else:
            bare.append(a)
    parts = [f"{v}({', '.join(rs)})" for v, rs in sorted(by.items())] + bare
    return " with " + " ".join(parts)


def covers(decl, need):
    return all(a in decl or (a == "suspends" and "blocks" in decl) for a in need)


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.out = []
        self.k = 0
        self.why = []
        self.errors = {}

    def fresh(self, p):
        self.k += 1
        return f"{p}{self.k}"

    def build(self):
        r = self.r
        n = r.randint(3, 9)
        nodes = [f"f{i}" for i in range(n)]
        leaves = r.sample(sorted(LEAVES), r.randint(2, 6))
        self.direct = {f: set() for f in nodes}  # atoms from leaves and fixed slots
        self.calls = {f: set() for f in nodes}   # node -> nodes whose set it takes
        bodies = {f: [] for f in nodes}
        extra_defs = []
        allow_err = r.random() < 0.25  # this seed may carry an E0404 / E0230
        for i, f in enumerate(nodes):
            for _ in range(r.randint(1, 3)):
                kind = r.choices(["leaf", "leaf", "call", "call", "hof", "named", "hofS", "traitC", "traitN", "pool", "stdval"], weights=[3, 3, 3, 2, 1, 1, 1, 1, 1, 1, 1])[0]
                later = nodes[i + 1:]
                tgt = r.choice(later) if later and r.random() < 0.85 else r.choice(nodes)  # mostly a DAG, some cycles
                if kind != "leaf" and tgt == f and r.random() < 0.5:
                    kind = "leaf"
                if kind == "stdval" and not self.stdval:
                    kind = "leaf"
                if kind == "leaf":
                    lf = r.choice(leaves)
                    bodies[f].append(f"let _ = {lf}();")
                    self.direct[f] |= LEAVES[lf][1]
                elif kind == "stdval":
                    bodies[f].append(STDVAL[0])
                    self.direct[f] |= STDVAL[1]
                    self.why.append(f"{f}: std function value (B-2026-12-03-49)")
                elif kind == "call":
                    bodies[f].append(f"if n > 0 {{ {tgt}(n - 1); }}")
                    self.calls[f].add(tgt)
                elif kind == "hof":  # non-escaping, no clause: the argument's effects, charged here
                    bodies[f].append(f"if n > 0 {{ hof(|| {tgt}(n - 1)); }}")
                    self.calls[f].add(tgt)
                elif kind == "named":
                    bodies[f].append(f"if n > 0 {{ hof_named({tgt}, n - 1); }}")
                    self.calls[f].add(tgt)
                elif kind == "hofS":  # spelled clause: an upper bound the argument must fit
                    h = self.fresh("hofs")
                    self.slots.append(("hofS", h, f, tgt))
                    bodies[f].append(f"if n > 0 {{ {h}(|| {tgt}(n - 1)); }}")
                    self.calls[f].add(tgt)
                elif kind == "traitC":  # a bound with a clause: charged the ceiling
                    t = self.fresh("Tc")
                    self.slots.append(("traitC", t, f, tgt))
                    bodies[f].append(f"if n > 0 {{ via_{t}(S_{t} {{ n: n - 1 }}); }}")
                elif kind == "traitN":  # no clause: the instance's impl, charged to the instantiator
                    t = self.fresh("Tn")
                    extra_defs.append(f"trait {t} {{ fn go(self); }}\nstruct S_{t} {{ n: i64 }}\n"
                                      f"impl {t} for S_{t} {{ fn go(self) {{ if self.n > 0 {{ {tgt}(self.n - 1); }} }} }}\n"
                                      f"fn via_{t}[T: {t}](x: own T) {{ x.go(); }}")
                    bodies[f].append(f"via_{t}(S_{t} {{ n: n }});")
                    self.calls[f].add(tgt)
                elif kind == "pool":  # acquire is charged the factory's set (pool.md § The pool's effects)
                    fk = self.fresh("fac")
                    extra_defs.append(f"fn {fk}() -> Result[Conn, i64] {{ {tgt}(1); Ok(Conn {{ id: 1 }}) }}")
                    bodies[f].append(f"{{ let p: Pool[Conn, i64] = Pool.new({fk}, 1, 1); let _ = p.acquire(Duration.ms(1)).is_ok(); }}")
                    self.calls[f].add(fk)
                    self.direct[f].add("suspends")  # acquire waits when the pool is exhausted (pool.md at 7d06217258)
                    self.calls[fk] = {tgt}
                    self.direct[fk] = set()
        # spelled slots: a clause ⊇ the target's set, or (allow_err) one that
        # misses an atom. A trait ceiling feeds the caller's set, so iterate.
        spells, bads = {}, {}
        for _ in range(20):
            sets = self.solve()
            stable = True
            for kind, name, f, tgt in self.slots:
                need = sets[tgt] - {TOP}
                if name not in spells:
                    spell = set(need)
                    if r.random() < 0.4:
                        spell |= {r.choice(SPELLABLE)}
                    bads[name] = allow_err and bool(need) and r.random() < 0.5
                    if bads[name]:
                        spell.discard(r.choice(sorted(need)))
                    if not spell:  # no clause would mean no bound at all, not an empty one
                        spell = {r.choice([a for a in SPELLABLE if a not in need and a != "suspends"])}
                    spells[name] = spell
                    stable = False
                elif not bads[name] and not covers(spells[name], need):
                    spells[name] |= need
                    stable = False
                if kind == "traitC" and not spells[name] <= self.direct[f]:
                    self.direct[f] |= spells[name]  # charged the ceiling, whatever the impl does
                    stable = False
            if stable:
                break
        for kind, name, f, tgt in self.slots:
            spell, need = spells[name], sets[tgt]
            bad = TOP in need or not covers(spell, need - {TOP})
            if kind == "hofS":
                extra_defs.append(f"fn {name}(f: Fn(){clause(spell)}) {{ f(); }}")
                if bad:
                    self.bad_slots.append(("E0404", name))
                    self.err("E0404", f"{f} passes a closure reaching {sorted(need)} to `{name}`, slot {sorted(spell)}")
            else:
                extra_defs.append(f"trait {name} {{ fn go(self){clause(spell)}; }}\nstruct S_{name} {{ n: i64 }}\n"
                                  f"impl {name} for S_{name} {{ fn go(self){clause(spell)} {{ if self.n > 0 {{ {tgt}(self.n - 1); }} }} }}\n"
                                  f"fn via_{name}[T: {name}](x: own T) {{ x.go(); }}")
                if bad:
                    self.bad_slots.append(("E0230", name))
                    self.err("E0230", f"impl {name}.go reaches {sorted(need)}, ceiling {sorted(spell)}")
        sets = self.solve()
        # pub functions: each calls 1-2 nodes and declares exact / superset / short
        pubs = {}
        e0400 = []
        for j in range(r.randint(1, 4)):
            p = f"p{j}"
            tg = r.sample(nodes, r.randint(1, 2))
            need = set().union(*(sets[t] for t in tg))
            mode = r.choice(["exact", "exact", "super", "short"])
            decl = set(need) - {TOP}
            if mode == "super":
                decl |= {r.choice(SPELLABLE)}
            elif mode == "short" and decl:
                decl.discard(r.choice(sorted(decl)))
            if not covers(decl, need):
                e0400.append(p)
            pubs[p] = (tg, decl, need)
            self.declared[p] = sorted(decl)
            body = " ".join(f"{t}(n);" for t in tg)
            self.out.append(f"pub fn {p}(n: i64){clause(decl)} {{ {body} }}")
        # main calls a node and maybe a pub fn: a pub callee contributes its declaration
        mt = r.choice(nodes)
        mp = r.choice(sorted(pubs)) if r.random() < 0.6 else None
        main_set = sets[mt] | (pubs[mp][1] if mp else set())
        self.out.append(f"fn main() {{ {mt}(2);{f' {mp}(2);' if mp else ''} }}")
        src = [HEADER]
        src += [LEAVES[l][0] for l in sorted(LEAVES)]
        src += extra_defs
        for f in nodes:
            src.append(f"fn {f}(n: i64) {{ {' '.join(bodies[f])} }}")
        src += self.out
        expect_sets = {f: sorted(sets[f]) for f in nodes}
        for p, (_, _, need) in pubs.items():
            expect_sets[p] = sorted(need)
        expect_sets["main"] = sorted(main_set)
        for l in LEAVES:
            expect_sets[l] = sorted(LEAVES[l][1])
        if e0400:
            self.errors["E0400"] = len(e0400)
        return {"source": "\n".join(src) + "\n",
                "expect": {"sets": expect_sets, "e0400": sorted(e0400), "errors": self.errors, "why": self.why,
                           "declared": self.declared, "bad_slots": self.bad_slots}}

    def err(self, code, why):
        self.errors[code] = self.errors.get(code, 0) + 1
        self.why.append(why)

    def solve(self):
        sets = {f: set(d) for f, d in self.direct.items()}
        changed = True
        while changed:
            changed = False
            for f, cs in self.calls.items():
                new = sets[f].union(*(sets[c] for c in cs)) if cs else sets[f]
                if new != sets[f]:
                    sets[f] = new
                    changed = True
        return sets


def generate(seed, stdval=True):
    g = Gen(seed)
    g.slots = []
    g.declared = {}
    g.bad_slots = []
    g.stdval = stdval
    return g.build()


if __name__ == "__main__":
    if len(sys.argv) > 2 and sys.argv[2] == "--source":
        sys.stdout.write(generate(int(sys.argv[1]))["source"])
    else:
        print(json.dumps(generate(int(sys.argv[1])), indent=1))
