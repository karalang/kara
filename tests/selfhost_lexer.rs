//! Differential oracle for the self-hosted Kāra lexer (phase-12 self-hosting).
//!
//! Lexes a shared corpus with BOTH the Rust `karac::tokenize` (the bootstrap
//! seed + spec) and the Kāra lexer in `selfhost/src/main.kara` (built via
//! `karac build` — AOT, because the interpreter can't run self-mutating
//! methods, self-hosting blocker #2), and asserts the two token streams render
//! identically. This is the bootstrap oracle: as the port grows, any
//! divergence from the Rust lexer fails here.
//!
//! Covers the port's slice-A+B+C+D token set: all delimiters, punctuation,
//! single- and multi-char operators (maximal-munch forms like `<<=` / `..=` /
//! `?.`), the full keyword table, identifiers, numbers (decimal, hex/bin/octal,
//! float, `_` separators, int/float suffixes), whitespace, line and (nesting)
//! block comments (skipped), `///` / `//!` doc-comment tokens, string /
//! multi-string / char / byte literals (with `\n \t \r \\ \" \'` escapes,
//! rendered through a shared `escape_for_render`), f-string interpolation
//! (`f"…{e}…"` → text/expr parts with absolute expr positions) and c-strings
//! (`c"…"` → byte sequence + source length, incl. `\xHH`), and EOF. The corpus
//! now also covers `\u{…}` / `\0` escapes (L1/L5), raw identifiers, non-ASCII
//! recovery, the reserved-word / reserved-prefix error forms, and — since L3 —
//! genuine multi-line inputs (real newlines, so `line`/`column` advance is
//! exercised, not pinned at line one). Both lexers emit a trailing EOF, so the
//! full streams (including EOF) are compared.
//!
//! The corpus is lexed back-to-back with NO printed separator between inputs:
//! a bare string-literal `println` was observed to interleave out of order
//! with the lexer's (computed-String) token output, so the oracle stays on the
//! single computed-output path and concatenates every input's token stream in
//! corpus order. Each input's EOF carries its own byte-offset, so the streams
//! stay self-aligning across the join.
//!
//! The Kāra lexer is built with auto-parallelization ON (the default). It used
//! to require `KARAC_AUTO_PAR=0` to dodge self-hosting blocker #8 (the analyzer
//! parallelized the sequentially-dependent scan loops and raced); #8 is fixed
//! (the auto-par dependency analyzer now tracks `self` reads/writes), so the
//! oracle exercises the real default build path.
//!
//! Gated on `--features llvm` and soft-skips when the runtime archive isn't
//! present (the same vacuous-pass contract as the codegen E2E suite). A
//! genuine COMPILE failure of the lexer panics — that's a port regression to
//! catch, not an environment gap.

#![cfg(feature = "llvm")]

use karac::token::{FloatSuffix, IntSuffix, InterpolationPart, SpannedToken, Token};
use std::path::PathBuf;

