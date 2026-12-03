#!/usr/bin/env python3
"""Cross-section program generator: gen1.py <seed> -> a Kara program on stdout.

Every value of the resource type R prints `d<id>` when it drops, so the drop
schedule is observable; programs mix ownership moves, borrows, Vec/Option/enum
containers, structs, closures, loops with break, early return, and pattern
matching. The generator tracks which locals are live so each program should
check clean; a refusal is still recorded (a generator gap or a checker
false positive).
"""
import random, sys

PRELUDE = """struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f"d{self.id}"); } }
struct Pair { a: R, b: R }
enum E { Zero, One(R), Two(R, R) }
fn mk(i: i64) -> R { println(f"mk{i}"); R { id: i } }
fn see(x: R) -> i64 { x.id }
fn take(x: own R) -> i64 { println(f"take{x.id}"); x.id }
fn pick(a: own R, b: own R, first: bool) -> R {
    if first { return a; }
    b
}
fn sum_vec(v: Vec[R]) -> i64 {
    let mut s = 0;
    for r in v.iter() { s += r.id; }
    s
}
fn open_e(e: own E) -> i64 {
    match e {
        E.Zero => 0,
        E.One(r) => take(r),
        E.Two(a, b) => { let x = see(b); take(a) + x }
    }
}
"""


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.n = 0          # next resource id
        self.v = 0          # next variable number
        self.lines = []

    def rid(self):
        self.n += 1
        return self.n

    def var(self, p):
        self.v += 1
        return f"{p}{self.v}"

    def emit(self, ind, s):
        self.lines.append("    " * ind + s)

    # env: list of dicts {name, kind, live, mut}; kinds: R, Vec, Opt, Pair, E
    def live(self, env, kind=None):
        return [x for x in env if x["live"] and (kind is None or x["kind"] == kind)]

    def block(self, env, ind, depth, n):
        scope = []
        for _ in range(n):
            self.stmt(env + scope, scope, ind, depth)
        return scope

    def stmt(self, env, scope, ind, depth):
        r = self.r
        rs, vs, os_, ps, es = (self.live(env, k) for k in ("R", "Vec", "Opt", "Pair", "E"))
        choices = ["newR", "newR", "newVec", "newOpt"]
        if rs: choices += ["see", "take"] + (["pushv"] if vs else []) + ["intoOpt", "intoE", "pick", "closure", "cond", "rebind"] + (["pair"] if len(rs) >= 2 else [])
        if [x for x in rs if x["mut"]]: choices += ["assign"]
        if vs: choices += ["pop", "sumv", "drainloop"]
        if os_: choices += ["matchopt", "iflet"]
        if ps: choices += ["destructure", "pairfield"]
        if es: choices += ["opene"]
        if depth < 3: choices += ["block", "loop", "ifelse"]
        c = r.choice(choices)
        if c == "newR":
            name = self.var("r"); m = r.random() < 0.3
            self.emit(ind, f"let {'mut ' if m else ''}{name} = mk({self.rid()});")
            scope.append({"name": name, "kind": "R", "live": True, "mut": m})
        elif c == "newVec":
            name = self.var("v"); k = r.randint(0, 3)
            items = ", ".join(f"mk({self.rid()})" for _ in range(k))
            self.emit(ind, f"let mut {name}: Vec[R] = [{items}];" if k else f"let mut {name}: Vec[R] = Vec.new();")
            scope.append({"name": name, "kind": "Vec", "live": True, "mut": True})
        elif c == "newOpt":
            name = self.var("o")
            self.emit(ind, f"let {name}: Option[R] = " + (f"Some(mk({self.rid()}));" if r.random() < 0.7 else "None;"))
            scope.append({"name": name, "kind": "Opt", "live": True, "mut": False})
        elif c == "see":
            x = r.choice(rs); self.emit(ind, f"println(f\"see{{see({x['name']})}}\");")
        elif c == "take":
            x = r.choice(rs); self.emit(ind, f"println(f\"t{{take({x['name']})}}\");"); x["live"] = False
        elif c == "pushv":
            x = r.choice(rs); v = r.choice(vs); self.emit(ind, f"{v['name']}.push({x['name']});"); x["live"] = False
        elif c == "intoOpt":
            x = r.choice(rs); name = self.var("o")
            self.emit(ind, f"let {name}: Option[R] = Some({x['name']});"); x["live"] = False
            scope.append({"name": name, "kind": "Opt", "live": True, "mut": False})
        elif c == "intoE":
            name = self.var("e")
            if len(rs) >= 2 and r.random() < 0.5:
                a, b = r.sample(rs, 2); self.emit(ind, f"let {name} = E.Two({a['name']}, {b['name']});"); a["live"] = b["live"] = False
            else:
                a = r.choice(rs); self.emit(ind, f"let {name} = E.One({a['name']});"); a["live"] = False
            scope.append({"name": name, "kind": "E", "live": True, "mut": False})
        elif c == "pair":
            a, b = r.sample(rs, 2); name = self.var("p")
            self.emit(ind, f"let {name} = Pair {{ a: {a['name']}, b: {b['name']} }};"); a["live"] = b["live"] = False
            scope.append({"name": name, "kind": "Pair", "live": True, "mut": False})
        elif c == "pick":
            if len(rs) >= 2:
                a, b = r.sample(rs, 2); name = self.var("r")
                self.emit(ind, f"let {name} = pick({a['name']}, {b['name']}, {str(r.random() < 0.5).lower()});"); a["live"] = b["live"] = False
                scope.append({"name": name, "kind": "R", "live": True, "mut": False})
            else:
                x = rs[0]; self.emit(ind, f"println(see({x['name']}));")
        elif c == "closure":
            x = r.choice(rs); f = self.var("cl"); k = r.randint(1, 9)
            self.emit(ind, "{")
            self.emit(ind + 1, f"let {f} = |k: i64| see({x['name']}) * 10 + k;")
            self.emit(ind + 1, f"println(f\"c{{{f}({k})}}\");")
            self.emit(ind + 1, f"let t = mk({self.rid()});")
            self.emit(ind + 1, f"println(f\"c{{{f}(t.id)}}\");")
            self.emit(ind, "}")
        elif c == "cond":
            x = r.choice(rs); k = r.randint(0, 1)
            self.emit(ind, f"if {self.n} % 2 == {k} {{ println(f\"t{{take({x['name']})}}\"); }} else {{ println(see({x['name']})); }}")
            x["live"] = False   # maybe moved: dead afterwards
        elif c == "rebind":
            x = r.choice(rs); name = self.var("r")
            self.emit(ind, f"let {name} = {x['name']};"); x["live"] = False
            scope.append({"name": name, "kind": "R", "live": True, "mut": False})
        elif c == "assign":
            x = r.choice([y for y in rs if y["mut"]]); self.emit(ind, f"{x['name']} = mk({self.rid()});")
        elif c == "pop":
            v = r.choice(vs); name = self.var("x")
            self.emit(ind, f"if let Some({name}) = {v['name']}.pop() {{ println(f\"pop{{see({name})}}\"); }}")
        elif c == "sumv":
            v = r.choice(vs); self.emit(ind, f"println(f\"sum{{sum_vec({v['name']})}} n{{{v['name']}.len()}}\");")
        elif c == "drainloop":
            v = r.choice(vs); self.emit(ind, f"for it in {v['name']} {{ println(f\"it{{see(it)}}\"); }}"); v["live"] = False
        elif c == "matchopt":
            o = r.choice(os_)
            self.emit(ind, f"match {o['name']} {{ Some(q) => println(f\"m{{take(q)}}\"), None => println(\"none\") }}"); o["live"] = False
        elif c == "iflet":
            o = r.choice(os_)
            self.emit(ind, f"if let Some(q) = {o['name']} {{ println(f\"il{{see(q)}}\"); }} else {{ println(\"nil\"); }}"); o["live"] = False
        elif c == "destructure":
            p = r.choice(ps); a, b = self.var("a"), self.var("b")
            self.emit(ind, f"let Pair {{ a: {a}, b: {b} }} = {p['name']};"); p["live"] = False
            scope += [{"name": a, "kind": "R", "live": True, "mut": False}, {"name": b, "kind": "R", "live": True, "mut": False}]
        elif c == "pairfield":
            p = r.choice(ps); self.emit(ind, f"println(f\"pf{{see({p['name']}.a) + see({p['name']}.b)}}\");")
        elif c == "opene":
            e = r.choice(es); self.emit(ind, f"println(f\"oe{{open_e({e['name']})}}\");"); e["live"] = False
        elif c == "block":
            self.emit(ind, "{"); self.block(env, ind + 1, depth + 1, r.randint(1, 4)); self.emit(ind, "}")
            self.emit(ind, f"println(\"b{self.v}\");")
            self.kill_moved_inside(env)
        elif c == "loop":
            i = self.var("ix"); k = r.randint(1, 3); brk = r.randint(0, k)
            self.emit(ind, f"for {i} in 0..{k} {{")
            self.emit(ind + 1, f"let lr = mk({self.rid()} * 100 + {i});")
            self.emit(ind + 1, f"if {i} == {brk} {{ println(\"brk\"); break; }}")
            self.emit(ind + 1, "println(f\"l{see(lr)}\");")
            self.emit(ind, "}")
        elif c == "ifelse":
            self.emit(ind, f"if {self.n} % 3 == 0 {{")
            self.block(env, ind + 1, depth + 1, r.randint(1, 3))
            self.emit(ind, "} else {")
            self.block(env, ind + 1, depth + 1, r.randint(1, 3))
            self.emit(ind, "}")
            self.kill_moved_inside(env)

    def kill_moved_inside(self, env):
        # Anything an inner block moved stays dead (marked in place); nothing to do.
        pass

    def program(self):
        self.emit(1, "println(\"start\");")
        self.block([], 1, 0, self.r.randint(6, 16))
        self.emit(1, "println(\"end\");")
        return PRELUDE + "\nfn main() {\n" + "\n".join(self.lines) + "\n}\n"


if __name__ == "__main__":
    print(Gen(int(sys.argv[1])).program())
