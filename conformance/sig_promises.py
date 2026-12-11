"""Every `fn` signature the library docs state, held to the declaration karac has.

A signature is read from docs/library/*.md and docs/design.md: a table
cell `fn ...`, or a line of a code block that declares without a body
(`fn fs.read_to_string(path: Str) -> ... with reads(FileSystem) blocks`,
a line inside `impl Owner { ... }` or `trait Name { ... }`). Its owner is the
type the section is about: the impl or trait it sits in, the dotted path it
is written with, or the section heading's first backticked type, unless
conformance/sig_promises/owners.toml says otherwise. A signature whose owner
the file sends to `skip` is a non-cell, with its reason.

Each cell becomes probes, every one a function of its own in a generated
program that `karac check` reads:

- type: the method as a value, `let f: Fn(<self mode> Owner, <params>) -> R
  = Owner.m;`. A function type carries every parameter's mode, so `own`,
  `mut ref` and bare (a borrow) are compared, and the types. Where the
  signature has its own generics or returns `impl Trait`, the probe calls
  the method instead, with parameters in the doc's modes, and checks the
  result against `R` (an `impl Trait[Item = X]` result against a bound);
- trait: a `trait Name { ... }` block is implemented on a fresh struct with
  the doc's signatures, which karac compares with the trait's own;
- effects: `pub fn ... with <the doc's clause> { <the call> }` must be
  clean (the declaration performs nothing the doc omits), and the clause
  with any one effect taken out must be refused (the doc names nothing the
  declaration lacks).

A cell may be marked known-broken in owners.toml (`broken = "B-..."`): it
is counted, and fails once it holds.

    python3 conformance/sig_promises.py [--filter SUBSTR] [--map] [-v]

`--map` rewrites conformance/sig_promises/SENTENCE_MAP.md from the docs.
"""

import argparse
import json
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

from harness import KARAC, ROOT

HERE = Path(__file__).resolve().parent / "sig_promises"
# A method karac implements natively has no value form yet: its probe is the call.
VALUE_GAP = re.compile(r"no associated function '\w+' on type|is a built-in function and cannot be used as a value")
PAGES = sorted((ROOT / "docs/library").glob("*.md")) + [ROOT / "docs/design.md"]

# What a type parameter of the owner stands for in a probe: a non-`Copy`
# type for elements (so a move is visible), a `Copy` one for values.
DEFAULT_SUBST = {"T": "String", "K": "String", "V": "i64", "E": "String", "U": "i64", "N": "4", "H": "SipHash13BuildHasher"}