/// Inputs exercising the slice-A token set. Plain ASCII, no quotes /
/// backslashes / newlines (so they embed verbatim as Kāra string literals),
/// and deliberately free of comments, string/char prefixes, and non-decimal
/// numbers (those produce tokens later slices model). Operator lines space the
/// forms apart so each is its own maximal-munch token.
const CORPUS: &[&str] = &[
    // Original skeleton inputs (regression).
    "(ab, 12)",
    "foo(1, 2, 3)",
    "  spaced   out  ",
    "(())",
    "a1b2 999 snake_case_id",
    "",
    "x",
    "1000000",
    ",,,",
    "trailing   ",
    // Realistic code shapes.
    "fn add(a: i64, b: i64) -> i64 { a + b }",
    "let mut x = 1 + 2 * 3 - 4 / 5 % 6",
    "if a == b and c != d or not e { return x }",
    "for item in items { yield item }",
    "match v { _ => x }",
    "struct Foo { bar: Baz }",
    "pub fn f() where T: Bound",
    "arr[idx] = val",
    "data |> transform |> collect",
    "obj?.field ?? fallback",
    "Self::method path::sep",
    "true false self Self",
    // Operator munch coverage.
    "x <= y >= z < w > v",
    "a && b || !c",
    "p & q | r ^ s << t >> u ~ n",
    "x += 1 ; y -= 2 ; z *= 3 ; w /= 4 ; v %= 5",
    "a &= b ; c |= d ; e ^= f ; g <<= h ; i >>= j",
    "lo 0 .. 10 ..= 20 ... 30",
    "p -> q => r # s @ t",
    // Keyword coverage (every keyword the lexer table emits).
    "fn struct union enum trait marker impl mod use import const type distinct",
    "pub private if else match while for in loop return break continue",
    "defer errdefer try asm global_asm let mut and or not",
    "own ref weak lock move effect resource verb reads writes sends receives",
    "allocates panics blocks suspends with transparent stable seq par yield",
    "as where dyn requires ensures invariant unsafe extern shared layout group",
    "true false alias independent self Self",
    // Slice B: comments. Line/block comments skip (no token); `///` / `//!`
    // tokenize as DocComment / ModuleDocComment (body = rest of line, one
    // optional leading space stripped). Multi-line forms live in the L3 block below.
    "a // line comment here",
    "1 + 2 // trailing comment",
    "/// doc comment text",
    "///x",
    "//! module doc comment",
    "x /* block */ y",
    "a /* /* nested */ */ b",
    "let x = 1 /* inline */ + 2",
    "fn f() { /* body */ }",
    "p / q /= r",
    // Slice L3: multi-line span coverage. REAL newlines (escaped to Kāra `\n`
    // when embedded, decoded back to a newline byte before lexing) — exercises
    // line/column advance across `\n`: ordinary tokens on later lines, leading
    // newline, blank lines, indentation (column reset, not byte-offset), CRLF,
    // line + block comments spanning a newline, and a triple-quoted string
    // whose token `line` is its END line. The oracle compares
    // `offset length line column` per token, so any port-vs-seed divergence in
    // newline bookkeeping (line++ / column=0 / start_column) fails here.
    "a\nb",
    "\nx",
    "a\n\n  b",
    "let x = 1\nlet y = 2",
    "foo\n    bar\n        baz",
    "1 +\n2 *\n3",
    "a // trailing\nb",
    "/// doc\nx",
    "x /* multi\nline */ y",
    "/* a\n   b\n   c */ z",
    "x\r\ny",
    "\"\"\"raw\nmulti\nline\"\"\" tail",
    // Slice C: number forms — radix prefixes, floats, `_` separators, suffixes.
    "0xff 0x10 0xFF 0xdead",
    "0b1010 0b0 0b1111_0000",
    "0o777 0o17 0o0",
    "3.14 0.5 100.0 0.0",
    "1.5e3 2e10 1.0e-5 1.25e2",
    "1_000_000 0xff_ff 1_2_3",
    "5i32 10u8 100i64 255u8 7u32 9i8",
    "1.5f64 2.0f32 3.14f64",
    "let n = 42 + 0xa * 2",
    "0 1 12 999 1000000",
    "5f64",
    // L4: suffix-KIND capture. The lexer now stores the suffix on the token (not
    // just consuming its span), so the oracle renders it (` i32` / ` f64` …) and
    // diffs it. Covers the suffixes the lines above miss (i16/i128/u16/u128),
    // radix literals with a suffix, an exponent + suffix, and an unsuffixed
    // sanity case (must render bare `INT`/`FLOAT`, no trailing token).
    "1i16 2i128 3u16 4u128",
    // B-2026-08-19-29 — `usize` joins the suffix set. Without an entry here the
    // oracle passes vacuously on it: both lexers agree because neither is ever
    // handed one. The bare `usize` identifier is included deliberately, since
    // the port's scanner must consume the suffix ONLY when it trails a number.
    // The large literal is u64::MAX, which is also the first `IntegerOutOfRange`
    // case — see the band below.
    "7usize 18446744073709551615usize usize",
    // B-2026-09-19-26 — the out-of-range magnitude band. A literal past
    // i64::MAX is not an error: the seed hands it to the PARSER as
    // `IntegerOutOfRange`, because only the parser knows whether a leading `-`
    // makes `9223372036854775808` the legal spelling of i64::MIN. The port
    // parsed straight into i64 and called it `Error("Invalid integer literal")`,
    // and with both sides rendering a bare `ERROR` the entry above passed for
    // four weeks while the two lexers produced different TOKENS.
    //
    // Decimal, at the bottom of the band and at the top.
    "9223372036854775808",
    "18446744073709551615",
    // Every radix reaches it, and the magnitude renders in DECIMAL whatever the
    // spelling — which is the whole reason the port has to convert rather than
    // carry the source digits.
    "0xFFFFFFFFFFFFFFFF",
    "0o1777777777777777777777",
    "0b1000000000000000000000000000000000000000000000000000000000000000",
    // Past u64::MAX the band closes again unless an explicit 128-bit suffix
    // opens it, so these two differ only in the suffix.
    "99999999999999999999999999999999999999999",
    "340282366920938463463374607431768211455u128",
    // B-2026-09-19-28 — the band between those two: past u64::MAX but inside
    // i128::MAX under a 128-bit suffix, the seed lexes a plain `Integer`. The
    // port returned the invalid-literal error there until `Token.Integer`
    // carried an i128. Both edges, both suffixes, and a hex spelling; the last
    // entry is one past i128::MAX, where the band hands off to INTRANGE.
    "18446744073709551616i128",
    "100000000000000000000u128",
    "170141183460469231731687303715884105727i128",
    "0xFFFFFFFFFFFFFFFFFFFFu128",
    "170141183460469231731687303715884105728i128",
    "0xffu8 0b1010i32 0o17u64 0xdeadi128",
    "1_000i64 1.5e3f64 2e10f32",
    // f16 / bf16 float suffixes (un-reserved in 09a2fc88 / B-2026-07-14-2); `bf16`
    // must not be mis-munched as `f16`, and a `1.5e2f16` exponent+suffix stays one
    // FLOAT — mirrors the seed's `try_float_suffix` candidate table.
    "1.5f16 2.0bf16 3.14f16 1.5e2f16",
    "7 3.14",
    // Slice D: string / multi-string / char / byte literals (+ simple escapes).
    // Raw Rust strings so the entry IS the verbatim lexer input (incl. `"`/`\`).
    r#""hello""#,
    r#""a b c" 42"#,
    r#"x = "val" + "ue""#,
    r#""with \"quote\" in it""#,
    r#""tab\there" "ret\rurn""#,
    r#""line\nbreak""#,
    r#""back\\slash""#,
    r#""""#,
    // `"""` blocks: Swift rules — dedent by the closing line, escapes, the
    // newline before the closing quotes dropped, and the two layout errors.
    "\"\"\"\n  triple quoted\n  \"\"\"",
    "\"\"\"\n    has \"\" inner quotes\n      and \\t an escape\n\n    \"\"\" + x",
    "\"\"\"same line\"\"\" y",
    "\"\"\"\n    a\n  b\n    \"\"\" z",
    "f\"\"\"\n  v={v} {{lit}}\n  \"\"\"",
    // A CRLF file: the `\r` belongs to the line break, on the opening line,
    // in the body (a blank line too) and before the closing line.
    "\"\"\"\r\n    crlf\r\n\r\n      two\r\n    \"\"\" + x",
    "f\"\"\"\r\n  v={v}\r\n  w\r\n  \"\"\"",
    "\"\"\"\r\n\"\"\" \"\"\"\n  lone \r cr\n  \"\"\"",
    // Raw strings and f-string brace rules.
    r###"r"a\nb" r#"say "hi""# r##"x"#y"##"###,
    "r\"open",
    r#"f"{{a}} {b} }}""#,
    r#"f"a } b""#,
    r#"f"a \{ b""#,
    r#""plain \{""#,
    r#"'a' 'Z' '1' ' '"#,
    // Empty char vs empty text: pin error token message and span, including
    // recovery into the following call. Keep raw apostrophe and labels.
    r#"''"#,
    r#"''.join(s)"#,
    r#"''' 'a' 'outer: loop { break 'outer; }"#,
    // Labels: `'name` not closed by a quote is a LABEL token.
    r#"'outer: loop { break 'outer; } 'a: while x { continue 'a; } 'a' 'x1"#,
    r#"'\n' '\t' '\r' '\\' '\''"#,
    r#"b'A' b'z' b'0' b'~'"#,
    r#"b'\n' b'\t' b'\\' b'\'' b'"'"#,
    r#"let s = "name: " + x"#,
    // Slice D-cont: f-string interpolation + c-strings.
    r#"f"hello {name}!""#,
    r#"f"{a + b} and {c}""#,
    r#"f"no holes""#,
    r#"f"""#,
    r#"f"nested {outer{inner}} done""#,
    r#"f"tab\there {x} end""#,
    r#"f"x={x[0]} y={obj.field}""#,
    r#"c"hello""#,
    r#"c"a\tb\n""#,
    r#"c"\x41\x42\x7e""#,
    r#"c"with \"quote\"""#,
    r#"let p = f"{a}" + c"x""#,
    // Slice L1: `\u{…}` Unicode escapes + `\0` NUL escape across string / char /
    // c-string / f-string, plus `\u` rejection in byte literals. The `\u{…}`
    // SOURCE is all-ASCII, so spans are unaffected; the decoded char only changes
    // the payload, which both lexers render identically via `escape_for_render`.
    r#"'\u{41}' '\u{7e}' '\u{e9}'"#,
    r#"'\u{1F600}' '\u{2764}'"#,
    r#""\u{41}\u{42}\u{43}""#,
    r#""caf\u{e9} \u{1F44d}""#,
    r#"f"x \u{e9} {a} \u{1F600} end""#,
    r#"c"\u{41}\u{e9}\u{1F600}""#,
    // `\0`-in-payload entries (`'\0'`, `"a\0b"`, `f"pre \0 post"`). Previously
    // DEFERRED because `println` truncated strings at an interior NUL (it lowered
    // to `printf("%.*s")`, which stops at the first NUL even with a precision) —
    // RE-ENABLED now that the print path uses NUL-safe `fwrite` and string
    // literals/f-string text are stored as byte-array globals that preserve
    // interior NULs (L5, phase-12). The c-string `\u{0}` interior-NUL *rejection*
    // below is a separate path (an Error token, no NUL in the output).
    r#"'\0'"#,
    r#""a\0b""#,
    r#"f"pre \0 post""#,
    // Error parity: offset/length AND the message text must match (since
    // B-2026-09-19-6 the render carries the message).
    r#"'\u{D800}'"#,
    r#"'\u{110000}'"#,
    r#""\u{D800}""#,
    r#"b'\u{41}'"#,
    r#"c"\u{0}""#,
    // Slice E: raw idents, reserved string prefixes / `#`-guarded strings,
    // reserved future keywords, the `expr_<year>` fragment-specifier namespace,
    // and single-codepoint non-ASCII recovery. These assert span parity
    // (offset/length/line/column) and, since B-2026-09-19-6, message parity —
    // several of these messages quote the offending prefix, hash run or
    // codepoint, which is where the port diverged.
    // The release-name wording in these messages ("not available in 0.8",
    // "identifiers must be ASCII in 0.8") is mirrored in selfhost/src/lexer.kara
    // and reached by the `#`-guarded and non-ASCII inputs below (7894256e5).
    // Raw identifiers `r#NAME` — payload is bare NAME, span covers `r#NAME`.
    "r#match r#type r#fn",
    "r#x + r#y",
    "let r#struct = 1",
    // Structural markers are not reservable → Error.
    "r#self r#mut r#ref",
    // Single-letter string prefixes other than `f`/`c`/`b`/`r` are free: an
    // identifier followed by a string.
    "x\"abc\"",
    "_\"y\"",
    "r\"raw\"",
    "z\"esc \\\" end\"",
    // An identifier abutting a string mid-expression.
    "a + g\"\" + c",
    // Byte strings — both lexers must agree on the resolved bytes, the escape
    // table, and the two refusals. `\u{…}` and a raw non-ASCII byte are
    // ERRORs whose SPAN must match, which is the part a naive port gets wrong.
    r#"b"abc""#,
    r#"b"\x08\x00""#,
    r#"b"hello world\n\0""#,
    r#"b"\n\t\r\0\\\'\"""#,
    r#"b"""#,
    r#"a + b"hi" + c"#,
    r#"b"\u{FF}""#,
    r#"b"é""#,
    // The byte-CHAR sibling of the same refusal — its non-ASCII arm had the
    // identical non-advancing recovery bug, uncovered until this case existed
    // (B-2026-08-21-17).
    r#"b'é'"#,
    r#"b"unterminated"#,
    // Reserved `#`-guarded strings (Rust-style raw strings); `#[attr]` stays Pound.
    "#\"raw\"#",
    "##\"x\"##",
    "#\"unterminated",
    "#[derive]",
    "a #\"s\"# b",
    // Reserved future keywords (numeric types + reserved-for-future words).
    "f16 bf16",
    "gen async await comptime pure box",
    "become do final override priv typeof virtual",
    // `expr_<year>` names are ordinary identifiers (no longer reserved).
    "expr_2026 expr_2050 expr_2099 expr_2020",
    "expr_2019 expr_2100 expr_abcd expr_99 express",
    "let expr_2030 = 1",
    // Single-codepoint non-ASCII recovery (each codepoint isolated by ASCII).
    "€",
    "π",
    "x € y",
    "1 + π",
    "λ + 1",
    // Slice L2 + #29: multi-byte (non-ASCII) char / c-string literal BODIES, and
    // multi-codepoint non-ASCII *identifier* recovery. The char / c-string body
    // lexers now read a full UTF-8 codepoint via `consume_codepoint` (so `'λ'`
    // carries the scalar, not a mis-split byte, and a c-string body encodes the
    // codepoint's UTF-8 bytes); `non_ascii_at_lead` / `identifier` fold a RUN of
    // Unicode letter/digit continuation codepoints into ONE Error token (gated on
    // #13's `char.is_alphabetic` / `is_numeric` classifier). The folded-identifier
    // cases assert span parity, and the message names the first non-ASCII codepoint
    // of the run, so they also pin which codepoint each lexer blamed.
    // 2-/3-/4-byte char-literal bodies.
    r#"'λ' '€' '🦀'"#,
    r#"'é' 'Ω' '中'"#,
    // Multi-byte c-string bodies (encode to their UTF-8 bytes; mixed with ASCII
    // and escapes to check byte ordering + source_len).
    r#"c"héllo""#,
    r#"c"αβ""#,
    r#"c"a λ\tb""#,
    // Multi-codepoint non-ASCII identifier recovery → ONE Error (folded run).
    "αβγ",
    "λλλ",
    // ASCII lead + non-ASCII tail folds into the one identifier-Error token.
    "xβ",
    "café",
    "αx1",
    // A non-letter non-ASCII codepoint does NOT fold: `·` (U+00B7) is its own
    // single-codepoint Error and the following ASCII number lexes separately
    // (two tokens, not one).
    "·5",
    // A letter-led non-ASCII run DOES fold a trailing ASCII digit (one Error).
    "α5",
    // #30: non-ASCII `column` in regular / multi-line / f-string BODIES. The body
    // scanners advance `column` per codepoint (not per byte) for non-ASCII, so a
    // token AFTER a non-ASCII codepoint on the same line gets the right start
    // column. Each literal's OWN span is byte-based (so unchanged); the divergence
    // shows on the FOLLOWING token (and on an f-string Expr's `column`), hence the
    // trailing token in each case. Regular string body + trailing token.
    r#""héllo" tail"#,
    r#""a λ b" z"#,
    // Multi-line string body (single physical line here — the column reset on a
    // real `\n` is already covered by L3; this isolates the non-ASCII advance).
    "\"\"\"αβ\"\"\" z",
    // f-string text run BEFORE a hole — the hole's `column` reflects the preceding
    // non-ASCII text, so the FSTR Expr render catches it directly.
    r#"f"é{x}" z"#,
    // Non-ASCII INSIDE the `{…}` expr scan — caught by the token after the f-string.
    r#"f"{αβ} y" z"#,
    // #31: string-aware f-string interpolation brace matching + chained tuple
    // index. Two seed-vs-port drifts (commits 3311df6d / 99131a7b) that no prior
    // corpus input exercised. The interpolation brace matcher is now string-aware
    // — a `{` / `}` inside a string or char literal nested in the hole must NOT
    // change the brace depth, so the captured Expr `raw` is the full verbatim
    // slice (incl. the nested literal), not truncated at the inner brace.
    // `}` inside a nested string inside the hole closes nothing.
    r#"f"{ "a}b" }""#,
    // The open-brace twin: `{` inside a nested string must not inflate depth.
    r#"f"{ "x{y" }""#,
    // Same for a char literal: `'}'` is a brace-bearing char, not a hole close.
    r#"f"{ '}' }""#,
    // The headline case from the seed commit message: a `}` inside `"a}b"` that
    // is itself inside a bracket index inside the hole.
    r#"f"{ m["a}b"] }""#,
    // An escaped quote in *expression* position is invalid input (interpolation
    // expressions use plain quotes). The seed emits a clear lex Error here; the
    // port must too, consuming the byte-identical extent (so this asserts span
    // parity from `f` up to the backslash, and the message text with it).
    r#"f"{ id(\"hi\") }""#,
    // Chained tuple index `t.1.1` / `t.1.0`: a number whose preceding char is `.`
    // is a tuple index, never a float — the lexer must emit `t . 1 . 1`, not
    // `t . 1.1`(float). A genuine float (`x = 1.5`) on the same lines stays a
    // float, proving the guard is `.`-preceded-only.
    "t.1.1",
    "t.1.0",
    "tup.0.1.2 x = 1.5",
    // B-2026-09-19-1 — a trailing backslash at EOF. The seed lexer PANICKED on
    // the f-string form (`advance()` one past the end of `source`) while the
    // port fell through to its `Unknown escape sequence` arm, so the two
    // disagreed and the oracle could not see it: there was no corpus input that
    // ends inside an escape. Both now report the unterminated string.
    //
    // The plain-string twin is included as the control that never diverged —
    // `string()` has carried this guard on both sides all along, which is what
    // made the f-string omission easy to miss.
    r#"f"bd\"#,
    r#"f"bd\\\"#,
    r#""a\"#,
    // B-2026-09-19-6 — diagnostic-TEXT coverage. Until this slice the corpus
    // reached 13 of the lexer's error messages and the oracle compared none of
    // them; `render` now carries the message, so these inputs pin the text of
    // the paths nothing else exercises. Each line names the message it is here
    // for, because an input whose error text is not obvious from reading it is
    // how a path ends up covered on paper and unpinned in fact.
    //
    // `Unknown escape sequence…` — one per body lexer, each with its own
    // wording, and each quoting the offending codepoint (so a port that emits
    // the bare sentence no longer agrees).
    // B-2026-10-18-8 — `\xHH` in text literals: ASCII, a UTF-8 sequence
    // spelled byte by byte, and each way the bytes fail to be UTF-8 (a lone
    // high byte, a short sequence, overlong, surrogate, past U+10FFFF), plus a
    // bad digit inside a sequence.
    r#""A\x42C""#,
    r#"f"\x41{x}\x7A""#,
    r#"'\x41'"#,
    r#""caf\xC3\xA9""#,
    r#"'\xE2\x82\xAC'"#,
    r#""\xFF""#,
    r#""\xC3x""#,
    r#""\xE0\x80\x80""#,
    r#""\xED\xA0\x80""#,
    r#""\xF4\x90\x80\x80""#,
    r#""\xC3\xZ1""#,
    r#""\x4""#,
    r#""\q""#,
    r#"'\q'"#,
    r#"b'\q'"#,
    r#"b"\q""#,
    r#"c"\q""#,
    r#"f"\q""#,
    // A NON-ASCII escape body. The seed reads the whole codepoint before it
    // errors, so both the span and the quoted character depend on it; three of
    // the port's body lexers consumed only the lead byte, which no ASCII case
    // can tell apart.
    r#"'\é'"#,
    r#"b'\é'"#,
    r#"b"\é""#,
    r#""\é""#,
    r#"c"\é""#,
    // `\u{…}` syntax failures: no brace, no closing brace, un-parseable hex.
    // The last two quote the escape body, which the port discarded entirely.
    r#""\uZ""#,
    r#""\u{41"#,
    r#""\u{ZZ}""#,
    // `\xHH`: "ran out of input" and "that byte is not a hex digit" are
    // different sentences in the seed, and the second quotes the byte.
    r#"b"\xZZ""#,
    r#"c"\xZ""#,
    r#"b"\x4"#,
    // The C-string interior-NUL refusals — one message per escape spelling,
    // each carrying the `error[E_INTERIOR_NUL_IN_C_STRING]` code.
    r#"c"a\0b""#,
    r#"c"a\x00b""#,
    // Radix literals with no digits: the seed names the radix.
    "0x 0b 0o",
    // Byte-literal arity: empty body and a two-byte body are distinct messages.
    r#"b'' b'AB'"#,
    // A raw newline inside a byte string.
    "b\"a\nb\"",
    // Unterminated bodies, one per literal form.
    r#""open"#,
    r#""""open"#,
    r#"c"open"#,
    r#"f"open"#,
    r#"'a"#,
    // A `#` cluster with no string after it takes the other branch of the
    // reserved-`#` diagnostic, which quotes the run.
    "## x",
    // An exponent with no digits.
    "1e",
];

