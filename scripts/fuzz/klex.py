"""A small Kara lexer for gen12: enough to mutate at token boundaries and to
compare token streams before and after `karac fmt`. Comments and whitespace
are dropped; an f-string is one token (its text, unparsed)."""
import re

PUNCT = sorted("""..= ... ..< :: -> => == != <= >= && || += -= *= /= %= &= |= ^= <<= >>= << >> .. ?. ??
+ - * / % = < > ! & | ^ ~ ? : ; , . ( ) [ ] { } @ # $ \\""".split(), key=len, reverse=True)
ID = re.compile(r"[A-Za-z_À-￿][A-Za-z0-9_À-￿]*")
NUM = re.compile(r"(0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+|[0-9][0-9_]*(\.[0-9][0-9_]*)?([eE][+-]?[0-9_]+)?)([iuf](8|16|32|64|128|size))?")


def _string(src, i, holes=False):
    """src[i] is the opening quote; returns the index after the closing one.
    Only an f-string (holes=True) has `{..}` holes that can hold quotes."""
    j = i + 1
    depth = 0
    while j < len(src):
        c = src[j]
        if c == "\\":
            j += 2; continue
        if not holes:
            if c == '"':
                return j + 1
            j += 1; continue
        if c == "{" and depth >= 0:
            depth += 1
        elif c == "}" and depth > 0:
            depth -= 1
        elif c == '"' and depth == 0:
            return j + 1
        elif c == '"' and depth > 0:  # a plain string inside an f-string hole
            k = _string(src, j); j = k; continue
        j += 1
    return len(src)


def lex(src):
    """Returns [(start, end, text)] for every token; raises nothing."""
    out = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if c.isspace():
            i += 1; continue
        if src.startswith("//", i):
            j = src.find("\n", i); i = n if j < 0 else j; continue
        if src.startswith("/*", i):
            d, j = 1, i + 2
            while j < n and d:
                if src.startswith("/*", j): d += 1; j += 2
                elif src.startswith("*/", j): d -= 1; j += 2
                else: j += 1
            i = j; continue
        if c == '"' or (c in "fr" and i + 1 < n and src[i + 1] == '"' and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))):
            s = i + (0 if c == '"' else 1)
            j = _string(src, s, c == "f") if c != "r" else (src.find('"', s + 1) + 1 or n)
            out.append((i, j, src[i:j])); i = j; continue
        if c == "'":
            m = re.compile(r"'(\\u\{[0-9a-fA-F]+\}|\\x[0-9a-fA-F]{2}|\\.|[^\\'])'").match(src, i)
            if m:
                out.append((i, m.end(), m.group())); i = m.end(); continue
        m = NUM.match(src, i) if c.isdigit() else None
        if m:
            out.append((i, m.end(), m.group())); i = m.end(); continue
        m = ID.match(src, i)
        if m:
            out.append((i, m.end(), m.group())); i = m.end(); continue
        for p in PUNCT:
            if src.startswith(p, i):
                out.append((i, i + len(p), p)); i += len(p); break
        else:
            out.append((i, i + 1, c)); i += 1
    return out


def texts(src):
    return [t for _, _, t in lex(src)]