def split_top(s, sep=","):
    out, depth, cur = [], 0, ""
    i = 0
    while i < len(s):
        c = s[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
        if depth == 0 and s.startswith(sep, i):
            out.append(cur)
            cur = ""
            i += len(sep)
            continue
        cur += c
        i += 1
    out.append(cur)
    return [x.strip() for x in out if x.strip()]


def find_top(s, word):
    """Index of ` word ` at bracket depth 0, or -1."""
    depth = 0
    for i, c in enumerate(s):
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
        elif depth == 0 and s.startswith(word, i) and (i == 0 or s[i - 1] == " "):
            end = i + len(word)
            if end == len(s) or s[end] in " (":
                return i
    return -1


def match_close(s, i):
    depth = 0
    for j in range(i, len(s)):
        if s[j] in "([{":
            depth += 1
        elif s[j] in ")]}":
            depth -= 1
            if depth == 0:
                return j
    return -1


class Sig:
    """A parsed `fn` signature."""

    def __init__(self, text):
        self.text = text
        s = text.strip().rstrip(";").strip()
        self.unsafe = False
        s = re.sub(r"^pub\s+", "", s)
        if s.startswith("unsafe "):
            self.unsafe = True
            s = s[len("unsafe "):]
        m = re.match(r"fn\s+([A-Za-z_][\w.]*)", s)
        if not m:
            raise ValueError("not a fn signature")
        self.name = m.group(1)
        rest = s[m.end():]
        self.generics = []
        if rest.startswith("["):
            j = match_close(rest, 0)
            self.generics = split_top(rest[1:j])
            rest = rest[j + 1:]
        if not rest.startswith("("):
            raise ValueError("no parameter list")
        j = match_close(rest, 0)
        if j < 0:
            raise ValueError("unclosed parameter list")
        self.params = []
        self.named = []  # after `;`: named parameters, each with a default
        self.self_mode = None  # None: no receiver
        plist = rest[1:j]
        semi = split_top(plist, ";") if ";" in plist else [plist]
        if ";" in plist:
            positional = plist[: plist.index(";")]
            for p in split_top(plist[plist.index(";") + 1:]):
                self.named.append(p)
        else:
            positional = plist
        del semi
        for p in split_top(positional):
            sm = re.fullmatch(r"(own |mut ref |ref |mut )?self", p)
            if sm:
                self.self_mode = (sm.group(1) or "").strip()
                continue
            pm = re.match(r"(\w+)\s*:\s*(.*)", p)
            if not pm:
                raise ValueError(f"parameter `{p}`")
            self.params.append((pm.group(1), pm.group(2).strip()))
        rest = rest[j + 1:].strip()
        self.ret = None
        self.where = None
        self.effects = None
        for kw in ("where", "with"):
            k = find_top(rest, kw)
            if k >= 0:
                val = rest[k + len(kw):].strip()
                # A `with` after a `where` (or the reverse) ends the other.
                other = "with" if kw == "where" else "where"
                ko = find_top(val, other)
                if ko >= 0:
                    val = val[:ko].strip()
                setattr(self, "where" if kw == "where" else "effects", val)
        cut = min([x for x in (find_top(rest, "where"), find_top(rest, "with")) if x >= 0] or [len(rest)])
        head = rest[:cut].strip()
        if head.startswith("->"):
            self.ret = head[2:].strip()
        elif head:
            raise ValueError(f"unexpected `{head}` after the parameters")


def strip_comment(line):
    depth_q = False
    for i, c in enumerate(line):
        if c == '"':
            depth_q = not depth_q
        if not depth_q and line.startswith("//", i):
            return line[:i].rstrip()
    return line.rstrip()


ASSOC = {}  # (page, line of a trait block) -> its `type X;` lines
VALUE_DISAGREE = []  # (cell, message): the value form refused where the call is accepted
TRAIT_CFG = {}  # owners.toml [trait.Name]: assoc = {X = "Type"}, extra = "items the impl needs"


def extract():
    """Every signature the docs state: dicts with page, line, kind, heading, block, sig."""
    out = []
    for p in PAGES:
        lines = p.read_text().splitlines()
        heading = ""
        inblock = False
        block = None
        block_line = None
        intro = ""  # the paragraph a table follows
        prev = ""
        table_owner = None  # a first column `Owner.name` names the owner of the rows after it
        for n, line in enumerate(lines, 1):
            if line.startswith("|") and not prev.startswith("|"):
                table_owner = None
            if not line.startswith("|") and line.strip() and not inblock:
                intro = line if not line.startswith("#") else ""
            prev = line
            if line.startswith("```"):
                inblock = not inblock
                block = None
                continue
            if not inblock:
                if re.match(r"#+ ", line):
                    heading = line
                    continue
                col0 = line.split("|")[1].strip() if line.startswith("|") else ""
                mo = re.fullmatch(r"`([A-Z]\w*)\.\w+`", col0)
                if mo:
                    table_owner = mo.group(1)
                    # `BufReader.new` returning `BufReader[R]` makes the
                    # rows after it methods of `BufReader[R]`, not of a bare
                    # `BufReader` whose argument the checker cannot see.
                    mg = re.search(rf"-> ({table_owner}\[[^`\]]*\])", line)
                    if mg:
                        table_owner = mg.group(1)
                for m in re.finditer(r"`((?:pub )?(?:unsafe )?fn [^`]+)`", line):
                    kind = "table" if line.startswith("|") else "prose"
                    out.append(dict(page=p.name, line=n, kind=kind, heading=heading, block=None, sig=m.group(1),
                                    intro=intro if kind == "table" else "", table_owner=table_owner if kind == "table" else None))
                continue
            s = strip_comment(line).strip()
            if re.match(r"(?:pub )?(?:impl|trait)\b.*\{$", s) and not line.startswith(" "):
                block = s
                block_line = n
                ASSOC[(p.name, n)] = []
                continue
            if block and re.match(r"type \w+.*;$", s):
                ASSOC[(p.name, block_line)].append(s)
                continue
            if line.startswith("}"):
                block = None
                continue
            if re.match(r"(?:pub )?(?:unsafe )?fn ", s) and not s.endswith("{") and not s.endswith("}"):
                if block is None and line.startswith(" "):
                    continue
                out.append(dict(page=p.name, line=n, kind="block", heading=heading, block=block, sig=s,
                                block_line=block_line if block else None))
    return out


def load_config():
    cfg = tomllib.loads((HERE / "owners.toml").read_text())
    return cfg


def section_settings(item, cfg):
    """Per-cell settings (subst, call, ...) a matching [[section]] gives."""
    for rule in cfg.get("section", []):
        if rule["page"] != item["page"]:
            continue
        if "heading" in rule and rule["heading"] != heading_text(item["heading"]):
            continue
        if "block" in rule and rule["block"] != (item["block"] or ""):
            continue
        if "intro" in rule and rule["intro"] not in item.get("intro", ""):
            continue
        return {k: v for k, v in rule.items() if k in ("subst", "call", "no_effects", "bound", "self_type", "recv_from", "arg_types", "no_return")}
    return {}


def heading_text(h):
    return re.sub(r"^#+\s*", "", h).strip()


def owner_of(item, cfg):
    """(owner, kind, imports, note) for one extracted signature."""
    owner, kind, imports, note = owner_of_raw(item, cfg)
    if item["page"] == "design.md" and kind not in ("skip", "free") and owner not in cfg.get("design_std", []):
        return None, "skip", [], "a program's own example code, not a library item"
    return owner, kind, imports, note


def owner_of_raw(item, cfg):
    page, head = item["page"], heading_text(item["heading"])
    for rule in cfg.get("section", []):
        if rule["page"] != page:
            continue
        if "heading" in rule and rule["heading"] != head:
            continue
        if "intro" in rule and rule["intro"] not in item.get("intro", ""):
            continue
        if "block" in rule and rule["block"] != (item["block"] or ""):
            continue
        if "kind" in rule and rule["kind"] != item["kind"]:
            continue
        if "skip" in rule:
            return None, "skip", [], rule["skip"]
        if "owner" not in rule and "as" not in rule:
            continue  # a rule that only gives settings
        return rule.get("owner"), rule.get("as", "type"), rule.get("imports", []), rule.get("note", "")
    if item["kind"] == "prose":
        return None, "skip", [], "a prose mention, not a statement of the signature"
    if item.get("table_owner"):
        return item["table_owner"], "type", [], ""
    if "." in re.search(r"fn\s+([\w.]+)", item["sig"]).group(1):
        return None, "type", [], ""
    m = re.match(r"\*\*`([A-Z]\w*(?:\[[^`]*\])?)`\*\*", item.get("intro", ""))
    if m:
        return m.group(1), "type", [], ""
    block = item["block"] or ""
    m = re.match(r"(?:pub )?impl(?:\[[^\]]*\])?\s+([\w.]+(?:\[[^{]*\])?)\s*\{$", block)
    if m and " for " not in block:
        return m.group(1).strip(), "type", [], ""
    m = re.match(r"(?:pub )?trait\s+(\w+)", block)
    if m:
        return m.group(1), "trait", [], ""
    if block:
        return None, "skip", [], "inside an example's `impl ... for` block: a program's own code"
    m = re.search(r"`([A-Z]\w*(?:\[[^`]*\])?)`", head)
    if m:
        return m.group(1), "type", [], ""
    return None, "unowned", [], ""


# The value an owner's effect parameter (`Pool[T, E, with F]`) takes: the
# empty set, which a type argument spells `with ()` (B-2026-12-05-9).
NO_EFFECTS = "\0no-effects"


def subst_types(t, subst):
    for k, v in subst.items():
        if v == NO_EFFECTS:
            # `Pool[T, E, with F]` is `Pool[T, E, with ()]` and
            # `EventBus[with E]` is `EventBus[with ()]`; `with F suspends`
            # is `with suspends`; a clause of `F` alone is `with ()`, so a
            # function value the probe hands in is known to hold nothing
            # and fits the spelled empty set.
            t = re.sub(rf",\s*with {re.escape(k)}(?=\s*\])", ", with ()", t)
            t = re.sub(rf"\[\s*with {re.escape(k)}(?=\s*\])", "[with ()", t)
            t = re.sub(rf"\bwith {re.escape(k)}\s+(?=[a-z(])", "with ", t)
            t = re.sub(rf"\bwith {re.escape(k)}(?![\w])", "with ()", t)
            continue
        t = re.sub(rf"(?<![\w.]){re.escape(k)}(?![\w])", v, t)
    return t


def owner_subst(owner, cfg_subst):
    """The owner with its parameters replaced, and the replacement map."""
    m = re.match(r"([\w.]+)(?:\[(.*)\])?$", owner)
    base, args = m.group(1), split_top(m.group(2) or "")
    subst = {}
    keep = []
    for a in args:
        a = a.split(":")[0].strip().lstrip("=")
        if a.startswith("with "):
            subst[a[len("with "):].strip()] = NO_EFFECTS
            keep.append("with ()")
            continue
        subst[a] = cfg_subst.get(a, DEFAULT_SUBST.get(a, "i64"))
        keep.append(subst[a])
    concrete = base + (f"[{', '.join(keep)}]" if keep else "")
    return base, concrete, subst


MODES = ("own ", "mut ref ", "ref ", "mut ")


def mode_type(t):
    for m in MODES:
        if t.startswith(m):
            return m.strip(), t[len(m):]
    return "", t


class Probe:
    def __init__(self, cell, kind, src, expect_error, what):
        self.cell, self.kind, self.src, self.expect_error, self.what = cell, kind, src, expect_error, what


def effect_terms(clause):
    return split_top(clause, " ") if clause else []


def build_probes(cell, idx, sig, owner, as_kind, cfg_cell):
    """The probes for one cell: a list of Probe, and helper items."""
    probes = []
    helpers = []
    subst_cfg = cfg_cell.get("subst", {})
    is_path = "." in sig.name
    name = sig.name.split(".")[-1]
    if as_kind == "trait":
        return probes, helpers  # trait blocks are probed whole, elsewhere
    if as_kind == "generic":
        base, concrete, subst = None, "S", {}
        item_t = subst_cfg.get("Self.Item", "String")
        bound = cfg_cell.get("bound", f"{owner}[Item = {item_t}]")
    elif owner is None and not is_path:
        # A free function: called by its bare name.
        base, concrete, subst = None, None, {}
    elif is_path:
        base, concrete, subst = None, None, {}
    else:
        base, concrete, subst = owner_subst(owner, subst_cfg)
    subst = dict(subst)
    subst.update({k: v for k, v in subst_cfg.items()})
    if concrete:
        subst["Self.Item"] = subst.get("Self.Item", "String")
        subst["Self"] = concrete
    # Method generics stay generics of the probe; `T: Copy` in a where clause
    # asks for a `Copy` element.
    if sig.where and re.search(r"\bT\s*:\s*[^,]*\bCopy\b", sig.where) and "T" in subst and "T" not in subst_cfg:
        subst["T"] = "i64"
        if concrete:
            base, concrete, _ = owner_subst(owner, {**subst_cfg, "T": "i64"})
            subst["Self"] = concrete
    for g in sig.generics:
        gn = g.split(":")[0].strip()
        gb = g.split(":", 1)[1].strip() if ":" in g else ""
        if re.match(r"(Fn|MutFn|OnceFn)\(", gb) and gn not in subst_cfg:
            # A closure parameter's type parameter stands for its bound: a
            # probe passes a closure value of that type.
            subst_cfg = {**subst_cfg, gn: subst_types(gb, subst)}
            subst[gn] = subst_cfg[gn]
            continue
        if gn not in subst_cfg and not any(re.search(rf"\b{re.escape(gn)}\b", t) for _, t in sig.params):
            subst_cfg = {**subst_cfg, gn: DEFAULT_SUBST.get(gn, "String")}
            subst[gn] = subst_cfg[gn]
    gens = [subst_types(g, subst) for g in sig.generics if g.split(":")[0].strip() not in subst_cfg]
    if as_kind == "generic":
        extra = [w.split(":", 1)[1].strip() for w in split_top(sig.where or "") if w.startswith("Self:")]
        gens = [f"S: {' + '.join([bound] + extra)}"] + gens
    gen_names = [g.split(":")[0].strip() for g in sig.generics]
    params = [(n, subst_types(t, subst)) for n, t in sig.params]
    ret = subst_types(sig.ret, subst) if sig.ret else None
    # An effect parameter the probe instantiates empty leaves the clause.
    no_effects = {k for k, v in subst.items() if v == NO_EFFECTS}
    effects = " ".join(t for t in effect_terms(sig.effects) if t not in no_effects) or None
    pre = f"p{idx}"
    # --- the type probe
    if cfg_cell.get("self_type"):
        concrete = cfg_cell["self_type"]
    recv_t = None
    if sig.self_mode is not None:
        recv_t = (f"{sig.self_mode} " if sig.self_mode and sig.self_mode != "ref" else "") + concrete
        if base == "Slice" and sig.self_mode == "mut ref":
            recv_t = "mut " + concrete  # design.md § Slices: a writable view is `mut Slice[T]`
    callee = sig.name if is_path or base is None else f"{base}.{name}"
    value_ok = not gens and not (ret and "impl " in ret) and not sig.unsafe and not cfg_cell.get("call") and not cfg_cell.get("recv_from") and sig.self_mode != "mut" and not any(t.startswith("escaping") for _, t in sig.params)
    if value_ok:
        args = ([recv_t] if recv_t else []) + [t for _, t in params]
        fty = f"Fn({', '.join(args)})" + (f" -> {ret}" if ret else "")
        # design.md § Function values: the effects carry into the type. A
        # clause that names a parameter cannot be written on a type.
        terms = effect_terms(effects)
        if not any(re.search(r"\((?:self|[a-z_]\w*)\)", t) for t in terms):
            fty += f" with {' '.join(terms)}" if terms else " with ()"
            fty = f"({fty})" if ret else fty
        probes.append(Probe(cell, "value", f"fn {pre}_type() {{\n    let f: {fty} = {callee};\n}}", False,
                            f"`{callee}` as a value is not `{fty}`"))
    # the call form, for the effect probes and where the value form cannot go
    plist = []
    prefix = ""
    if cfg_cell.get("recv_from"):
        # The receiver is made from a value: `["v: Vec[String]", "v.iter()"]`.
        src_param, src_expr = cfg_cell["recv_from"]
        plist.append(src_param)
        prefix = f"let mut recv = {src_expr}; "
    elif sig.self_mode is not None:
        rt = recv_t if sig.self_mode != "ref" else concrete
        if base == "Slice" and sig.self_mode == "mut ref":
            rt = "mut " + concrete  # design.md § Slices: a writable view is `mut Slice[T]`
        plist.append(f"recv: {rt}")
    # A probe may pass a parameter as a narrower type than the doc's, where
    # the doc's type is a closure the call site would otherwise check
    # (`+ CrossTask` for a task's body): `arg_types = { f = "..." }`.
    plist += [f"{n}: {cfg_cell.get('arg_types', {}).get(n, t)}" for n, t in params]
    call_args = ", ".join(n for n, _ in params)
    if sig.self_mode is not None:
        call = f"recv.{name}({call_args})"
    else:
        call = f"{callee}({call_args})"
    if sig.unsafe:
        call = f"unsafe {{ {call} }}"
    gsig = f"[{', '.join(gens)}]" if gens else ""
    sink_bound = ret[len("impl "):] if ret and ret.startswith("impl ") else None

    owned_ret = ret and not cfg_cell.get("no_return") and not sink_bound and not re.search(r"\bref\b|\bStr\b|\bSlice\[|\bSelf\b", ret)

    def probe_fn(fname, head):
        """The probe function `fname`, with its own sink for an `impl Trait` result."""
        if sink_bound:
            used = [g for g in gens if re.search(rf"\b{re.escape(g.split(':')[0].strip())}\b", sink_bound)]
            hg = ", ".join(used + [f"Q: {sink_bound}"])
            helper = f"fn {fname}_sink[{hg}](q: own Q) {{}}\n"
            body = f"{fname}_sink({call});"
        elif ret:
            helper, body = "", f"let v: {ret} = {call};"
        else:
            helper, body = "", f"{call};"
        return f"{helper}{head.format(name=fname)} {{\n    {prefix}{body}\n}}"

    def eff_fn(fname, clause):
        # An effect probe hands an owned result back to its caller: dropping
        # it inside would charge the probe the drop's own effects (closing a
        # socket sends).
        head = f"pub fn {{name}}{gsig}({', '.join(plist)})"
        if owned_ret:
            return f"{head.format(name=fname)} -> {ret}{clause} {{\n    {prefix}{call}\n}}"
        return probe_fn(fname, head + clause)

    want = f"a value that is `{ret}`" if sink_bound else (f"a `{ret}`" if ret else "a call")
    probes.append(Probe(cell, "type", probe_fn(f"{pre}_call", f"fn {{name}}{gsig}({', '.join(plist)})"), False,
                        f"`{call}` with the doc's parameter modes does not give {want}"))
    # --- the effect probes
    if not cfg_cell.get("no_effects"):
        terms = [subst_effect(t) for t in effect_terms(effects)]
        clause = f" with {' '.join(terms)}" if terms else ""
        probes.append(Probe(cell, "effects", eff_fn(f"{pre}_eff", clause), False,
                            "the call performs an effect the doc's clause does not name"))
        for k, t in enumerate(terms):
            if t == "panics":
                continue  # a clause never has to name `panics` (design.md §12), so leaving it out proves nothing
            rest = terms[:k] + terms[k + 1:]
            c2 = f" with {' '.join(rest)}" if rest else ""
            probes.append(Probe(cell, "effects", eff_fn(f"{pre}_eff{k}", c2), True,
                                f"the doc names `{t}`, which the declaration does not perform"))
    return probes, helpers


def subst_effect(t):
    return re.sub(r"\bself\b", "recv", t)


def trait_probe(idx, trait_line, items, assoc):
    """Implement the trait on a fresh struct with the doc's signatures."""
    m = re.match(r"(?:pub )?trait\s+(\w+)(\[[^\]]*\])?\s*(?::\s*([^{]*))?\{", trait_line)
    name, params, supers = m.group(1), m.group(2), (m.group(3) or "").strip()
    subst = {}
    args = []
    for prm in split_top(params[1:-1]) if params else []:
        if "=" in prm:
            continue  # a defaulted parameter takes its default
        pn = prm.split(":")[0].strip()
        subst[pn] = DEFAULT_SUBST.get(pn, "String")
        args.append(subst[pn])
    derive = [t.strip().split("[")[0] for t in supers.split("+") if t.strip()]
    lines = []
    if "Iterator" in derive:
        # Not derivable: the supertrait gets an impl of its own.
        derive.remove("Iterator")
        lines += [f"impl Iterator for Sig{idx} {{", "    type Item = i64;",
                  "    fn next(mut ref self) -> Option[i64] { todo() }", "}"]
    if derive:
        lines.append(f"#[derive({', '.join(derive)})]")
    lines += [f"struct Sig{idx} {{}}", f"impl {name}{'[' + ', '.join(args) + ']' if args else ''} for Sig{idx} {{"]
    tcfg = TRAIT_CFG.get(name, {})
    for a in assoc:
        am = re.match(r"type (\w+)", a)
        lines.append(f"    type {am.group(1)} = {tcfg.get('assoc', {}).get(am.group(1), 'i64')};")
    for it in items:
        sig = subst_types(it["sig"].rstrip(";").strip(), subst)
        lines.append(f"    {sig} {{ todo() }}")
    lines.append("}")
    if tcfg.get("extra"):
        lines.append(tcfg["extra"])
    return "\n".join(lines)


def check(src, flags=()):
    with tempfile.TemporaryDirectory(prefix="kara-sig-") as d:
        p = Path(d) / "main.kara"
        p.write_text(src)
        r = subprocess.run([KARAC, "check", "--output=json", *flags, str(p)], capture_output=True, text=True, cwd=d)
    try:
        return json.loads(r.stdout).get("diagnostics", [])
    except json.JSONDecodeError:
        return [{"severity": "error", "code": "-", "line": 0, "message": "no JSON: " + (r.stdout + r.stderr)[-300:]}]


def cell_id(item, owner):
    sig = item["sig"]
    m = re.search(r"fn\s+([\w.]+)", sig)
    return f"{item['page']}:{owner or '-'}.{m.group(1) if m else '?'}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--filter", default="")
    ap.add_argument("--map", action="store_true")
    ap.add_argument("-v", action="store_true")
    args = ap.parse_args()
    cfg = load_config()
    TRAIT_CFG.update(cfg.get("trait", {}))
    cell_cfg = {c["id"]: c for c in cfg.get("cell", [])}
    items = extract()
    rows = []  # (item, owner, status, note)
    by_page = {}
    seen = {}
    traits = {}
    for item in items:
        owner, as_kind, imports, note = owner_of(item, cfg)
        cid = cell_id(item, owner)
        seen[cid] = seen.get(cid, 0) + 1
        if seen[cid] > 1:
            cid += f"#{seen[cid]}"
        item["id"] = cid
        cc = {**section_settings(item, cfg), **cell_cfg.get(cid, {})}
        if "skip" in cc:
            rows.append((item, owner, "non-cell", cc["skip"]))
            continue
        if as_kind in ("skip", "unowned"):
            rows.append((item, owner, "non-cell" if as_kind == "skip" else "unowned", note))
            continue
        if args.filter not in cid:
            continue
        if as_kind == "trait":
            traits.setdefault((item["page"], item["block"], item["block_line"], tuple(imports)), []).append(item)
            rows.append((item, owner, "cell", "trait"))
            continue
        try:
            sig = Sig(item["sig"])
        except ValueError as e:
            rows.append((item, owner, "unparsed", str(e)))
            continue
        by_page.setdefault(item["page"], []).append((item, sig, owner, as_kind, imports, cc))
        rows.append((item, owner, "cell", note))
    if args.map:
        write_map(rows)
        return
    passed = failed = known = 0
    value_gaps = []
    tseen = {}
    for (page, trait_line, bline, imports), its in sorted(traits.items(), key=lambda kv: (kv[0][0], kv[0][2])):
        trait = re.match(r"(?:pub )?trait\s+(\w+)", trait_line).group(1)
        imports = sorted(set(imports) | set(cfg.get("imports", {}).get(page, [])))
        cid = f"{page}:{trait} (trait)"
        tseen[cid] = tseen.get(cid, 0) + 1
        if tseen[cid] > 1:
            cid += f"#{tseen[cid]}"
        if args.filter not in cid:
            continue
        pr = Probe(cid, "trait", trait_probe(0, trait_line, its, ASSOC.get((page, bline), [])), False,
                   "the doc's methods do not implement the trait")
        errs, stray = run_probes(imports, [], [pr], args.v and f"{page}.{trait}")
        ds = errs.get(id(pr), []) + stray
        broken = cell_cfg.get(cid, {}).get("broken")
        p, f, k = verdict(cid, broken, [f"{d.get('code')} line {d.get('line')}: {d.get('message', '')[:300]}" for d in ds], args.v)
        passed, failed, known = passed + p, failed + f, known + k
    for page, cells in sorted(by_page.items()):
        imports = sorted({i for c in cells for i in c[4]} | set(cfg.get("imports", {}).get(page, [])))
        probes, helpers = [], []
        for idx, (item, sig, owner, as_kind, _, cc) in enumerate(cells):
            ps, hs = build_probes(item["id"], idx, sig, owner, as_kind, cc)
            probes += ps
            helpers += hs
        problems = {}
        stray = []
        type_probes = [pr for pr in probes if pr.kind != "effects"]
        eff_probes = [pr for pr in probes if pr.kind == "effects"]
        errs, st = run_probes(imports, helpers, type_probes, args.v and f"{page}.types")
        stray += st
        judge(type_probes, errs, problems, value_gaps)
        # The effect checker runs only over a program that type-checks, so
        # the effect probes go in a program of their own, and, when that one
        # has any other error, one program per cell.
        errs, st = run_probes(imports, helpers, eff_probes, args.v and f"{page}.effects")
        if st or any(not str(d.get("code", "")).startswith("E04") for ds_ in errs.values() for d in ds_):
            errs = {}
            for cid in dict.fromkeys(pr.cell for pr in eff_probes):
                mine = [pr for pr in eff_probes if pr.cell == cid]
                e2, st2 = run_probes(imports, helpers, mine, False)
                errs.update(e2)
                stray += st2
        judge(eff_probes, errs, problems, value_gaps)
        errs = {"stray": stray}
        for d in errs.get("stray", []):
            problems.setdefault(f"{page}:<program>", []).append(f"{d.get('code')} line {d.get('line')}: {d.get('message', '')[:240]}")
        for item, sig, owner, as_kind, _, cc in cells:
            p, f, k = verdict(item["id"], cc.get("broken"), problems.pop(item["id"], []), args.v)
            passed, failed, known = passed + p, failed + f, known + k
        for cid, prs in problems.items():
            p, f, k = verdict(cid, None, prs, args.v)
            passed, failed, known = passed + p, failed + f, known + k
    unowned = [r for r in rows if r[2] in ("unowned", "unparsed")]
    for item, owner, status, note in unowned:
        if args.filter in item["id"]:
            failed += 1
            print(f"FAIL {item['id']} ({item['page']}:{item['line']}): {status}" + (f": {note}" if note else "") + f"\n    {item['sig']}")
    # With no row configured for them, a missing or disagreeing value form
    # is a failure like any other.
    gap = cfg.get("value_gap_row", "")
    if value_gaps and gap:
        print(f"KNOWN value form ({gap}): {len(value_gaps)} methods are not values yet (design.md § Function values); "
              "their calls are probed instead" + (": " + ", ".join(value_gaps) if args.v else ""))
    elif value_gaps:
        failed += len(value_gaps)
        for c in value_gaps:
            print(f"FAIL {c}: not a function value (design.md § Function values)")
    disagree = cfg.get("value_disagree_row", "")
    if VALUE_DISAGREE and disagree:
        print(f"KNOWN value form ({disagree}): {len(VALUE_DISAGREE)} methods' values disagree with their calls")
        if args.v:
            for c, m in VALUE_DISAGREE:
                print(f"    {c}: {m}")
    elif VALUE_DISAGREE:
        failed += len(VALUE_DISAGREE)
        for c, m in VALUE_DISAGREE:
            print(f"FAIL {c}: its value disagrees with its call: {m}")
    print(f"sig_promises: {passed} passed, {failed} failed, {known} known-broken")
    sys.exit(1 if failed or not passed else 0)