/// Render one Rust `SpannedToken` in the Kāra lexer's canonical one-line
/// format: `offset length line column KIND payload` (see `render` in
/// `selfhost/src/main.kara`). The KIND/lexeme strings here must match the
/// Kāra `render` arms byte-for-byte — that equality is the whole oracle.
fn render_rust(t: &SpannedToken) -> String {
    let s = &t.span;
    let body = match &t.token {
        // Keywords → `KW <lexeme>`.
        Token::Fn => "KW fn",
        Token::Struct => "KW struct",
        Token::Enum => "KW enum",
        Token::Trait => "KW trait",
        Token::Impl => "KW impl",
        Token::Import => "KW import",
        Token::Const => "KW const",
        Token::Type => "KW type",
        Token::Pub => "KW pub",
        Token::Private => "KW private",
        Token::If => "KW if",
        Token::Else => "KW else",
        Token::Match => "KW match",
        Token::While => "KW while",
        Token::For => "KW for",
        Token::In => "KW in",
        Token::Loop => "KW loop",
        Token::Return => "KW return",
        Token::Break => "KW break",
        Token::Continue => "KW continue",
        Token::Defer => "KW defer",
        Token::ErrDefer => "KW errdefer",
        Token::Try => "KW try",
        Token::Asm => "KW asm",
        Token::GlobalAsm => "KW global_asm",
        Token::Let => "KW let",
        Token::Mut => "KW mut",
        Token::And => "KW and",
        Token::Or => "KW or",
        Token::Not => "KW not",
        Token::Ref => "KW ref",
        Token::Move => "KW move",
        Token::Yield => "KW yield",
        Token::As => "KW as",
        Token::Dyn => "KW dyn",
        Token::Requires => "KW requires",
        Token::Ensures => "KW ensures",
        Token::Invariant => "KW invariant",
        Token::Unsafe => "KW unsafe",
        Token::Extern => "KW extern",
        Token::Comptime => "KW comptime",
        Token::True => "KW true",
        Token::False => "KW false",
        Token::SelfValue => "KW self",
        Token::SelfType => "KW Self",
        Token::Underscore => "OP _",
        // Delimiters / punctuation / operators → `OP <lexeme>`.
        Token::LeftParen => "OP (",
        Token::RightParen => "OP )",
        Token::LeftBrace => "OP {",
        Token::RightBrace => "OP }",
        Token::LeftBracket => "OP [",
        Token::RightBracket => "OP ]",
        Token::Colon => "OP :",
        Token::ColonColon => "OP ::",
        Token::Comma => "OP ,",
        Token::Semicolon => "OP ;",
        Token::Dot => "OP .",
        Token::DotDot => "OP ..",
        Token::DotDotEq => "OP ..=",
        Token::DotDotDot => "OP ...",
        Token::QuestionDot => "OP ?.",
        Token::QuestionQuestion => "OP ??",
        Token::Arrow => "OP ->",
        Token::FatArrow => "OP =>",
        Token::Question => "OP ?",
        Token::Pound => "OP #",
        Token::At => "OP @",
        Token::Plus => "OP +",
        Token::Minus => "OP -",
        Token::Star => "OP *",
        Token::Slash => "OP /",
        Token::Percent => "OP %",
        Token::EqualEqual => "OP ==",
        Token::BangEqual => "OP !=",
        Token::LessThan => "OP <",
        Token::LessThanOrEqual => "OP <=",
        Token::GreaterThan => "OP >",
        Token::GreaterThanOrEqual => "OP >=",
        Token::AmpAmp => "OP &&",
        Token::PipePipe => "OP ||",
        Token::Bang => "OP !",
        Token::Amp => "OP &",
        Token::Pipe => "OP |",
        Token::PipeArrow => "OP |>",
        Token::Caret => "OP ^",
        Token::Tilde => "OP ~",
        Token::LessLess => "OP <<",
        Token::GreaterGreater => "OP >>",
        Token::Equal => "OP =",
        Token::PlusEqual => "OP +=",
        Token::MinusEqual => "OP -=",
        Token::StarEqual => "OP *=",
        Token::SlashEqual => "OP /=",
        Token::PercentEqual => "OP %=",
        Token::AmpEqual => "OP &=",
        Token::PipeEqual => "OP |=",
        Token::CaretEqual => "OP ^=",
        Token::LessLessEqual => "OP <<=",
        Token::GreaterGreaterEqual => "OP >>=",
        // Literals / special.
        Token::Identifier { name, .. } => return body_with(s, &format!("IDENT {name}")),
        // The type suffix (L4) renders as a trailing ` i32` / ` f64` etc., or
        // nothing when absent. The seed carries `Option<IntSuffix>`; the port
        // stores the verbatim suffix lexeme String (karac v1 forbids a
        // nested-enum payload — see `selfhost/src/main.kara`), but both render to
        // the SAME ` i32` text, so the oracle now diffs suffix capture, not just
        // the numeric value.
        Token::Integer(v, sfx) => return body_with(s, &format!("INT {v}{}", int_suffix_str(*sfx))),
        // Kāra's f64.to_string prints through `display_f64` on both
        // backends (core-types.md § Printing): 100.0→"100.0", 1.0e-5→"1e-05".
        Token::Float(v, sfx) => {
            let v = karac::format_spec::display_f64(*v);
            return body_with(s, &format!("FLOAT {v}{}", float_suffix_str(*sfx)));
        }
        // String / char values go through escape_for_render (shared with the
        // Kāra `render`) so control chars don't break the line-based compare.
        Token::StringLiteral(v) => return body_with(s, &format!("STR {}", escape_for_render(v))),
        Token::InterpolatedStringLiteral(parts) => {
            let mut b = "FSTR".to_string();
            for p in parts {
                match p {
                    InterpolationPart::Text(t) => {
                        b.push_str(" T:");
                        b.push_str(&escape_for_render(t));
                    }
                    InterpolationPart::Expr {
                        raw,
                        offset,
                        line,
                        column,
                    } => {
                        b.push_str(&format!(
                            " E:{offset}:{line}:{column}:{}",
                            escape_for_render(raw)
                        ));
                    }
                }
            }
            return body_with(s, &b);
        }
        Token::CStringLiteral { bytes, source_len } => {
            let mut b = format!("CSTR {source_len}");
            for byte in bytes {
                b.push_str(&format!(" {byte}"));
            }
            return body_with(s, &b);
        }
        Token::CharLiteral(c) => {
            return body_with(s, &format!("CHAR {}", escape_for_render(&c.to_string())))
        }
        Token::ByteLiteral(b) => return body_with(s, &format!("BYTE {b}")),
        Token::Label(name) => return body_with(s, &format!("LABEL {name}")),
        // `b"..."` (B-2026-08-20-37). NOTE: the SELF-HOSTED Kāra lexer does
        // not lex this form yet — it still takes the reserved-string-prefix
        // path and emits `ERROR`. The two lexers therefore disagree on any
        // input containing `b"..."`, so no oracle case may use one until the
        // Kāra lexer catches up; this arm exists so the renderer is total,
        // not because the oracle exercises it.
        Token::ByteStringLiteral(bytes) => {
            let joined: Vec<String> = bytes.iter().map(|b| b.to_string()).collect();
            return body_with(s, &format!("BYTESTR {}", joined.join(",")));
        }
        Token::DocComment(t) => return body_with(s, &format!("DOC {t}")),
        Token::ModuleDocComment(t) => return body_with(s, &format!("MODDOC {t}")),
        // Error tokens (slice E: raw-ident structural markers, reserved string
        // prefixes / `#`-guarded strings, reserved future keywords, reserved
        // fragment-specifier idents, non-ASCII recovery), rendered as
        // `ERROR <message>`.
        //
        // Both sides used to render a bare `ERROR`, comparing only the KIND and
        // the SPAN. That made every diagnostic-TEXT divergence invisible, even
        // for an input the corpus exercises: measured on B-2026-09-19-6, the
        // f-string trailing-backslash input passed with `selfhost/src/lexer.kara`
        // reverted to its pre-fix state, because both lexers stopped at the same
        // cursor and both said `ERROR` while the seed reported an unterminated
        // string and the port an unknown escape. Rendering the message compares
        // the text too, so the port cannot agree by coincidence.
        //
        // `escape_for_render` because several messages quote a backslash escape
        // (`Unknown escape sequence: \q`) — the same treatment string payloads
        // get, and the port's `render` applies it identically.
        Token::Error(msg) => return body_with(s, &format!("ERROR {}", escape_for_render(msg))),
        Token::ErrorWithFix { message, .. } => {
            return body_with(s, &format!("ERROR {}", escape_for_render(message)))
        }
        // B-2026-08-06-13. The seed lexer hands an out-of-i64-range magnitude
        // to the PARSER (which folds `-9223372036854775808` to i64::MIN and
        // rejects everything else) instead of erroring in the lexer; the KĀRA
        // port does not model the variant — its `lex_all` parses straight into
        // i64 and emits `Error("Invalid integer literal")`.
        //
        // Its own kind carrying the magnitude, for the reason `RESERVED` and
        // `RAWDENIED` are their own kinds: rendering it as an `ERROR` let the
        // port agree by spelling rather than by modelling the token. That was
        // harmless only because no corpus entry reaches it (nothing there has a
        // 19+ digit unsuffixed literal) — and "harmless until someone adds an
        // input" is the shape B-2026-09-19-6 closed. A corpus entry that lands
        // here now fails, which is the true answer: the port has not caught up.
        Token::IntegerOutOfRange(m, sfx) => {
            return body_with(s, &format!("INTRANGE {m}{}", int_suffix_str(*sfx)))
        }
        // Rendered as `RESERVED <lexeme>`, its own kind — not `KW` (no v1
        // construct accepts one) and not `ERROR` (it is no longer a lexer
        // error). Carrying the lexeme means the oracle compares the SPELLING,
        // so the port cannot agree by both sides merely saying `ERROR`; the
        // corpus exercises all twelve (B-2026-09-02-29).
        Token::ReservedFuture(kw) => return body_with(s, &format!("RESERVED {kw}")),
        // Its own kind, carrying the marker, for the same reason `RESERVED`
        // does: the corpus exercises `r#self r#mut r#ref`, so rendering these
        // as `ERROR` would let the port agree without matching the seed
        // (B-2026-09-02-36).
        Token::RawIdentNotAllowed(m) => return body_with(s, &format!("RAWDENIED {m}")),
        Token::EOF => "EOF",
        // The match is now exhaustive over every Token the seed lexer emits — the
        // port models the full token set (slices A–E). A new seed variant fails
        // to compile here until rendered, which is a stronger guarantee than the
        // former runtime catch-all panic.
    };
    body_with(s, body)
}

