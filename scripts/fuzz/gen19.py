#!/usr/bin/env python3
"""Regex and Unicode-normalization programs, one per seed: gen19.py <seed>

Builds on conformance/regex.py, which holds every std.regex method to the
Rust `regex` crate (conformance/regex_oracle) in one large program. Here
each seed is its own small program, and the same calls run in two shapes:

  - plain: the conformance file's `case`, the Regex a local;
  - held:  the Regex compiled into a struct inside a Vec, the Vec moved into
    an inner block and used through an index, the pattern compiled and
    dropped twice more first, and every result (Matches, Captures, split
    pieces, replacements) kept in locals that outlive the Regex and printed
    after its block ends. Same lines as plain, so the crate's oracle holds
    for both, and the ASan lane sees the results outlive their Regex.

Then String.normalize (docs/library/strings.md § Equality and
normalization) in all four forms over strings drawn from combining marks in
and out of canonical order, precomposed letters, singletons (U+212B, U+2126),
composition exclusions (U+0344, U+0958), Hangul syllables and conjoining
jamo, ligatures, compatibility and width variants and a long NFKD expansion,
all assigned before Unicode 15 so Python's unicodedata (15.1) and the
runtime's tables agree. Its oracle is unicodedata; per string the program
prints each form's bytes, two round trips, and per pair whether NFC and
NFKC make them equal, and the number of distinct NFC keys in a Map.

generate(seed) returns {"source", "regex_cases", "norm", "expected_norm"};
the regex lines come from the crate, in run19.py."""
import random
import sys
import unicodedata
from pathlib import Path

CONF = Path(__file__).resolve().parents[2] / "conformance"
sys.path.insert(0, str(CONF))
import importlib.util  # noqa: E402
_spec = importlib.util.spec_from_file_location("conf_regex", CONF / "regex.py")  # not the pip `regex`
conf_regex = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(conf_regex)
from harness import kara_str  # noqa: E402

HELD = r'''
struct Held {
    re: Regex,
    tag: i64,
}

fn compile_held(p: Str) -> Option[Vec[Held]] {
    let mut k = 0;
    while k < 2 {
        let _again = Regex.compile(p);
        k += 1;
    }
    match Regex.compile(p) {
        Ok(re) => {
            let mut v: Vec[Held] = Vec.new();
            v.push(Held { re: re, tag: 1 });
            Some(v)
        }
        Err(_) => None,
    }
}

fn case_held(p: Str, t: Str, r: Str) {
    let esc = Regex.escape(t);
    let whole = match Regex.compile(esc.as_str()) {
        Ok(lit) => match lit.find(t) {
            Some(m) => m.start == 0 and m.end == t.len(),
            None => false,
        },
        Err(_) => false,
    };
    println(f"X {hex_encode(esc.bytes())} {whole}");
    match compile_held(p) {
        None => println("C err"),
        Some(hs) => {
            println("C ok");
            let mut is = false;
            let mut first: Option[Match] = None;
            let mut all: Vec[Match] = Vec.new();
            let mut pieces: Vec[String] = Vec.new();
            let mut r1 = String.new();
            let mut ra = String.new();
            let mut one: Option[Captures] = None;
            let mut every: Vec[Captures] = Vec.new();
            {
                let moved = hs;
                is = moved[0].re.is_match(t);
                first = moved[0].re.find(t);
                all = moved[0].re.find_all(t);
                for piece in moved[0].re.split(t) {
                    pieces.push(piece.to_string());
                }
                r1 = moved[0].re.replace(t, r);
                ra = moved[0].re.replace_all(t, r);
                one = moved[0].re.captures(t);
                every = moved[0].re.captures_all(t);
            }
            println(f"M {is}");
            println(f"F {span(first)}");
            let mut a = String.new();
            for m in all.into_iter() {
                if a.len() > 0 {
                    a.push_str(",");
                }
                a.push_str(span(Some(m)).as_str());
            }
            println(f"A {a}");
            let mut s = String.new();
            let mut fst = true;
            for piece in pieces.iter() {
                if not fst {
                    s.push_str(",");
                }
                fst = false;
                s.push_str(hex_encode(piece.bytes()).as_str());
            }
            println(f"S {s}");
            println(f"R {hex_encode(r1.bytes())}");
            println(f"RA {hex_encode(ra.bytes())}");
            match one {
                Some(c) => println(f"K {caps(c)}"),
                None => println("K none"),
            }
            for c in every.iter() {
                println(f"KA {caps(c)}");
            }
            println("E");
        }
    }
}
'''

