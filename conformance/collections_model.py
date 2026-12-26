"""docs/library/collections.md § `SortedMap`, § `SortedSet`, § `VecDeque` and
§ `PriorityQueue`, against Python models of each table's notes. Random
operation sequences over small `i64` keys (so that hits, misses, repeats
and empty collections all happen): every method of the tables that cannot
panic, each result printed and held to the model, and the whole collection
printed after each step.

- `SortedMap[i64, i64]`: `insert` (the previous value), `remove`, `get`,
  `contains_key`, `entry(..).or_insert(..)`, `[]=`, `range`,
  `range_inclusive` and `range_from` (empty when the bounds cross),
  `floor`, `ceiling`, `lower`, `higher`, `first`, `last`, `pop_first`,
  `pop_last`, `retain` (which may change the value), `extend`, `keys`,
  `values`, `len`.
- `SortedSet[i64]`: `insert`/`remove` (their `bool`), `contains`, `min`,
  `max`, `pop_first`, `pop_last`, the three ranges, `retain`, `extend`,
  and `union`, `intersection`, `difference`, `is_disjoint`, `is_subset`,
  `is_superset` against a second random set.
- `VecDeque[i64]`: both pushes and pops, `front`, `back`, `get` at every
  index and one past each end, `insert` and `remove` at legal indices,
  `swap`, `retain`, `truncate` (negative and past the end too),
  `contains`, `extend`, and `from` a vector.
- `PriorityQueue[i64]`, smallest-first and largest-first, from `new` and
  from a vector: `push`, `pop`, `peek`, `remove` (hit, miss and duplicate), `len`, and
  `into_sorted_vec`.
- Drop order with a `Drop` element (core-semantics §7.8): `SortedMap` in
  key order with each key before its value (cs.599), at `clear` and at
  scope end, and a `pop_first`'s `(K, V)` tuple value first; `SortedSet` ascending; `VecDeque` front to
  back in logical order after its ring has wrapped.

    python3 conformance/collections_model.py [--seed N] [--cases N] [--lanes interp,build,asan]
"""

import argparse
import bisect
import heapq
import random

from harness import Report, run


def o(v):
    return "N" if v is None else f"S{v}"


def kv(p):
    return "N" if p is None else f"S{p[0]}:{p[1]}"


def seq(xs):
    return "".join(f"{x}," for x in xs)


def sm_case(rng, c):
    m = {}
    st, want = [], []

    def show():
        st.append(f'    println(f"{c} m {{sm(m)}}");')
        want.append(f"{c} m " + "".join(f"{k}:{m[k]}," for k in sorted(m)))

    def emit(kexpr, w, tag):
        st.append(f'    println(f"{c} {tag} {{{kexpr}}}");')
        want.append(f"{c} {tag} {w}")

    K = lambda: rng.randrange(-3, 12)
    st.append("    let mut m: SortedMap[i64, i64] = SortedMap.new();")
    for _ in range(rng.randrange(5, 25)):
        op = rng.randrange(20)
        k, v = K(), rng.randrange(-50, 50)
        ks = sorted(m)
        if op <= 3:
            emit(f"o(m.insert({k}, {v}))", o(m.get(k)), "ins")
            m[k] = v
        elif op == 4:
            emit(f"o(m.remove({k}))", o(m.pop(k, None)), "rem")
        elif op == 5:
            emit(f"o(m.get({k}))", o(m.get(k)), "get")
            emit(f"m.contains_key({k})", str(k in m).lower(), "has")
        elif op == 6:
            st.append(f"    *m.entry({k}).or_insert(100) += {v};")
            m[k] = m.get(k, 100) + v
        elif op == 7:
            st.append(f"    m[{k}] = {v};")
            m[k] = v
        elif op == 8:
            a, b = K(), K()
            emit(f"rkv(m.range({a}, {b}))", seq(f"{x}:{m[x]}" for x in ks if a <= x < b), "range")
            emit(f"rkv(m.range_inclusive({a}, {b}))", seq(f"{x}:{m[x]}" for x in ks if a <= x <= b), "rangei")
            emit(f"rkv(m.range_from({a}))", seq(f"{x}:{m[x]}" for x in ks if x >= a), "rangef")
        elif op == 9:
            fl = [x for x in ks if x <= k]
            ce = [x for x in ks if x >= k]
            lo = [x for x in ks if x < k]
            hi = [x for x in ks if x > k]
            emit(f"okv(m.floor({k}))", kv((fl[-1], m[fl[-1]]) if fl else None), "floor")
            emit(f"okv(m.ceiling({k}))", kv((ce[0], m[ce[0]]) if ce else None), "ceil")
            emit(f"okv(m.lower({k}))", kv((lo[-1], m[lo[-1]]) if lo else None), "lower")
            emit(f"okv(m.higher({k}))", kv((hi[0], m[hi[0]]) if hi else None), "higher")
        elif op == 10:
            emit("okv(m.first())", kv((ks[0], m[ks[0]]) if ks else None), "first")
            emit("okv(m.last())", kv((ks[-1], m[ks[-1]]) if ks else None), "last")
        elif op == 11:
            emit("pkv(m.pop_first())", kv((ks[0], m.pop(ks[0])) if ks else None), "popf")
        elif op == 12:
            emit("pkv(m.pop_last())", kv((ks[-1], m.pop(ks[-1])) if ks else None), "popl")
        elif op == 13:
            r = rng.randrange(2, 4)
            st.append(f"    m.retain(|k, v| {{ *v += 1; k % {r} != 0 }});")
            m = {x: m[x] + 1 for x in ks if x % r != 0}
        elif op == 14:
            ps = [(K(), rng.randrange(-9, 9)) for _ in range(rng.randrange(0, 4))]
            st.append("    { let e: Vec[(i64, i64)] = [" + ", ".join(f"({a}, {b})" for a, b in ps) + "]; m.extend(e); }")
            for a, b in ps:
                m[a] = b
        elif op == 15:
            emit("vs(m.keys().cloned().collect())", seq(ks), "keys")
            emit("vs(m.values().cloned().collect())", seq(m[x] for x in ks), "vals")
        else:
            emit("m.len()", str(len(m)), "len")
        show()
    return st, want


