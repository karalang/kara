#!/usr/bin/env python3
"""Twelfth generator: gen12.py <seed>. Front-end robustness: a corpus
program (chosen by the seed from every `corpus/**/source.kara` under 6 KB,
in sorted order) mutated 1 to 4 times at token boundaries: delete,
duplicate or swap tokens, truncate, swap an identifier for another one from
the file or a type for another type, unbalance a bracket, insert non-ASCII
(accents, CJK, emoji, a zero-width space, a BOM, a combining mark), turn
line endings into CRLF or lone CR, insert a keyword. Prints the mutant;
`--from` prints the corpus path it came from. run12.py is its harness."""
import random, sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from klex import lex  # noqa: E402

CORPUS = Path(__file__).resolve().parents[2] / "corpus"
TYPES = ["i64", "i32", "u8", "f64", "bool", "char", "String", "Str", "Vec[i64]", "Option[i64]", "Map[String, i64]", "()", "Self", "T", "Never"]
KEYWORDS = ["fn", "let", "mut", "ref", "own", "match", "if", "else", "for", "in", "while", "loop", "break", "continue", "return",
            "struct", "enum", "impl", "trait", "shared", "weak", "pub", "import", "const", "defer", "errdefer", "par", "yield",
            "with", "async", "await", "type", "where", "as", "unsafe", "extern", "freeze", "providers", "requires", "ensures", "_", "?"]
UNI = ["é", "日本", "😀", "​", "﻿", "́", "ß", "İ", " ", " ", "Ω", "\U0001f468‍\U0001f469"]
OPEN = "([{"
CLOSE = ")]}"


def pool():
    return sorted(str(p) for p in CORPUS.rglob("source.kara") if p.stat().st_size < 6000)


def mutate(src, r):
    toks = lex(src)
    if not toks:
        return src + r.choice(KEYWORDS)
    c = r.randint(0, 13)
    t = r.randrange(len(toks))
    s, e, txt = toks[t]
    if c == 0:   # delete a token
        return src[:s] + src[e:]
    if c == 1:   # duplicate a token
        return src[:e] + " " + txt + src[e:]
    if c == 2 and t + 1 < len(toks):  # swap two adjacent tokens
        s2, e2, t2 = toks[t + 1]
        return src[:s] + t2 + src[e:s2] + txt + src[e2:]
    if c == 3:   # truncate at a token boundary or mid-token
        cut = r.choice([s, e, (s + e) // 2])
        return src[:cut]
    if c == 4:   # identifier for another identifier of the file
        ids = [x for x in toks if x[2][:1].isalpha() or x[2][:1] == "_"]
        if ids:
            s, e, _ = r.choice(ids)
            return src[:s] + r.choice(ids)[2] + src[e:]
    if c == 5:   # a type for another type
        tys = [x for x in toks if x[2] in TYPES]
        if tys:
            s, e, _ = r.choice(tys)
            return src[:s] + r.choice(TYPES) + src[e:]
    if c == 6:   # unbalance: drop or add a bracket
        bs = [x for x in toks if x[2] in OPEN + CLOSE]
        if bs:
            s, e, _ = r.choice(bs)
            return src[:s] + src[e:] if r.random() < 0.5 else src[:s] + r.choice(OPEN + CLOSE) + src[s:]
    if c == 7:   # non-ASCII at a token boundary
        return src[:s] + r.choice(UNI) + src[s:]
    if c == 8:   # non-ASCII inside a token (a string or identifier)
        if e - s > 1:
            m = r.randrange(s + 1, e)
            return src[:m] + r.choice(UNI) + src[m:]
    if c == 9:   # every line ending to CRLF
        return src.replace("\n", "\r\n")
    if c == 10:  # one line ending to CRLF or a lone CR
        nl = [i for i, ch in enumerate(src) if ch == "\n"]
        if nl:
            i = r.choice(nl)
            return src[:i] + r.choice(["\r\n", "\r"]) + src[i + 1:]
    if c == 11:  # a keyword at a token boundary
        return src[:s] + r.choice(KEYWORDS) + " " + src[s:]
    if c == 12:  # move a token far away
        o = r.randrange(len(toks))
        so = toks[o][0]
        rest = src[:s] + src[e:]
        so = so if so < s else so - (e - s)
        return rest[:so] + txt + " " + rest[so:]
    # c == 13: a run of tokens deleted
    t2 = min(len(toks) - 1, t + r.randint(1, 8))
    return src[:s] + src[toks[t2][1]:]


def build(seed, files=None):
    r = random.Random(seed)
    files = files or pool()
    f = files[r.randrange(len(files))]
    src = Path(f).read_text(encoding="utf-8", errors="replace")
    for _ in range(r.randint(1, 4)):
        src = mutate(src, r)
    return f, src


if __name__ == "__main__":
    f, src = build(int(sys.argv[1]))
    sys.stdout.write(f + "\n" if "--from" in sys.argv else src)