/// Prefix the span coordinates onto a rendered token body.
fn body_with(s: &karac::token::Span, body: &str) -> String {
    format!("{} {} {} {} {}", s.offset, s.length, s.line, s.column, body)
}

/// Integer type suffix → ` lexeme` (leading space) or `""`. MUST agree with the
/// port's `int_suffix_lexeme` (the port appends the lexeme after a space, so the
/// rendered lines match byte-for-byte).
fn int_suffix_str(s: Option<IntSuffix>) -> &'static str {
    match s {
        None => "",
        Some(IntSuffix::I8) => " i8",
        Some(IntSuffix::I16) => " i16",
        Some(IntSuffix::I32) => " i32",
        Some(IntSuffix::I64) => " i64",
        Some(IntSuffix::I128) => " i128",
        Some(IntSuffix::U8) => " u8",
        Some(IntSuffix::U16) => " u16",
        Some(IntSuffix::U32) => " u32",
        Some(IntSuffix::U64) => " u64",
        Some(IntSuffix::U128) => " u128",
        Some(IntSuffix::Usize) => " usize",
        Some(IntSuffix::Isize) => " isize",
    }
}

/// Float type suffix → ` lexeme` or `""`. Peer of `int_suffix_str`.
fn float_suffix_str(s: Option<FloatSuffix>) -> &'static str {
    match s {
        None => "",
        Some(FloatSuffix::F16) => " f16",
        Some(FloatSuffix::BF16) => " bf16",
        Some(FloatSuffix::F32) => " f32",
        Some(FloatSuffix::F64) => " f64",
    }
}