def ss_case(rng, c):
    s = set()
    st, want = [], []
    K = lambda: rng.randrange(-3, 12)

    def emit(kexpr, w, tag):
        st.append(f'    println(f"{c} {tag} {{{kexpr}}}");')
        want.append(f"{c} {tag} {w}")

    st.append("    let mut s: SortedSet[i64] = SortedSet.new();")
    for _ in range(rng.randrange(5, 25)):
        op = rng.randrange(13)
        k = K()
        xs = sorted(s)
        if op <= 3:
            emit(f"s.insert({k})", str(k not in s).lower(), "ins")
            s.add(k)
        elif op == 4:
            emit(f"s.remove({k})", str(k in s).lower(), "rem")
            s.discard(k)
        elif op == 5:
            emit(f"s.contains({k})", str(k in s).lower(), "has")
        elif op == 6:
            emit("o(s.min())", o(xs[0] if xs else None), "min")
            emit("o(s.max())", o(xs[-1] if xs else None), "max")
        elif op == 7:
            emit("o(s.pop_first())", o(xs[0] if xs else None), "popf")
            if xs:
                s.discard(xs[0])
        elif op == 8:
            emit("o(s.pop_last())", o(xs[-1] if xs else None), "popl")
            if xs:
                s.discard(xs[-1])
        elif op == 9:
            a, b = K(), K()
            emit(f"vs(s.range({a}, {b}).cloned().collect())", seq(x for x in xs if a <= x < b), "range")
            emit(f"vs(s.range_inclusive({a}, {b}).cloned().collect())", seq(x for x in xs if a <= x <= b), "rangei")
            emit(f"vs(s.range_from({a}).cloned().collect())", seq(x for x in xs if x >= a), "rangef")
        elif op == 10:
            r = rng.randrange(2, 4)
            st.append(f"    s.retain(|x| x % {r} != 0);")
            s = {x for x in s if x % r != 0}
        elif op == 11:
            ys = [K() for _ in range(rng.randrange(0, 4))]
            st.append("    { let e: Vec[i64] = [" + ", ".join(map(str, ys)) + "]; s.extend(e); }")
            s |= set(ys)
        else:
            ys = {K() for _ in range(rng.randrange(0, 6))}
            st.append("    let t: SortedSet[i64] = { let e: Vec[i64] = [" + ", ".join(map(str, sorted(ys))) + "]; SortedSet.from(e) };")
            emit("vs(s.union(t).iter().cloned().collect())", seq(sorted(s | ys)), "union")
            emit("vs(s.intersection(t).iter().cloned().collect())", seq(sorted(s & ys)), "inter")
            emit("vs(s.difference(t).iter().cloned().collect())", seq(sorted(s - ys)), "diff")
            emit("s.is_disjoint(t)", str(not (s & ys)).lower(), "disj")
            emit("s.is_subset(t)", str(s <= ys).lower(), "sub")
            emit("s.is_superset(t)", str(s >= ys).lower(), "sup")
        st.append(f'    println(f"{c} s {{vs(s.iter().cloned().collect())}}");')
        want.append(f"{c} s {seq(sorted(s))}")
    return st, want