NORM = r'''
fn hx(s: Str) -> String {
    hex_encode(s.bytes())
}

fn nz(s: Str) {
    let c = s.normalize(NormalizationForm.Nfc);
    let d = s.normalize(NormalizationForm.Nfd);
    let kc = s.normalize(NormalizationForm.Nfkc);
    let kd = s.normalize(NormalizationForm.Nfkd);
    println(f"N {hx(c.as_str())} {hx(d.as_str())} {hx(kc.as_str())} {hx(kd.as_str())}");
    println(f"I {c.normalize(NormalizationForm.Nfd) == d} {d.normalize(NormalizationForm.Nfc) == c} {kd.normalize(NormalizationForm.Nfkc) == kc} {c.normalize(NormalizationForm.Nfkd) == kd}");
}

fn pair(a: Str, b: Str) {
    println(f"P {a.normalize(NormalizationForm.Nfc) == b.normalize(NormalizationForm.Nfc)} {a.normalize(NormalizationForm.Nfkc) == b.normalize(NormalizationForm.Nfkc)} {a == b}");
}
'''

# Each assigned well before Unicode 15.
POOL = ["a", "z", " ", "é", "é", "Å", "Å", "Å", "Ω", "Ω", "ﬁ", "fi",
        "½", "²", "Ｆ", "ẛ̣", "q̣̇", "q̣̇", "̣", "̇",
        "한", "한", "가", "ᆨ", "̈́", "̈́", "क़",
        "ǅ", " ", " ", "　", "ﾊﾟ", "が", "が", "ö",
        "ö", "ő", "́", "İ", "ﷺ", "\U0001d400", "Ǻ", "ཱི",
        "ḍ̇", "ḍ̇", "⾡d"[:1], "Ḉ", "ำ", "①", "㎡"]
FORMS = ["NFC", "NFD", "NFKC", "NFKD"]


def norm_strings(rng):
    return ["".join(rng.choice(POOL) for _ in range(rng.randrange(0, 7))) for _ in range(rng.randrange(3, 7))]


def expected_norm(strs):
    out = []
    n = lambda f, s: unicodedata.normalize(f, s)  # noqa: E731
    for s in strs:
        c, d, kc, kd = (n(f, s) for f in FORMS)
        out.append("N " + " ".join(x.encode().hex() for x in (c, d, kc, kd)))
        out.append(f"I {str(n('NFD', c) == d).lower()} {str(n('NFC', d) == c).lower()} "
                   f"{str(n('NFKC', kd) == kc).lower()} {str(n('NFKD', c) == kd).lower()}")
    for a, b in zip(strs, strs[1:]):
        out.append(f"P {str(n('NFC', a) == n('NFC', b)).lower()} {str(n('NFKC', a) == n('NFKC', b)).lower()} "
                   f"{str(a == b).lower()}")
    out.append(f"D {len({n('NFC', s) for s in strs})}")
    return out


def generate(seed):
    rng = random.Random(seed)
    cases = []
    for _ in range(rng.randrange(3, 8)):
        if rng.random() < 0.1:
            p = rng.choice(conf_regex.INVALID)
        else:
            p = conf_regex.alt(rng, 0, [])
        t = "".join(rng.choice(conf_regex.TEXT_ALPHA) for _ in range(rng.randrange(0, 14)))
        cases.append((p, t, rng.choice(conf_regex.REPS), rng.choice(["plain", "held"])))
    strs = norm_strings(rng)
    calls = [f"    {'case' if sh == 'plain' else 'case_held'}({kara_str(p)}, {kara_str(t)}, {kara_str(r)});"
             for p, t, r, sh in cases]
    calls += [f"    nz({kara_str(s)});" for s in strs]
    calls += [f"    pair({kara_str(a)}, {kara_str(b)});" for a, b in zip(strs, strs[1:])]
    calls.append("    let mut keys: Map[String, i64] = Map.new();")
    calls += [f"    keys.insert({kara_str(s)}.normalize(NormalizationForm.Nfc), {i});" for i, s in enumerate(strs)]
    calls.append('    println(f"D {keys.len()}");')
    nre = len(cases)
    main = lambda cs: "\nfn main() {\n" + "\n".join(cs) + "\n}\n"  # noqa: E731
    src = conf_regex.KARA + HELD + NORM + main(calls)
    # The same calls as two programs, one opt-in each (B-2026-12-04-16: a
    # build that uses both does not link).
    src_re = conf_regex.KARA + HELD + main(calls[:nre])
    src_norm = "import std.encoding.{hex_encode};\n" + NORM + main(calls[nre:])
    return {"source": src, "source_regex": src_re, "source_norm": src_norm, "regex_cases": [(p, t, r) for p, t, r, _ in cases], "norm": strs,
            "expected_norm": expected_norm(strs)}


if __name__ == "__main__":
    print(generate(int(sys.argv[1]))["source"])