IMPORT_HINT = re.compile(r"`import (std\.[\w.]+)\.\{([^}]*)\};`")


def merge_imports(imports):
    """`std.a.{X}` and `std.a.{Y}` as one `std.a.{X, Y}`; other paths as they are."""
    mods, other = {}, []
    for i in imports:
        m = re.fullmatch(r"(std\.[\w.]+)\.\{([^}]*)\}", i)
        if m:
            mods.setdefault(m.group(1), set()).update(x.strip() for x in m.group(2).split(",") if x.strip())
        else:
            other.append(i)
    return sorted(set(other)) + [f"{k}.{{{', '.join(sorted(v))}}}" for k, v in sorted(mods.items())]


def run_probes(imports, helpers, probes, dump):
    """Check one program holding `probes`: ({id(probe): [diagnostic]}, [stray errors]).

    A library item the docs use without naming its module is imported as
    karac's own diagnostic says (E0520), and the program checked again:
    the probes test signatures, not imports."""
    imports = list(imports)
    for _ in range(6):
        errs, stray, ds = run_probes_once(imports, helpers, probes, dump)
        if any("truncated" in d for d in ds) and len(probes) > 1:
            # karac reports at most 20 errors a file (design.md §17 rule
            # 3), so a probe past the cap would read as a pass: halve.
            half = len(probes) // 2
            e1, s1 = run_probes(imports, helpers, probes[:half], False)
            e2, s2 = run_probes(imports, helpers, probes[half:], False)
            e1.update(e2)
            return e1, s1 + s2
        more = []
        for d in ds:
            for m in IMPORT_HINT.finditer(d.get("message", "")):
                more.append(f"{m.group(1)}.{{{m.group(2)}}}")
        merged = merge_imports(imports + more)
        if set(merged) == set(merge_imports(imports)):
            return errs, stray
        imports = merged
    return errs, stray