def dq_case(rng, c):
    d = []
    st, want = [], []

    def emit(kexpr, w, tag):
        st.append(f'    println(f"{c} {tag} {{{kexpr}}}");')
        want.append(f"{c} {tag} {w}")

    if rng.random() < 0.5:
        d = [rng.randrange(-20, 20) for _ in range(rng.randrange(0, 6))]
        src = "[" + ", ".join(map(str, d)) + "].to_vec()" if d else "Vec.new()"
        st.append(f"    let mut d: VecDeque[i64] = VecDeque.from({src});")
    else:
        st.append("    let mut d: VecDeque[i64] = VecDeque.new();")
    for _ in range(rng.randrange(5, 30)):
        op = rng.randrange(14)
        v = rng.randrange(-20, 20)
        if op <= 2:
            st.append(f"    d.push_back({v});")
            d.append(v)
        elif op <= 4:
            st.append(f"    d.push_front({v});")
            d.insert(0, v)
        elif op == 5:
            emit("o(d.pop_back())", o(d.pop() if d else None), "popb")
        elif op == 6:
            emit("o(d.pop_front())", o(d.pop(0) if d else None), "popf")
        elif op == 7:
            emit("o(d.front())", o(d[0] if d else None), "front")
            emit("o(d.back())", o(d[-1] if d else None), "back")
        elif op == 8:
            i = rng.randrange(-1, len(d) + 2)
            emit(f"o(d.get({i}))", o(d[i] if 0 <= i < len(d) else None), "get")
        elif op == 9:
            i = rng.randrange(0, len(d) + 1)
            st.append(f"    d.insert({i}, {v});")
            d.insert(i, v)
        elif op == 10 and d:
            i = rng.randrange(0, len(d))
            emit(f"d.remove({i})", str(d.pop(i)), "rem")
        elif op == 11 and d:
            i, j = rng.randrange(len(d)), rng.randrange(len(d))
            st.append(f"    d.swap({i}, {j});")
            d[i], d[j] = d[j], d[i]
        elif op == 12:
            k = rng.choice([2, 3, 5])
            if rng.random() < 0.5:
                st.append(f"    d.retain(|x| x % {k} != 0);")
                d = [x for x in d if x % k != 0]
            else:
                n = rng.randrange(-2, len(d) + 3)
                st.append(f"    d.truncate({n});")
                d = d[:max(n, 0)]
        else:
            emit(f"d.contains({v})", str(v in d).lower(), "has")
            ys = [rng.randrange(-5, 5) for _ in range(rng.randrange(0, 3))]
            st.append("    { let e: Vec[i64] = [" + ", ".join(map(str, ys)) + "]; d.extend(e); }")
            d += ys
        st.append(f'    println(f"{c} d {{d.len()}} {{vs(d.iter().cloned().collect())}}");')
        want.append(f"{c} d {len(d)} {seq(d)}")
    return st, want