/// Escape a string/char value to a single-line, unambiguous form. MUST stay
/// identical to `escape_for_render` in `selfhost/src/main.kara`.
fn escape_for_render(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\n' => {
                out.push('\\');
                out.push('n');
            }
            '\t' => {
                out.push('\\');
                out.push('t');
            }
            '\r' => {
                out.push('\\');
                out.push('r');
            }
            '\\' => {
                out.push('\\');
                out.push('\\');
            }
            _ => out.push(c),
        }
    }
    out
}

#[test]
fn selfhost_lexer_matches_rust_lexer() {
    // 1. Build the generated program: the crate-root module of the split
    //    self-hosted lexer (`selfhost/src/main.kara` = imports + `render` +
    //    `escape_for_render`, minus its driver `fn main`) + a `main` that lexes
    //    each corpus input and prints its token render, separated by SEP. The
    //    lexer proper (`span`/`token`/`lexer` modules) is copied verbatim into
    //    the temp project in step 2, so the oracle exercises the real
    //    multi-file layout.
    let lib_src = {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("selfhost/src/main.kara");
        let full = std::fs::read_to_string(&p).expect("read selfhost lexer source");
        let cut = full
            .rfind("\nfn main(")
            .expect("selfhost lexer source has a driver `fn main`");
        full[..cut].to_string()
    };

    let mut prog = lib_src;
    prog.push_str(
        "\n\
         fn lex_and_print(src: own String) {\n\
         \x20   let toks = lex_all(src);\n\
         \x20   for t in toks { println(render(t)); }\n\
         }\n\
         fn main() {\n",
    );
    for input in CORPUS {
        // Inputs may contain `"` / `\` (string/char tests) and, since the L3
        // multi-line slice, real newlines / tabs / CRs. Escape all of them so
        // the embedded Kāra string literal reconstructs the exact input bytes
        // (the lexer then sees a genuine `\n`, exercising line/column advance).
        // Backslash first — it doubles existing backslashes; the control-char
        // replaces that follow introduce a single backslash that must NOT be
        // re-doubled, so their order after the backslash pass is load-bearing.
        let escaped = input
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        prog.push_str(&format!("    lex_and_print(\"{escaped}\");\n"));
    }
    prog.push_str("}\n");

    // 2. Build via `karac build` (AOT — the interpreter mishandles the
    //    lexer's self-mutating methods). Assemble a temp PROJECT that reuses
    //    the real `span`/`token`/`lexer` module files verbatim and uses the
    //    corpus-driver `prog` as the crate-root `main.kara`.
    let tmp = std::env::temp_dir().join(format!("karac-selfhost-lexer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("kara.toml"),
        "[package]\nname = \"lex\"\nversion = \"0.1.0\"\nauthors = []\nedition = \"2026\"\n\n[dependencies]\n",
    )
    .unwrap();
    let selfhost_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("selfhost/src");
    for f in ["span.kara", "token.kara", "lexer.kara"] {
        std::fs::copy(selfhost_src.join(f), tmp.join("src").join(f))
            .unwrap_or_else(|e| panic!("copy selfhost module {f}: {e}"));
    }
    std::fs::write(tmp.join("src").join("main.kara"), &prog).unwrap();

    let build = std::process::Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(&tmp)
        .args(["build"])
        .env_remove("KARAC_RUNTIME")
        .output()
        .expect("spawn karac build");
    let berr = String::from_utf8_lossy(&build.stderr);
    // A package builds into `dist/native/` (710e7be317, B-2026-11-05-12).
    let bin = tmp.join("dist/native").join("lex");

    if !bin.exists() {
        // A real COMPILE failure (typecheck / codegen / parse / verifier) is a
        // port regression — fail loudly with the generated source. Anything
        // else (no-llvm gate, or a link failure from a missing runtime archive)
        // soft-skips like the rest of the E2E suite.
        // A compiler PANIC or signal-kill is a real bug, never a benign skip
        // (see the parser oracles — a niche codegen panic silently skipped for
        // weeks). Treat a compiler crash as a hard failure.
        let compiler_crashed = berr.contains("panicked at") || build.status.code().is_none();
        let compile_err = compiler_crashed
            || berr.contains("error[")
            || berr.contains("codegen failed")
            || berr.contains("parse error")
            || berr.contains("Module verification failed");
        assert!(
            !compile_err,
            "self-hosted lexer FAILED TO COMPILE (port regression):\n{berr}\n\
             --- generated source ---\n{prog}"
        );
        // B-2026-08-21-33 — a soft-skip must not report PASS having compared nothing.
        //
        // On a link failure this oracle returns `None` and the caller returns,
        // so the test passes having run no comparison — the vacuous-pass shape
        // B-2026-07-28-1 closed for `common::link_or_skip`. These seven
        // oracles never routed through that helper, so
        // `KARAC_REQUIRE_RUNTIME_ARCHIVE=1` — the opt-in CI sets on its
        // archive-building jobs — had no effect here. They are its
        // highest-value users, being the only tests that run two independent
        // implementations against each other, so a silent skip removes the
        // whole differential.
        //
        // A MISSING ARCHIVE does not reach this path, and the skip comment
        // above is stale in saying it does: `karac` reports that as
        // `error[link]: libkarac_runtime.a not found`, whose `error[` prefix
        // the compile-error heuristic matches, so it asserts loudly instead.
        // Measured, not assumed — moving the archives aside fails this oracle
        // rather than skipping it. What stays reachable is a link failure
        // carrying none of those markers (no linker, permissions), and that is
        // what this guard covers.
        if std::env::var("KARAC_REQUIRE_RUNTIME_ARCHIVE").as_deref() == Ok("1") {
            panic!(
                "self-host oracle did not link and KARAC_REQUIRE_RUNTIME_ARCHIVE=1 \
                 forbids the soft-skip. This oracle compares the Kāra port against \
                 the Rust original, so skipping removes the differential entirely. \
                 Build the runtime archives (see CLAUDE.md § Codegen E2E) and \
                 re-run.\n\nlinker error:\n{berr}"
            );
        }
        eprintln!(
            "skip: selfhost_lexer_matches_rust_lexer — lexer did not link \
             (no llvm feature / missing runtime archive); stderr:\n{berr}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
        return;
    }

    // 3. Run the Kāra lexer.
    let run = std::process::Command::new(&bin)
        .output()
        .expect("run kara lexer binary");
    assert!(
        run.status.success(),
        // `{}` on the status, not just stderr (B-2026-08-05-23): a selfhost
        // binary that dies by SIGNAL writes NOTHING to stderr, so the bare
        // stderr message rendered as an empty string and said only that the
        // run "exited nonzero". `ExitStatus` Display gives "signal: 11
        // (SIGSEGV)" / "exit status: 1", which is the difference between a
        // crash and a clean nonzero exit.
        "kara lexer binary exited nonzero ({}):\n{}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    let kout = String::from_utf8_lossy(&run.stdout);
    let kara_lines: Vec<String> = kout
        .lines()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    // 4. Expected = the Rust lexer's render of every input, concatenated in
    //    corpus order (each input including its trailing EOF).
    // `trim_end` on both sides (kara_lines is already trimmed above): a doc-
    // comment body is the verbatim rest of the line, so a trailing space in the
    // body would otherwise produce an asymmetric trailing space here. The corpus
    // keeps doc bodies free of trailing whitespace, so this only guards against
    // an accidental asymmetry — it does not mask a real token-text divergence.
    let mut rust_lines: Vec<String> = Vec::new();
    for input in CORPUS {
        rust_lines.extend(
            karac::tokenize(input)
                .iter()
                .map(|t| render_rust(t).trim_end().to_string()),
        );
    }

    // Pinpoint the first divergence for a legible failure (the full vectors
    // are ~50 lines and assert_eq would dump both).
    if let Some((i, (k, r))) = kara_lines
        .iter()
        .zip(rust_lines.iter())
        .enumerate()
        .find(|(_, (k, r))| k != r)
    {
        panic!(
            "self-hosted lexer diverged from the Rust lexer at token line {i}:\n  \
             Kāra: {k:?}\n  Rust: {r:?}\n--- full Kāra output ---\n{kout}"
        );
    }
    assert_eq!(
        kara_lines.len(),
        rust_lines.len(),
        "token-count mismatch (Kāra {} vs Rust {}) — one lexer emitted extra/fewer tokens\n\
         --- full Kāra output ---\n{kout}",
        kara_lines.len(),
        rust_lines.len()
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
