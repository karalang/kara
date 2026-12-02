"""docs/library/time-random-env.md § `Clock`, § `RandomSource`, § `Env` and
§ Testing with fixed values, against Python's integer arithmetic.

- `Instant`: readings taken under a fake `ClockProvider` at random
  monotonic nanoseconds (negative ones too: the origin is the process's
  own), then `later - earlier`, `i + d`, the comparisons, and
  `i.elapsed()` under a later fake, each held to the nanosecond sums.
  `SystemTime.now().since_epoch()` must give the fake's `wall_ns`, and
  `Clock.now()` its `now`; each reading must come from the one method the
  page names, since the fake gives the other two values that differ.
- `RandomSource`: under a fake `RandomProvider` (a 64-bit LCG whose state
  advances in `next_u64(mut ref self)`), `random.next_u64()` must give the
  fake's sequence in order, and `uuid.v4()` must keep the page's form (36
  lowercase characters, version 4, variant 8, 9, a or b) whatever bits the
  fake hands it.
- `Env`: `env.set` then `env.var` of random names and values (non-ASCII,
  spaces, `=` in the value, empty) must read the value back, and a name
  never set must be `Err(VarError.NotPresent)`, displayed as the io.md
  phrase. `env.temp_dir()` must be `TMPDIR` as `env.set` left it, or
  `/tmp` when it is empty, and a fake `EnvProvider`'s `temp_dir` under
  `with_provider`. `process.id()` (io.md § Processes) must equal the first
  field of Linux's `/proc/self/stat`, the same on every call.

    python3 conformance/time_env_model.py [--seed N] [--cases N] [--lanes interp,build,asan]
"""

import argparse
import random

from harness import Report, kara_str, run

M64 = (1 << 64) - 1
LCG_A, LCG_C = 6364136223846793005, 1442695040888963407


def lcg(s):
    return (s * LCG_A + LCG_C) & M64


def ns(rng):
    k = rng.randrange(4)
    if k == 0:
        return rng.randrange(-1000, 1000)
    if k == 1:
        return rng.randrange(-(1 << 40), 1 << 40)
    if k == 2:
        return rng.randrange(-(1 << 60), 1 << 60)
    return rng.choice([0, 1, -1, 999_999_999, 1_000_000_000, -1_000_000_000])