def pq_case(rng, c):
    mx = rng.random() < 0.5
    init = [rng.randrange(-10, 10) for _ in range(rng.randrange(0, 6))]
    st, want = [], []
    if init and rng.random() < 0.5:
        ctor = "max_first_from" if mx else "from"
        st.append(f"    let mut q: PriorityQueue[i64] = PriorityQueue.{ctor}([" + ", ".join(map(str, init)) + "].to_vec());")
        h = list(init)
    else:
        st.append(f"    let mut q: PriorityQueue[i64] = PriorityQueue.{'max_first' if mx else 'new'}();")
        h = []
    key = (lambda x: -x) if mx else (lambda x: x)
    for _ in range(rng.randrange(3, 20)):
        op = rng.randrange(5)
        if op <= 1:
            v = rng.randrange(-10, 10)
            st.append(f"    q.push({v});")
            h.append(v)
            tag, w, e = None, None, None
        elif op == 2:
            b = min(h, key=key) if h else None
            if h:
                h.remove(b)
            tag, w, e = "pop", o(b), "o(q.pop())"
        elif op == 3:
            # A value present half the time (a duplicate when the queue
            # holds it twice), else a likely miss.
            v = rng.choice(h) if h and rng.random() < 0.5 else rng.randrange(-10, 10)
            hit = v in h
            if hit:
                h.remove(v)
            tag, w, e = "remove", str(hit).lower(), f"q.remove({v})"
        else:
            tag, w, e = "peek", f"{o(min(h, key=key) if h else None)}/{len(h)}", "o(q.peek())}/{q.len()"
        if tag:
            st.append(f'    println(f"{c} {tag} {{{e}}}");')
            want.append(f"{c} {tag} {w}")
    st.append(f'    println(f"{c} sorted {{vs(q.into_sorted_vec())}}");')
    want.append(f"{c} sorted {seq(sorted(h, key=key))}")
    return st, want