def run_probes_once(imports, helpers, probes, dump):
    header = "\n".join(f"import {i};" for i in imports)
    parts = [header] if header else []
    parts += helpers
    spans = []
    line = sum(p.count("\n") + 1 for p in parts) + 1
    for pr in probes:
        spans.append((line, line + pr.src.count("\n"), pr))
        parts.append(pr.src)
        line += pr.src.count("\n") + 1
    parts.append("fn main() {}")
    src = "\n".join(parts) + "\n"
    if dump:
        (Path(tempfile.gettempdir()) / f"sig_{dump}.kara").write_text(src)
    errs, stray = {}, []
    ds = check(src)
    for d in ds:
        if d.get("severity") != "error":
            continue
        for a, b, pr in spans:
            if a <= (d.get("line") or 0) <= b:
                errs.setdefault(id(pr), []).append(d)
                break
        else:
            stray.append(d)
    return errs, stray, ds


def judge(probes, errs, problems, value_gaps):
    call_ok = {pr.cell for pr in probes if pr.kind == "type" and not errs.get(id(pr))}
    for pr in probes:
        got = errs.get(id(pr), [])
        if pr.kind == "value" and got and all(VALUE_GAP.search(d.get("message", "")) for d in got):
            value_gaps.append(pr.cell)
            continue
        if pr.kind == "value" and got and pr.cell in call_ok:
            # The call with the doc's types and modes is accepted, and only
            # the method's value form disagrees: karac's value of a natively
            # implemented method is not yet the call's type.
            VALUE_DISAGREE.append((pr.cell, got[0].get("message", "")[:200]))
            continue
        if pr.expect_error and not got:
            problems.setdefault(pr.cell, []).append(pr.what)
        elif not pr.expect_error and got:
            what = pr.what
            if pr.kind == "effects" and not str(got[0].get("code", "")).startswith("E04"):
                what = "the effect probe does not type-check"
            problems.setdefault(pr.cell, []).append(f"{what}: {got[0].get('code')} {got[0].get('message', '')[:240]}")