VCHARS = list("abcXYZ019 _-=.,:/") + ["é", "ß", "語", "🙂", "\t"]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--cases", type=int, default=200)
    ap.add_argument("--lanes", default="interp,build")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    rep = Report("time_env_model")
    fns, calls, want = [], [], []
    for c in range(args.cases):
        x, y, z, d = ns(rng), ns(rng), ns(rng), ns(rng)
        w, s = rng.randrange(0, 1 << 62), rng.randrange(0, 1 << 40)
        b = [f"fn case{c}() {{",
             f"    let a = at({x});",
             f"    let b = at({y});",
             f"    let d = Duration.ns({d});",
             f'    println(f"{c} sub {{(b - a).as_ns()}}");',
             f'    println(f"{c} add {{((a + d) - a).as_ns()}} {{(a + d) == b}} {{(a + d) < b}} {{(a + d) >= b}}");',
             f'    println(f"{c} cmp {{a == b}} {{a != b}} {{a < b}} {{a <= b}} {{a > b}} {{a >= b}}");',
             f"    let e = with_provider[Clock](FakeClock {{ mono: {z}, wall: {w}, secs: {s} }}, || {{",
             "        let e = a.elapsed().as_ns();",
             "        let t = SystemTime.now().since_epoch().as_ns();",
             '        f"{e} {t} {Clock.now()}"',
             "    });",
             f'    println(f"{c} read {{e}}");']
        want += [f"{c} sub {y - x}",
                 f"{c} add {d} {str(x + d == y).lower()} {str(x + d < y).lower()} {str(x + d >= y).lower()}",
                 f"{c} cmp " + " ".join(str(v).lower() for v in (x == y, x != y, x < y, x <= y, x > y, x >= y)),
                 f"{c} read {z - x} {w} {s}"]
        seed = rng.getrandbits(64)
        n = rng.randrange(1, 5)
        b += [f"    with_provider[RandomSource](Lcg {{ s: id_u64({seed}) }}, || {{",
              "        let mut out = String.new();",
              f"        for _ in 0..{n} {{",
              '            out.push_str(f"{random.next_u64()},");',
              "        }",
              f'        println(f"{c} rnd {{out}}");',
              f'        println(f"{c} uuid {{uuid_ok(uuid.v4())}} {{uuid_ok(uuid.v4())}}");',
              "    });"]
        st, seq = seed, []
        for _ in range(n):
            st = lcg(st)
            seq.append(st)
        want += [f"{c} rnd " + "".join(f"{v}," for v in seq), f"{c} uuid ok ok"]
        name = "KARA_TEM_" + "".join(rng.choice("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_") for _ in range(rng.randrange(1, 8))) + f"_{c}"
        val = "".join(rng.choice(VCHARS) for _ in range(rng.randrange(0, 10)))
        b += [f"    env.set({kara_str(name)}, {kara_str(val)});",
              f"    println(f\"{c} env {{got({kara_str(name)}) == {kara_str(val)}}} {{got({kara_str(name + '_UNSET')})}}\");"]
        want.append(f"{c} env true E:NotPresent:environment variable not found")
        tmp = "/" + "".join(rng.choice(VCHARS[:17]) for _ in range(rng.randrange(0, 8)))
        if rng.random() < 0.3:
            tmp = ""
        fake = "/fake" + str(c)
        b += [f"    env.set(\"TMPDIR\", {kara_str(tmp)});",
              f"    println(f\"{c} tmp {{env.temp_dir()}} {{with_provider[Env](FakeTmp {{ dir: {kara_str(fake)}.to_string() }}, || env.temp_dir())}}\");",
              f"    println(f\"{c} pid {{process.id() == proc_self_pid()}} {{process.id() == process.id()}}\");"]
        want += [f"{c} tmp {tmp if tmp else '/tmp'} {fake}", f"{c} pid true true"]
        b.append("}")
        fns.append("\n".join(b))
        calls.append(f"    case{c}();")
    head = """import std.random;
import std.uuid;
import std.time.{ClockProvider, Duration, Instant, SystemTime};
import std.random.{RandomProvider};
import std.env.{EnvProvider};

struct FakeClock {
    mono: i64,
    wall: i64,
    secs: i64,
}

impl ClockProvider for FakeClock {
    fn now(ref self) -> i64 {
        self.secs
    }
    fn monotonic_ns(ref self) -> i64 {
        self.mono
    }
    fn wall_ns(ref self) -> i64 {
        self.wall
    }
}

struct Lcg {
    s: u64,
}

impl RandomProvider for Lcg {
    fn next_u64(mut ref self) -> u64 {
        self.s = self.s.wrapping_mul(LCG_A).wrapping_add(LCG_C);
        self.s
    }
}

struct FakeTmp {
    dir: String,
}

impl EnvProvider for FakeTmp {
    fn temp_dir(ref self) -> String {
        self.dir.clone()
    }
}

// The process id as Linux reports it: the first field of /proc/self/stat.
fn proc_self_pid() -> i64 {
    let stat = fs.read_to_string("/proc/self/stat").unwrap();
    let first = stat.split(" ").next().unwrap();
    i64.parse(first).unwrap()
}

fn id_u64(v: u64) -> u64 {
    v
}

fn at(mono: i64) -> Instant {
    with_provider[Clock](FakeClock { mono: mono, wall: -1, secs: -1 }, || Instant.now())
}

fn uuid_ok(u: String) -> String {
    let b = u.bytes();
    if b.len() != 36 {
        return f"len {b.len()}";
    }
    for i in 0..36 {
        let ch = b[i];
        if i == 8 or i == 13 or i == 18 or i == 23 {
            if ch != 45 {
                return f"dash {i}";
            }
        } else if not ((ch >= 48 and ch <= 57) or (ch >= 97 and ch <= 102)) {
            return f"hex {i}";
        }
    }
    if b[14] != 52 {
        return "version";
    }
    if not (b[19] == 56 or b[19] == 57 or b[19] == 97 or b[19] == 98) {
        return "variant";
    }
    "ok".to_string()
}

fn got(name: Str) -> String {
    match env.var(name) {
        Ok(v) => v,
        Err(VarError.NotPresent) => f"E:NotPresent:{VarError.NotPresent}",
        Err(e) => f"E:other:{e}",
    }
}

"""
    head = head.replace("LCG_A", f"id_u64({LCG_A})").replace("LCG_C", f"id_u64({LCG_C})")
    src = head + "\n\n".join(fns) + "\n\nfn main() {\n" + "\n".join(calls) + "\n}\n"
    res = run(src, backends=tuple(args.lanes.split(",")))
    rep.check_runs(res, [" ".join(w.split(" ", 2)[:2]) for w in want], want)
    rep.finish()


if __name__ == "__main__":
    main()