def drop_case(rng, c):
    """Drop order (core-semantics §7.8): a `SortedMap` drops in key order,
    each key before its value (cs.599); a `SortedSet` in ascending order;
    a `VecDeque` front to back in logical order, whatever its ring has
    wrapped to, on `clear` and at scope end; a popped element drops at the
    end of its statement."""
    st, want = [], []
    T = lambda k: f"Tag {{ c: {c}, k: {k} }}"
    kind = rng.randrange(5)
    keys = rng.sample(range(0, 40), rng.randrange(0, 8))
    if kind == 0:
        st.append("    let mut m: SortedMap[Tag, Tag] = SortedMap.new();")
        for k in keys:
            st.append(f"    m.insert({T(k)}, {T(k + 500)});")
        live = sorted(keys)
        if live and rng.random() < 0.4:
            st.append("    m.pop_first();")
            # The popped entry is a `(K, V)` tuple, whose elements drop
            # last to first (§7.8): the value, then the key.
            want += [f"{c} drop {live[0] + 500}", f"{c} drop {live[0]}"]
            live = live[1:]
        if rng.random() < 0.5:
            st.append("    m.clear();")
            for k in live:
                want += [f"{c} drop {k}", f"{c} drop {k + 500}"]
            live = []
        st.append(f'    println("{c} end");')
        want.append(f"{c} end")
        for k in live:
            want += [f"{c} drop {k}", f"{c} drop {k + 500}"]
    elif kind == 3:
        # PriorityQueue.remove with a Drop element: the displaced
        # element drops once, survivors stay live and drop once each
        # (in pop order, then at clear), and a singleton removed to
        # empty can be reused (B-2026-12-24-3).
        ks = sorted(keys) or [7]
        st.append("    let mut q: PriorityQueue[Tag] = PriorityQueue.new();")
        for k in ks:
            st.append(f"    q.push({T(k)});")
        mid = ks[len(ks) // 2]
        st.append(f'    println(f"{c} rm {{q.remove({T(mid)})}}");')
        # The displaced element drops inside remove, before the
        # println; the argument temporary after it.
        want.append(f"{c} drop {mid}")
        want.append(f"{c} rm true")
        want.append(f"{c} drop {mid}")
        st.append(f'    println(f"{c} rm {{q.remove({T(900)})}}");')
        want.append(f"{c} rm false")
        want.append(f"{c} drop 900")
        live = [k for k in ks if k != mid]
        while live:
            st.append("    q.pop();")
            want.append(f"{c} drop {live.pop(0)}")
        st.append(f"    q.push({T(901)});")
        st.append(f'    println(f"{c} rm {{q.remove({T(901)})}} {{q.len()}}");')
        want.append(f"{c} drop 901")
        want.append(f"{c} rm true 0")
        want.append(f"{c} drop 901")
        st.append(f"    q.push({T(902)});")
        st.append(f"    q.push({T(903)});")
        st.append("    q.clear();")
        want += [f"{c} drop 902", f"{c} drop 903"]
        st.append(f'    println("{c} end");')
        want.append(f"{c} end")
    elif kind == 1:
        st.append("    let mut s: SortedSet[Tag] = SortedSet.new();")
        for k in keys:
            st.append(f"    s.insert({T(k)});")
        st.append(f'    println("{c} end");')
        want.append(f"{c} end")
        want += [f"{c} drop {k}" for k in sorted(keys)]
    elif kind == 4:
        # VecDeque.from moves each element once: no drop at
        # construction, popped ends drop at statement end, the rest
        # front to back on clear or scope exit (B-2026-12-24-2).
        ks = keys if keys else [1, 2, 3]
        lit = ", ".join(T(k) for k in ks)
        st.append(f"    let mut d: VecDeque[Tag] = VecDeque.from([{lit}]);")
        st.append(f'    println("{c} built");')
        want.append(f"{c} built")
        d = list(ks)
        if len(d) > 1:
            st.append("    d.pop_front();")
            want.append(f"{c} drop {d.pop(0)}")
        if len(d) > 1:
            st.append("    d.pop_back();")
            want.append(f"{c} drop {d.pop()}")
        if rng.random() < 0.5:
            st.append("    d.clear();")
            want += [f"{c} drop {x}" for x in d]
            d = []
        st.append(f'    println("{c} end");')
        want.append(f"{c} end")
        want += [f"{c} drop {x}" for x in d]
    else:
        st.append(f"    let mut d: VecDeque[Tag] = VecDeque.with_capacity({rng.randrange(0, 6)});")
        d, n = [], 0
        for _ in range(rng.randrange(3, 20)):
            op = rng.randrange(4)
            if op <= 1:
                n += 1
                if op == 0:
                    st.append(f"    d.push_back({T(n)});")
                    d.append(n)
                else:
                    st.append(f"    d.push_front({T(n)});")
                    d.insert(0, n)
            elif op == 2 and d:
                if rng.random() < 0.5:
                    st.append("    d.pop_front();")
                    want.append(f"{c} drop {d.pop(0)}")
                else:
                    st.append("    d.pop_back();")
                    want.append(f"{c} drop {d.pop()}")
            elif op == 3 and d and rng.random() < 0.3:
                st.append("    d.clear();")
                want += [f"{c} drop {x}" for x in d]
                d = []
        st.append(f'    println("{c} end");')
        want.append(f"{c} end")
        want += [f"{c} drop {x}" for x in d]
    return st, want


HEAD = """#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Tag {
    c: i64,
    k: i64,
}

impl Drop for Tag {
    fn drop(mut ref self) {
        println(f"{self.c} drop {self.k}");
    }
}

fn o[T: Display](v: Option[T]) -> String {
    match v {
        Some(x) => f"S{x}",
        None => "N".to_string(),
    }
}

fn vs(v: Vec[i64]) -> String {
    let mut s = String.new();
    for x in v.iter() {
        s.push_str(f"{x},");
    }
    s
}

fn sm(m: SortedMap[i64, i64]) -> String {
    let mut s = String.new();
    for (k, v) in m.iter() {
        s.push_str(f"{k}:{v},");
    }
    s
}

fn okv(p: Option[(ref i64, ref i64)]) -> String {
    match p {
        Some((k, v)) => f"S{k}:{v}",
        None => "N".to_string(),
    }
}

fn pkv(p: Option[(i64, i64)]) -> String {
    match p {
        Some((k, v)) => f"S{k}:{v}",
        None => "N".to_string(),
    }
}

fn rkv[I: Iterator[Item = (ref i64, ref i64)]](it: own I) -> String {
    let mut s = String.new();
    for (k, v) in it {
        s.push_str(f"{k}:{v},");
    }
    s
}

"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--cases", type=int, default=120)
    ap.add_argument("--lanes", default="interp,build")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    rep = Report("collections_model")
    fns, calls, want = [], [], []
    gens = [sm_case, ss_case, dq_case, pq_case, drop_case]
    for c in range(args.cases):
        st, w = gens[c % len(gens)](rng, c)
        fns.append(f"fn case{c}() {{\n" + "\n".join(st) + "\n}\n")
        calls.append(f"    case{c}();")
        want += w
    src = HEAD + "\n".join(fns) + "\nfn main() {\n" + "\n".join(calls) + "\n}\n"
    res = run(src, backends=tuple(args.lanes.split(",")))
    rep.check_runs(res, [" ".join(x.split(" ", 2)[:2]) for x in want], want)
    rep.finish()


if __name__ == "__main__":
    main()