def verdict(cid, broken, problems, verbose):
    if broken and problems:
        print(f"KNOWN {cid} ({broken}): {problems[0]}")
        return 0, 0, 1
    if broken:
        problems = [f"holds now: delete `broken = \"{broken}\"` and close the row"]
    if problems:
        print(f"FAIL {cid}")
        for pr in problems:
            print("    " + pr)
        return 0, 1, 0
    if verbose:
        print(f"ok   {cid}")
    return 1, 0, 0


def write_map(rows):
    out = ["# Signature promises: the sentence map", "",
           "Generated by `python3 conformance/sig_promises.py --map`. Every `fn` signature",
           "docs/library/*.md and docs/design.md state, with its cell or why it has none.",
           "A cell is probed by conformance/sig_promises.py; its owner comes from the",
           "section, or from conformance/sig_promises/owners.toml.", ""]
    page = None
    for item, owner, status, note in sorted(rows, key=lambda r: (r[0]["page"], r[0]["line"])):
        if item["page"] != page:
            page = item["page"]
            out += ["", f"## {page}", "", "| Line | Signature | Owner | Cell |", "|---|---|---|---|"]
        sig = item["sig"].replace("|", "\\|")
        cell = "cell" if status == "cell" else f"{status}: {note}"
        if status == "cell" and note:
            cell = f"cell ({note})"
        out.append(f"| {item['line']} | `{sig}` | {owner or ''} | {cell} |")
    (HERE / "SENTENCE_MAP.md").write_text("\n".join(out) + "\n")


if __name__ == "__main__":
    main()
