// src/lexer.rs

//! Tokenizer for Kāra source code. Converts a character stream into tokens
//! with source location tracking (Span).

use crate::token::{
    unescapable_marker_spelling, FloatSuffix, IntSuffix, Span, SpannedToken, Token,
};

/// The Lexer holds state required to tokenize input source code.
pub struct Lexer<'a> {
    source: &'a [u8],
    /// The same source as the `&str` it arrived as. Text slices go through
    /// `str::get` on this, which returns `None` instead of panicking when an
    /// index is not a char boundary — the byte-scanning loops below keep
    /// `start`/`current` on boundaries by construction (they only stop on
    /// ASCII bytes, which cannot occur inside a multi-byte sequence), but that
    /// invariant is one edit away from a compiler panic on user input, so the
    /// slice path must not be able to abort.
    source_str: &'a str,
    start: usize,
    current: usize,
    line: usize,
    column: usize,
    start_column: usize,
    /// The line the current token starts on: a token that spans lines (a
    /// multi-line string, an unterminated literal) is reported where it
    /// begins, with `start_column` on the same line.
    start_line: usize,
    /// Where a block comment that reached the end of the file opened
    /// (offset, line, column), for the error token the next scan returns.
    unterminated_comment: Option<(usize, usize, usize)>,
}

/// The error for a backslash in an f-string hole's expression, the habit
/// of escaping the quotes of a string written inside a quoted string.
const ESCAPED_QUOTE_IN_HOLE: &str = "unexpected '\\' in f-string interpolation `{…}`; string \
     literals inside an interpolation use plain quotes — write `{f(\"x\")}`, not escaped quotes";

/// The f-string literal `lit` (its whole source, `f"` to the closing `"`)
/// with the backslash dropped from each escaped quote inside a `{…}` hole,
/// which is what its writer meant; `None` when there is none to drop.
fn unescape_hole_quotes(lit: &str) -> Option<String> {
    let open = lit.find('"')?;
    let mut out = String::from(&lit[..=open]);
    let mut chars = lit[open + 1..].chars().peekable();
    let (mut depth, mut in_lit, mut dropped) = (0usize, None::<char>, false);
    while let Some(c) = chars.next() {
        if depth == 0 {
            match c {
                '\\' => {
                    out.push(c);
                    out.extend(chars.next());
                    continue;
                }
                '{' if chars.peek() == Some(&'{') => {
                    out.push(c);
                    out.extend(chars.next());
                    continue;
                }
                '{' => depth = 1,
                _ => {}
            }
            out.push(c);
            continue;
        }
        match c {
            '\\' if matches!(chars.peek(), Some('"' | '\'')) => {
                let q = chars.next()?;
                dropped = true;
                in_lit = match in_lit {
                    Some(o) if o == q => None,
                    None => Some(q),
                    other => other,
                };
                out.push(q);
                continue;
            }
            '"' | '\'' => {
                in_lit = match in_lit {
                    Some(o) if o == c => None,
                    None => Some(c),
                    other => other,
                };
            }
            '{' if in_lit.is_none() => depth += 1,
            '}' if in_lit.is_none() => depth -= 1,
            _ => {}
        }
        out.push(c);
    }
    dropped.then_some(out)
}

impl<'a> Lexer<'a> {
    /// Creates a new Lexer for the given source code.
    pub fn new(source: &'a str) -> Self {
        Lexer {
            source: source.as_bytes(),
            source_str: source,
            start: 0,
            current: 0,
            line: 1,
            column: 1,
            start_column: 1,
            start_line: 1,
            unterminated_comment: None,
        }
    }

    /// Scans and returns the next token with its source span.
    pub fn next_token(&mut self) -> SpannedToken {
        self.skip_whitespace();
        self.start = self.current;
        self.start_column = self.column;
        self.start_line = self.line;

        if let Some((offset, line, column)) = self.unterminated_comment.take() {
            return SpannedToken {
                token: Token::Error(
                    "Unterminated block comment: this `/*` has no matching `*/` (block \
                     comments nest, so each `/*` inside it needs its own `*/`)"
                        .to_string(),
                ),
                span: Span {
                    line,
                    column,
                    offset,
                    length: 2,
                },
            };
        }

        if self.is_at_end() {
            return self.make_spanned(Token::EOF);
        }

        let c = self.advance();

        match c {
            // Delimiters
            b'(' => self.make_spanned(Token::LeftParen),
            b')' => self.make_spanned(Token::RightParen),
            b'{' => self.make_spanned(Token::LeftBrace),
            b'}' => self.make_spanned(Token::RightBrace),
            b'[' => self.make_spanned(Token::LeftBracket),
            b']' => self.make_spanned(Token::RightBracket),

            // Punctuation
            b',' => self.make_spanned(Token::Comma),
            b';' => self.make_spanned(Token::Semicolon),
            b'#' => {
                // Reserved `#`-guarded string syntax (v60 item 11). The forms
                // `#"..."#`, `##"..."##`, `###"..."###`, etc. (Rust-style raw
                // strings) and any `#`-followed-by-`#`-or-`"` cluster are
                // reserved at v1; emit a focused diagnostic and consume the
                // entire cluster + optional string body for clean recovery.
                // `#[attr]` continues to lex as `Token::Pound` followed by
                // `Token::LeftBracket`, unchanged.
                if self.peek() == b'#' || self.peek() == b'"' {
                    self.reserved_hash_guarded_string()
                } else {
                    self.make_spanned(Token::Pound)
                }
            }
            b'@' => self.make_spanned(Token::At),
            b'~' => self.make_spanned(Token::Tilde),

            // Colon — `.` is the general path separator, but attribute paths
            // (`#[diagnostic::on_unimplemented]`) use `::` per syntax.md §8.
            // Greedy two-char lookahead emits `ColonColon` for contiguous `::`;
            // a lone `:` stays `Token::Colon` (named args, type ascription).
            b':' => {
                if self.match_char(b':') {
                    self.make_spanned(Token::ColonColon)
                } else {
                    self.make_spanned(Token::Colon)
                }
            }

            // Dot / DotDot / DotDotEq / DotDotDot
            b'.' => {
                if self.match_char(b'.') {
                    if self.match_char(b'=') {
                        self.make_spanned(Token::DotDotEq)
                    } else if self.match_char(b'.') {
                        // `...` — variadic shape splice (syntax.md § SHAPE_LIT).
                        // Maximal munch: `...` never split into `..` + `.`,
                        // matching the grammar's single-token treatment.
                        self.make_spanned(Token::DotDotDot)
                    } else {
                        self.make_spanned(Token::DotDot)
                    }
                } else {
                    self.make_spanned(Token::Dot)
                }
            }

            // Question / QuestionDot / QuestionQuestion
            b'?' => {
                if self.match_char(b'.') {
                    self.make_spanned(Token::QuestionDot)
                } else if self.match_char(b'?') {
                    self.make_spanned(Token::QuestionQuestion)
                } else {
                    self.make_spanned(Token::Question)
                }
            }

            // Arithmetic
            b'+' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::PlusEqual)
                } else {
                    self.make_spanned(Token::Plus)
                }
            }
            b'*' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::StarEqual)
                } else {
                    self.make_spanned(Token::Star)
                }
            }
            b'/' => {
                if self.peek() == b'/' && self.peek_next() == b'/' {
                    // Doc comment: ///
                    self.advance(); // second /
                    self.advance(); // third /
                                    // Skip optional leading space
                    if self.peek() == b' ' {
                        self.advance();
                    }
                    let start = self.current;
                    while self.peek() != b'\n' && !self.is_at_end() {
                        self.advance();
                    }
                    let text = self.slice_text(start, self.current).to_string();
                    self.make_spanned(Token::DocComment(text))
                } else if self.peek() == b'/' && self.peek_next() == b'!' {
                    // Module-level doc comment: //!
                    self.advance(); // second /
                    self.advance(); // !
                                    // Skip optional leading space
                    if self.peek() == b' ' {
                        self.advance();
                    }
                    let start = self.current;
                    while self.peek() != b'\n' && !self.is_at_end() {
                        self.advance();
                    }
                    let text = self.slice_text(start, self.current).to_string();
                    self.make_spanned(Token::ModuleDocComment(text))
                } else if self.match_char(b'=') {
                    self.make_spanned(Token::SlashEqual)
                } else {
                    self.make_spanned(Token::Slash)
                }
            }
            b'%' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::PercentEqual)
                } else {
                    self.make_spanned(Token::Percent)
                }
            }

            // Minus / MinusEqual / Arrow
            b'-' => {
                if self.match_char(b'>') {
                    self.make_spanned(Token::Arrow)
                } else if self.match_char(b'=') {
                    self.make_spanned(Token::MinusEqual)
                } else {
                    self.make_spanned(Token::Minus)
                }
            }

            // Equal / EqualEqual / FatArrow
            b'=' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::EqualEqual)
                } else if self.match_char(b'>') {
                    self.make_spanned(Token::FatArrow)
                } else {
                    self.make_spanned(Token::Equal)
                }
            }

            // Bang / BangEqual
            b'!' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::BangEqual)
                } else {
                    self.make_spanned(Token::Bang)
                }
            }

            // Less / LessEqual / LessLess / LessLessEqual
            b'<' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::LessThanOrEqual)
                } else if self.match_char(b'<') {
                    if self.match_char(b'=') {
                        self.make_spanned(Token::LessLessEqual)
                    } else {
                        self.make_spanned(Token::LessLess)
                    }
                } else {
                    self.make_spanned(Token::LessThan)
                }
            }

            // Greater / GreaterEqual / GreaterGreater / GreaterGreaterEqual
            b'>' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::GreaterThanOrEqual)
                } else if self.match_char(b'>') {
                    if self.match_char(b'=') {
                        self.make_spanned(Token::GreaterGreaterEqual)
                    } else {
                        self.make_spanned(Token::GreaterGreater)
                    }
                } else {
                    self.make_spanned(Token::GreaterThan)
                }
            }

            // Amp / AmpAmp / AmpEqual
            b'&' => {
                if self.match_char(b'&') {
                    self.make_spanned(Token::AmpAmp)
                } else if self.match_char(b'=') {
                    self.make_spanned(Token::AmpEqual)
                } else {
                    self.make_spanned(Token::Amp)
                }
            }

            // Pipe / PipePipe / PipeArrow / PipeEqual
            b'|' => {
                if self.match_char(b'|') {
                    self.make_spanned(Token::PipePipe)
                } else if self.match_char(b'>') {
                    self.make_spanned(Token::PipeArrow)
                } else if self.match_char(b'=') {
                    self.make_spanned(Token::PipeEqual)
                } else {
                    self.make_spanned(Token::Pipe)
                }
            }

            // Caret / CaretEqual
            b'^' => {
                if self.match_char(b'=') {
                    self.make_spanned(Token::CaretEqual)
                } else {
                    self.make_spanned(Token::Caret)
                }
            }

            // String literals
            b'"' => {
                if self.peek() == b'"' && self.peek_next() == b'"' {
                    self.advance(); // second "
                    self.advance(); // third "
                    self.triple_string(false)
                } else {
                    self.string()
                }
            }

            // Character literals
            b'\'' => self.char_literal(),

            // Interpolated String literals: `f"..."` and the `f"""` block.
            b'f' if self.peek() == b'"' => {
                self.advance(); // consume '"'
                if self.peek() == b'"' && self.peek_next() == b'"' {
                    self.advance(); // second "
                    self.advance(); // third "
                    self.triple_string(true)
                } else {
                    self.interpolated_string()
                }
            }

            // C-string literals (v60 item 18). The opening `c` has been
            // consumed; advance past the `"` and parse the body.
            b'c' if self.peek() == b'"' => {
                self.advance(); // consume `"`
                self.c_string()
            }

            // Byte char literal `b'A'` (design.md § Byte and Byte-String
            // Literals). Only `b'` enters this arm; `b"` is the byte-string
            // arm just below.
            b'b' if self.peek() == b'\'' => {
                self.advance(); // consume opening `'`
                self.byte_char_literal()
            }

            // Byte STRING literal `b"..."` (design.md § Byte and Byte-String
            // Literals). Resolved to `Array[u8, N]` by the parser. The
            // owner settled the spec's self-contradiction in favour of that
            // section over § Reserved Single-Letter String-Prefix Syntax,
            // which had listed `b"..."` as reserved with type `Slice[u8]`;
            // that list is now corrected (B-2026-08-20-37).
            b'b' if self.peek() == b'"' => {
                self.advance(); // consume opening `"`
                self.byte_string_literal()
            }

            // Raw string `r"..."` / `r#"..."#` (any number of `#`): no escape
            // processing, ends at the quote followed by as many `#`s.
            b'r' if self.at_raw_string_open() => self.raw_string(),

            // Raw-identifier escape `r#NAME` (design.md § Raw Identifiers).
            // Only `r#` followed by an identifier-start byte enters this path.
            b'r' if self.peek() == b'#' && is_alpha(self.peek_next()) => self.raw_identifier(),

            // Numbers
            _ if is_digit(c) => self.number(),

            // Identifiers and keywords
            _ if is_alpha(c) => self.identifier(),

            // Non-ASCII byte: decode the full UTF-8 codepoint and dispatch.
            // A letter-class codepoint enters the would-be-identifier recovery
            // path (one focused diagnostic per token); any other codepoint
            // becomes a clean single-character "Unexpected character" error
            // (rather than the per-byte cascade the byte-based lexer would
            // otherwise produce for multi-byte sequences). Non-ASCII identifiers
            // are deferred per design.md § Identifiers — Unicode subsection.
            _ if c >= 0x80 => self.non_ascii_at_lead(c),

            // Unknown character (ASCII, not handled above)
            _ => {
                let msg = format!("Unexpected character: '{}'", c as char);
                self.make_spanned(Token::Error(msg))
            }
        }
    }

    // ── Escape sequence helpers ─────────────────────────────

    /// Parse a `\u{XXXX}` unicode escape sequence.
    /// Assumes the `u` has already been consumed.
    fn parse_unicode_escape(&mut self) -> Result<char, String> {
        if !self.match_char(b'{') {
            return Err("Expected '{' after \\u".to_string());
        }
        let hex_start = self.current;
        while self.peek() != b'}' && !self.is_at_end() {
            self.advance();
        }
        if self.is_at_end() {
            return Err("Unterminated unicode escape".to_string());
        }
        let hex_str = self.slice_text(hex_start, self.current);
        self.advance(); // consume '}'
        match u32::from_str_radix(hex_str, 16) {
            Ok(code) => match char::from_u32(code) {
                Some(c) => Ok(c),
                None => Err(format!("Invalid unicode scalar value: \\u{{{}}}", hex_str)),
            },
            Err(_) => Err(format!("Invalid unicode escape: \\u{{{}}}", hex_str)),
        }
    }

    // ── Scanning helpers ──────────────────────────────────────

    /// Try to consume an integer type suffix (i8, i16, ..., u128) at the current position.
    fn try_int_suffix(&mut self) -> Option<IntSuffix> {
        use IntSuffix::*;
        let remaining = &self.source[self.current..];
        let candidates: &[(&[u8], IntSuffix)] = &[
            // `isize` first among the `i*` widths for the same reason `usize`
            // leads the `u*` ones below — longest-first, so the scan cannot be
            // short-circuited by a future width that IS a prefix.
            (b"isize", Isize),
            (b"i128", I128),
            (b"i64", I64),
            (b"i32", I32),
            (b"i16", I16),
            (b"i8", I8),
            // `usize` before the `u*` widths: the scan takes the first
            // match, and none of them is a prefix of "usize", but keeping the
            // longest-first ordering of the table intact matters if a future
            // width ever is.
            (b"usize", Usize),
            (b"u128", U128),
            (b"u64", U64),
            (b"u32", U32),
            (b"u16", U16),
            (b"u8", U8),
        ];
        for &(pat, suffix) in candidates {
            if remaining.len() >= pat.len()
                && &remaining[..pat.len()] == pat
                && (remaining.len() == pat.len()
                    || !is_alpha(remaining[pat.len()]) && !is_digit(remaining[pat.len()]))
            {
                for _ in 0..pat.len() {
                    self.advance();
                }
                return Some(suffix);
            }
        }
        None
    }

    /// Try to consume a float type suffix (f32, f64) at the current position.
    fn try_float_suffix(&mut self) -> Option<FloatSuffix> {
        use FloatSuffix::*;
        let remaining = &self.source[self.current..];
        let candidates: &[(&[u8], FloatSuffix)] =
            &[(b"f64", F64), (b"f32", F32), (b"bf16", BF16), (b"f16", F16)];
        for &(pat, suffix) in candidates {
            if remaining.len() >= pat.len()
                && &remaining[..pat.len()] == pat
                && (remaining.len() == pat.len()
                    || !is_alpha(remaining[pat.len()]) && !is_digit(remaining[pat.len()]))
            {
                for _ in 0..pat.len() {
                    self.advance();
                }
                return Some(suffix);
            }
        }
        None
    }

    fn number(&mut self) -> SpannedToken {
        // Check for hex (0x), binary (0b), octal (0o)
        if self.source[self.start] == b'0' && !self.is_at_end() {
            match self.peek() {
                b'x' | b'X' => return self.hex_number(),
                b'b' | b'B' => return self.binary_number(),
                b'o' | b'O' => return self.octal_number(),
                _ => {}
            }
        }

        while is_digit(self.peek()) || self.peek() == b'_' {
            self.advance();
        }

        let mut is_float = false;

        // A number whose immediately-preceding char is `.` is a TUPLE INDEX
        // (`x.1`, and crucially the trailing `1` of `x.1.1`), never a float —
        // its leading `.` was already lexed as a `Dot`. Without this, `x.1.1`
        // lexes as `x . 1.1`(float), and the parser can't recover the original
        // digits from the `f64` to split it back into two indices, so chained
        // tuple indexing fails to parse (B-2026-06-11-7). A genuine float
        // literal is never `.`-preceded — `.` after a value is always member
        // access, and Kāra has no leading-dot float (`.5`); the `b'.'` lexer
        // arm only produces `Dot`/`DotDot`. So suppress BOTH the fractional and
        // exponent float parts in this position; the number lexes as an integer.
        let tuple_index_ctx = self.start > 0 && self.source[self.start - 1] == b'.';

        // Consume decimal part if present: `N.DIGITS`, and `N.eEXP`, which
        // design.md §3 refuses with the fix `N.0eEXP` (below).
        if !tuple_index_ctx && self.peek() == b'.' {
            let after_dot = self.peek_next();
            let is_exp_after_dot =
                (after_dot == b'e' || after_dot == b'E') && is_exp_start(self.peek_at(2));
            // `1.` with nothing a member could start with after the point:
            // a float literal missing its fractional digit. `1..2` is a
            // range and `1.max(2)` a method call.
            let bare_point = !is_digit(after_dot)
                && !is_exp_after_dot
                && after_dot != b'.'
                && !is_alpha(after_dot)
                && after_dot < 0x80;
            if bare_point {
                self.advance(); // consume '.'
                let lit = self.token_text().to_string();
                let fixed = format!("{}0", lit.replace('_', ""));
                return self.make_spanned(Token::ErrorWithFix {
                    message: format!(
                        "float literal `{lit}`: a point is followed by a digit (design.md §3), \
                         so write `{fixed}`"
                    ),
                    fixed,
                });
            }
            if is_digit(after_dot) || is_exp_after_dot {
                is_float = true;
                self.advance(); // consume '.'
                while is_digit(self.peek()) || self.peek() == b'_' {
                    self.advance();
                }
            }
        }

        // Consume exponent part if present: `e` | `E` followed by optional `+`/`-` and digits.
        if !tuple_index_ctx && (self.peek() == b'e' || self.peek() == b'E') {
            is_float = true;
            self.advance(); // consume 'e'/'E'
            if self.peek() == b'+' || self.peek() == b'-' {
                self.advance(); // consume optional sign
            }
            if !is_digit(self.peek()) {
                return self.make_spanned(Token::Error("exponent has no digits".to_string()));
            }
            while is_digit(self.peek()) || self.peek() == b'_' {
                self.advance();
            }
        }

        let body_end = self.current;
        let tok = self.decimal_token(is_float);
        self.check_digits(tok, 0, body_end, is_digit)
    }

    /// The decimal literal from `self.start` to here, the suffix still to
    /// read: [`Lexer::number`]'s token before its digits are checked.
    fn decimal_token(&mut self, is_float: bool) -> SpannedToken {
        if is_float {
            let text: String = self.token_text().chars().filter(|&c| c != '_').collect();
            let suffix = self.try_float_suffix();
            match text.parse::<f64>() {
                // design.md §3: a literal's value is checked against the
                // range of its type, so one that rounds to infinity is an
                // error rather than `inf`. Without a suffix the bound is
                // `f64`'s, which every narrower float shares.
                Ok(v) if float_literal_overflows(v, suffix) => {
                    let (ty, max) = match suffix {
                        Some(FloatSuffix::F32) => ("f32", "3.4028235e38"),
                        Some(FloatSuffix::F16) => ("f16", "65504.0"),
                        Some(FloatSuffix::BF16) => ("bf16", "3.3895314e38"),
                        _ => ("f64", "1.7976931348623157e308"),
                    };
                    let lit = self.token_text().to_string();
                    self.make_spanned(Token::Error(format!(
                        "float literal `{lit}` is out of range for '{ty}' (the largest \
                         finite value is {max}); write `{ty}.INFINITY` for infinity"
                    )))
                }
                Ok(v) => self.make_spanned(Token::Float(v, suffix)),
                Err(_) => self.make_spanned(Token::Error("Invalid float literal".to_string())),
            }
        } else {
            // Rust's `0f64` / `1f32` / `1_000f64`: a literal with neither a
            // point nor an exponent is an integer (design.md §3), so a float
            // suffix cannot type it. Read the suffix into this token and
            // offer the float, rather than leave `f64` to the parser as an
            // identifier, whose recovery suggested a `;` after each operand
            // and `karac fix` applied them (kata 1230, B-2026-11-19-27).
            let digits_end = self.current;
            if self.try_float_suffix().is_some() {
                let lit = self.token_text().to_string();
                let digits = lit[..digits_end - self.start].trim_end_matches('_');
                let fixed = format!("{digits}.0{}", &lit[digits_end - self.start..]);
                return self.make_spanned(Token::ErrorWithFix {
                    message: format!(
                        "number literal `{lit}`: a literal with neither a point nor an \
                         exponent is an integer (design.md §3), so write `{fixed}`"
                    ),
                    fixed,
                });
            }
            let text: String = self.token_text().chars().filter(|&c| c != '_').collect();
            let suffix = self.try_int_suffix();
            match text.parse::<i64>() {
                Ok(v) => self.make_spanned(Token::Integer(v.into(), suffix)),
                // Magnitude past i64::MAX but inside u64: hand it up rather
                // than rejecting it here. Only the PARSER knows whether the
                // preceding `-` is unary (making `9223372036854775808` the
                // legal spelling of i64::MIN) or binary (making it an
                // out-of-range error). B-2026-08-06-13.
                Err(_) => match text.parse::<u64>() {
                    Ok(m) => self.make_spanned(Token::IntegerOutOfRange(m.into(), suffix)),
                    Err(_) => match Self::int_128_token(&text, 10, suffix) {
                        Some(t) => self.make_spanned(t),
                        None => {
                            self.make_spanned(Token::Error("Invalid integer literal".to_string()))
                        }
                    },
                },
            }
        }
    }

    /// `tok`, or the error design.md §3's digit rules make of it, with the
    /// fix that keeps them ([`digits_fixed`]): `1__0`, `1_`, `0x_FF` and
    /// `1_000_.5` misplace a `_`, and `1.e5` has no digit after its point.
    fn check_digits(
        &self,
        tok: SpannedToken,
        prefix: usize,
        body_end: usize,
        digit: fn(u8) -> bool,
    ) -> SpannedToken {
        if matches!(tok.token, Token::Error(_) | Token::ErrorWithFix { .. }) {
            return tok;
        }
        let lit = self.token_text();
        let Some(fixed) = digits_fixed(lit, prefix, body_end - self.start, digit) else {
            return tok;
        };
        let underscores = |t: &str| t.bytes().filter(|&c| c == b'_').count();
        let why = if underscores(&fixed) < underscores(lit) {
            "a `_` stands only between two digits"
        } else {
            "a point is followed by a digit"
        };
        let message = format!("number literal `{lit}`: {why} (design.md §3), so write `{fixed}`");
        SpannedToken {
            token: Token::ErrorWithFix { message, fixed },
            span: tok.span,
        }
    }

    /// A magnitude that fits neither `i64` nor `u64`, for the 128-bit widths
    /// only (B-2026-08-19-8 stage 2).
    ///
    /// GATED ON AN EXPLICIT 128-BIT SUFFIX, and that is what keeps the change
    /// inert for everything else. The `(i64::MAX, u64::MAX]` band above must
    /// keep producing `IntegerOutOfRange`, because the parser encodes that band
    /// as a WRAPPED bit pattern on the signed carrier and the typechecker reads
    /// it back through the suffix; widening the threshold unconditionally would
    /// reroute every `u64` literal into a different token kind and silently
    /// change that encoding. An unsuffixed huge literal therefore still errors,
    /// exactly as before — the existing diagnostic already tells the user to
    /// add a suffix.
    ///
    /// The literal is representable but not yet USABLE: 128-bit remains
    /// rejected at type-check (B-2026-08-19-6) until stage 5, so a program
    /// containing one lexes and parses and then reports that. That ordering is
    /// deliberate — the type must not become nameable before it works.
    fn int_128_token(text: &str, radix: u32, suffix: Option<IntSuffix>) -> Option<Token> {
        // An unsuffixed one goes to the parser whole: its type comes from
        // inference, which may make it a `u128` (B-2026-10-15-54).
        if suffix.is_none() {
            return u128::from_str_radix(text, radix)
                .ok()
                .map(|m| Token::IntegerOutOfRange(m, None));
        }
        if !matches!(suffix, Some(IntSuffix::I128) | Some(IntSuffix::U128)) {
            return None;
        }
        if let Ok(v) = i128::from_str_radix(text, radix) {
            return Some(Token::Integer(v, suffix));
        }
        // Past `i128::MAX` but inside `u128`: same hand-it-to-the-parser shape
        // the 64-bit band uses.
        u128::from_str_radix(text, radix)
            .ok()
            .map(|m| Token::IntegerOutOfRange(m, suffix))
    }

    fn hex_number(&mut self) -> SpannedToken {
        self.advance(); // consume 'x'
        while is_hex_digit(self.peek()) || self.peek() == b'_' {
            self.advance();
        }
        let text: String = self.token_text()[2..]
            .chars()
            .filter(|&c| c != '_')
            .collect();
        let body_end = self.current;
        let suffix = self.try_int_suffix();
        let tok = match i64::from_str_radix(&text, 16) {
            Ok(v) => self.make_spanned(Token::Integer(v.into(), suffix)),
            // See the decimal arm — the parser folds a unary-minus magnitude.
            Err(_) => match u64::from_str_radix(&text, 16) {
                Ok(m) => self.make_spanned(Token::IntegerOutOfRange(m.into(), suffix)),
                Err(_) => match Self::int_128_token(&text, 16, suffix) {
                    Some(t) => self.make_spanned(t),
                    None => self.make_spanned(Token::Error("Invalid hex literal".to_string())),
                },
            },
        };
        self.check_digits(tok, 2, body_end, is_hex_digit)
    }

    fn binary_number(&mut self) -> SpannedToken {
        self.advance(); // consume 'b'
        while self.peek() == b'0' || self.peek() == b'1' || self.peek() == b'_' {
            self.advance();
        }
        let text: String = self.token_text()[2..]
            .chars()
            .filter(|&c| c != '_')
            .collect();
        let body_end = self.current;
        let suffix = self.try_int_suffix();
        let tok = match i64::from_str_radix(&text, 2) {
            Ok(v) => self.make_spanned(Token::Integer(v.into(), suffix)),
            // See the decimal arm — the parser folds a unary-minus magnitude.
            Err(_) => match u64::from_str_radix(&text, 2) {
                Ok(m) => self.make_spanned(Token::IntegerOutOfRange(m.into(), suffix)),
                Err(_) => match Self::int_128_token(&text, 2, suffix) {
                    Some(t) => self.make_spanned(t),
                    None => self.make_spanned(Token::Error("Invalid binary literal".to_string())),
                },
            },
        };
        self.check_digits(tok, 2, body_end, is_bin_digit)
    }

    fn octal_number(&mut self) -> SpannedToken {
        self.advance(); // consume 'o'
        while (self.peek() >= b'0' && self.peek() <= b'7') || self.peek() == b'_' {
            self.advance();
        }
        let text: String = self.token_text()[2..]
            .chars()
            .filter(|&c| c != '_')
            .collect();
        let body_end = self.current;
        let suffix = self.try_int_suffix();
        let tok = match i64::from_str_radix(&text, 8) {
            Ok(v) => self.make_spanned(Token::Integer(v.into(), suffix)),
            // See the decimal arm — the parser folds a unary-minus magnitude.
            Err(_) => match u64::from_str_radix(&text, 8) {
                Ok(m) => self.make_spanned(Token::IntegerOutOfRange(m.into(), suffix)),
                Err(_) => match Self::int_128_token(&text, 8, suffix) {
                    Some(t) => self.make_spanned(t),
                    None => self.make_spanned(Token::Error("Invalid octal literal".to_string())),
                },
            },
        };
        self.check_digits(tok, 2, body_end, is_oct_digit)
    }

    /// Reserved `#`-guarded string syntax (v60 item 11). The opening `#`
    /// has been consumed; the next byte is either another `#` or the
    /// opening `"`. Consume the full cluster — any number of leading `#`s,
    /// optionally followed by a `"..."` body — so the diagnostic replaces
    /// the entire form.
    fn reserved_hash_guarded_string(&mut self) -> SpannedToken {
        let mut leading_hashes = 1; // the `#` consumed by the dispatch
        while self.peek() == b'#' {
            self.advance();
            leading_hashes += 1;
        }
        let consumed_string = self.peek() == b'"';
        if consumed_string {
            // Scan to a matching `"` followed by the same number of `#`s,
            // or to the next newline / EOF for clean recovery.
            self.advance(); // opening `"`
            loop {
                if self.is_at_end() || self.peek() == b'\n' {
                    break;
                }
                if self.peek() == b'"' {
                    self.advance();
                    let mut trailing = 0;
                    while self.peek() == b'#' && trailing < leading_hashes {
                        self.advance();
                        trailing += 1;
                    }
                    if trailing == leading_hashes {
                        break;
                    }
                } else if self.peek() == b'\\' {
                    self.advance();
                    if !self.is_at_end() {
                        self.advance();
                    }
                } else {
                    self.advance();
                }
            }
        }
        let msg = if consumed_string {
            format!(
                "`#`-guarded string syntax (`{}\"...\"{}`) is reserved for future use; not available in 0.8",
                "#".repeat(leading_hashes),
                "#".repeat(leading_hashes)
            )
        } else {
            format!(
                "`{}` (multi-`#` cluster) is reserved for future use; only `#[...]` attribute syntax is recognized in 0.8",
                "#".repeat(leading_hashes)
            )
        };
        self.make_spanned(Token::Error(msg))
    }

    /// Parse a `c"..."` C-string literal body. The opening `c` and `"`
    /// have been consumed. Produces a `Token::CStringLiteral` with the
    /// raw byte sequence (no trailing NUL — codegen appends one) plus the
    /// textual `source_len` so `len()` / `as_bytes()` can answer without
    /// re-walking the source. Supports `\n`, `\t`, `\r`, `\\`, `\'`, `\"`,
    /// `\xHH` hex byte, and `\u{...}` Unicode-codepoint escapes (the last
    /// encoded as UTF-8 bytes). Any escape that produces an interior `0x00`
    /// byte is rejected with `error[E_INTERIOR_NUL_IN_C_STRING]` per
    /// design.md § C-String Literals.
    fn c_string(&mut self) -> SpannedToken {
        let body_start = self.current;
        let mut bytes: Vec<u8> = Vec::new();
        while self.peek() != b'"' && !self.is_at_end() {
            if self.peek() == b'\n' {
                self.line += 1;
                self.column = 0;
            }
            if self.peek() == b'\\' {
                self.advance(); // consume backslash
                if self.is_at_end() {
                    return self.make_spanned(Token::Error(
                        "Unterminated C-string: trailing backslash".to_string(),
                    ));
                }
                match self.peek() {
                    b'n' => {
                        self.advance();
                        bytes.push(b'\n');
                    }
                    b't' => {
                        self.advance();
                        bytes.push(b'\t');
                    }
                    b'r' => {
                        self.advance();
                        bytes.push(b'\r');
                    }
                    b'\\' => {
                        self.advance();
                        bytes.push(b'\\');
                    }
                    b'\'' => {
                        self.advance();
                        bytes.push(b'\'');
                    }
                    b'"' => {
                        self.advance();
                        bytes.push(b'"');
                    }
                    b'0' => {
                        let escape = (self.current - 1, self.line, self.column - 1);
                        self.advance();
                        return self.interior_nul(escape, "\\0");
                    }
                    b'x' => {
                        let escape = (self.current - 1, self.line, self.column - 1);
                        self.advance(); // consume `x`
                        match self.parse_hex_byte_escape() {
                            Ok(0) => {
                                return self.interior_nul(escape, "\\x00");
                            }
                            Ok(b) => bytes.push(b),
                            Err(msg) => return self.literal_error(msg),
                        }
                    }
                    b'u' => {
                        let escape = (self.current - 1, self.line, self.column - 1);
                        self.advance();
                        match self.parse_unicode_escape() {
                            Ok('\0') => {
                                return self.interior_nul(escape, "\\u{0}");
                            }
                            Ok(c) => {
                                let mut buf = [0u8; 4];
                                let s = c.encode_utf8(&mut buf);
                                bytes.extend_from_slice(s.as_bytes());
                            }
                            Err(msg) => return self.literal_error(msg),
                        }
                    }
                    _ => {
                        let c = self.consume_codepoint();
                        return self
                            .literal_error(format!("Unknown escape sequence in C-string: \\{c}"));
                    }
                }
            } else {
                // Multi-byte codepoints encode as their UTF-8 bytes; ASCII
                // copies through verbatim. NUL bytes in source text are
                // not reachable here because the lexer rejects literal
                // unescaped NUL bytes upstream of all string lexers.
                let c = self.consume_codepoint();
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                bytes.extend_from_slice(s.as_bytes());
            }
        }
        if self.is_at_end() {
            return self.make_spanned(Token::Error("Unterminated C-string".to_string()));
        }
        let source_len = self.current - body_start;
        self.advance(); // closing `"`
        self.make_spanned(Token::CStringLiteral { bytes, source_len })
    }

    /// Parse a `\xHH` hex byte escape. The opening `\x` has been consumed;
    /// expect exactly two hex digits and return the resulting byte.
    fn parse_hex_byte_escape(&mut self) -> Result<u8, String> {
        let mut digits = [0u8; 2];
        for slot in &mut digits {
            if self.is_at_end() {
                return Err("\\xHH escape requires exactly two hex digits".to_string());
            }
            let b = self.peek();
            if !b.is_ascii_hexdigit() {
                return Err(format!(
                    "\\xHH escape requires two hex digits; found `{}`",
                    b as char
                ));
            }
            *slot = b;
            self.advance();
        }
        let hex = std::str::from_utf8(&digits)
            .map_err(|_| "\\xHH escape: hex digit parse failed".to_string())?;
        u8::from_str_radix(hex, 16).map_err(|_| "\\xHH escape: hex digit parse failed".to_string())
    }

    /// `\xHH` in a text literal (a string, an f-string or a `char`), the
    /// `\x` consumed (design.md § Literals, B-2026-10-18-8). The literal
    /// must be valid UTF-8, so a byte from `\x80` up starts a sequence the
    /// following `\xHH` escapes complete: `"\xC3\xA9"` is `é`.
    fn text_hex_escape(&mut self) -> Result<char, String> {
        let lead = self.parse_hex_byte_escape()?;
        let len = match lead {
            0x00..=0x7F => return Ok(lead as char),
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 0,
        };
        let mut bytes = vec![lead];
        while bytes.len() < len && self.peek() == b'\\' && self.peek_at(1) == b'x' {
            self.advance();
            self.advance();
            bytes.push(self.parse_hex_byte_escape()?);
        }
        let shown: String = bytes.iter().map(|b| format!("\\x{b:02X}")).collect();
        match std::str::from_utf8(&bytes) {
            Ok(t) if bytes.len() == len => Ok(t.chars().next().unwrap_or('\0')),
            _ => Err(format!(
                "`{shown}` is not valid UTF-8, and a text literal must be; \
                 write raw bytes in a byte string (`b\"{shown}\"`)"
            )),
        }
    }

    /// A string literal's error, found at an escape inside it: the rest of
    /// the literal, through its closing quote, goes with it, so lexing goes
    /// on after the literal rather than from inside it (B-2026-10-24-27).
    /// `E_INTERIOR_NUL_IN_C_STRING` for the NUL escape that starts at
    /// `escape` (offset, line, column) and ends at the current position,
    /// written `shown`. design.md §3 reports it at the escape
    /// (B-2026-12-02-240), so the token spans the escape alone while the
    /// rest of the literal is still consumed; the fix deletes the escape
    /// (B-2026-11-21-73), offered once the literal is closed.
    fn interior_nul(&mut self, escape: (usize, usize, usize), shown: &str) -> SpannedToken {
        let (offset, line, column) = escape;
        let end = self.current;
        let message = format!(
            "error[E_INTERIOR_NUL_IN_C_STRING]: interior NUL bytes are not permitted in \
             C-string literals; remove the `{shown}` escape"
        );
        let mut tok = self.literal_error(message.clone());
        if self
            .source_str
            .get(self.start..self.current)
            .is_some_and(|t| t.ends_with('"'))
        {
            tok.token = Token::ErrorWithFix {
                message,
                fixed: String::new(),
            };
        }
        tok.span = Span {
            line,
            column,
            offset,
            length: end - offset,
        };
        tok
    }

    fn literal_error(&mut self, msg: String) -> SpannedToken {
        while self.peek() != b'"' && !self.is_at_end() {
            match self.peek() {
                b'\\' => {
                    self.advance();
                    if !self.is_at_end() && self.peek() != b'\n' {
                        self.consume_codepoint();
                    }
                }
                b'\n' => {
                    self.line += 1;
                    self.column = 0;
                    self.advance();
                }
                _ => {
                    self.consume_codepoint();
                }
            }
        }
        if !self.is_at_end() {
            self.advance(); // closing quote
        }
        self.make_spanned(Token::Error(msg))
    }

    fn string(&mut self) -> SpannedToken {
        let mut value = String::new();
        while self.peek() != b'"' && !self.is_at_end() {
            if self.peek() == b'\n' {
                self.line += 1;
                self.column = 0;
            }
            if self.peek() == b'\\' {
                match self.string_escape() {
                    Ok(c) => value.push(c),
                    Err(msg) => return self.literal_error(msg),
                }
            } else {
                value.push(self.consume_codepoint());
            }
        }

        if self.is_at_end() {
            return self.make_spanned(Token::Error("Unterminated string".to_string()));
        }

        self.advance(); // closing quote
        self.make_spanned(Token::StringLiteral(value))
    }

    /// One escape sequence in a string body; the cursor is ON the `\`.
    /// `\n \t \r \\ \' \" \0 \u{..} \xHH` (design.md §3 String
    /// literals), shared by `"..."`, `"""` and `f"..."`.
    fn string_escape(&mut self) -> Result<char, String> {
        self.advance(); // consume backslash
        if self.is_at_end() {
            return Err("Unterminated string: trailing backslash".to_string());
        }
        let c = match self.peek() {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'\\' => '\\',
            b'\'' => '\'',
            b'"' => '"',
            b'0' => '\0',
            b'u' => {
                self.advance();
                return self.parse_unicode_escape();
            }
            b'x' => {
                self.advance();
                return self.text_hex_escape();
            }
            b'{' | b'}' => {
                let b = self.advance() as char;
                return Err(format!(
                    "`\\{b}` is not an escape; a literal brace in an f-string is written `{b}{b}`"
                ));
            }
            _ => {
                let c = self.consume_codepoint();
                return Err(format!("Unknown escape sequence: \\{c}"));
            }
        };
        self.advance();
        Ok(c)
    }

    /// `r"` or `r#…#"` at the cursor (the `r` already consumed).
    fn at_raw_string_open(&self) -> bool {
        let mut i = 0;
        while self.peek_at(i) == b'#' {
            i += 1;
        }
        self.peek_at(i) == b'"'
    }

    /// `r"..."` / `r#"..."#` — the `r` has been consumed. The body is taken
    /// verbatim, newlines included; it ends at a `"` followed by as many `#`
    /// as opened it.
    fn raw_string(&mut self) -> SpannedToken {
        let mut hashes = 0;
        while self.peek() == b'#' {
            self.advance();
            hashes += 1;
        }
        self.advance(); // opening `"`
        let body_start = self.current;
        loop {
            if self.is_at_end() {
                return self.make_spanned(Token::Error("Unterminated raw string".to_string()));
            }
            if self.peek() == b'"' && (1..=hashes).all(|k| self.peek_at(k) == b'#') {
                // `r"""…"""`: design.md §3 gives a raw string no
                // triple-quoted form, and it would otherwise lex as the empty
                // `r""` and a plain string after it.
                if hashes == 0 && self.current == body_start && self.peek_at(1) == b'"' {
                    // Take the whole `r"""…"""`, so lexing goes on after it.
                    self.advance();
                    self.advance();
                    while !self.is_at_end()
                        && !(self.peek() == b'"'
                            && self.peek_at(1) == b'"'
                            && self.peek_at(2) == b'"')
                    {
                        if self.peek() == b'\n' {
                            self.line += 1;
                            self.column = 0;
                        }
                        self.consume_codepoint();
                    }
                    for _ in 0..3 {
                        if !self.is_at_end() {
                            self.advance();
                        }
                    }
                    return self.make_spanned(Token::Error(
                        "a raw string has no triple-quoted form (design.md §3 String \
                         literals): write `r\"...\"`, which may span lines, or `\"\"\"...\"\"\"` \
                         for a dedented multi-line string with escapes"
                            .to_string(),
                    ));
                }
                let value = self.slice_text(body_start, self.current).to_string();
                self.advance(); // closing `"`
                for _ in 0..hashes {
                    self.advance();
                }
                return self.make_spanned(Token::StringLiteral(value));
            }
            if self.peek() == b'\n' {
                self.line += 1;
                self.column = 0;
            }
            self.consume_codepoint();
        }
    }

    fn char_literal(&mut self) -> SpannedToken {
        if self.is_at_end() {
            return self.make_spanned(Token::Error("Unterminated character literal".to_string()));
        }

        // An empty character is not empty text. Keep the existing raw
        // apostrophe (`'''`) character spelling and loop labels unchanged.
        if self.peek() == b'\'' && self.peek_at(1) != b'\'' {
            self.advance();
            return self.make_spanned(Token::Error(
                "empty character literal: use `\"\"` for empty text".to_string(),
            ));
        }

        // `'outer` — a loop / block label (design review 2026-10-07 § 5): a
        // quote, an identifier, and NO closing quote. `'a'` is still the char.
        if is_alpha(self.peek()) {
            let mut len = 1;
            while is_alpha(self.peek_at(len)) || is_digit(self.peek_at(len)) {
                len += 1;
            }
            if self.peek_at(len) != b'\'' {
                let name_start = self.current;
                for _ in 0..len {
                    self.advance();
                }
                let name = self.slice_text(name_start, self.current).to_string();
                return self.make_spanned(Token::Label(name));
            }
        }

        let ch = if self.peek() == b'\\' {
            self.advance(); // consume backslash
            if self.is_at_end() {
                return self
                    .make_spanned(Token::Error("Unterminated character literal".to_string()));
            }
            // Escape selectors are ASCII; peek to dispatch, then consume.
            match self.peek() {
                b'n' => {
                    self.advance();
                    '\n'
                }
                b't' => {
                    self.advance();
                    '\t'
                }
                b'r' => {
                    self.advance();
                    '\r'
                }
                b'\\' => {
                    self.advance();
                    '\\'
                }
                b'\'' => {
                    self.advance();
                    '\''
                }
                // design.md §3: the text-literal escapes, `\"` included.
                b'"' => {
                    self.advance();
                    '"'
                }
                b'0' => {
                    self.advance();
                    '\0'
                }
                b'u' => {
                    self.advance();
                    // Unicode escape: \u{XXXX}
                    match self.parse_unicode_escape() {
                        Ok(c) => c,
                        Err(msg) => return self.make_spanned(Token::Error(msg)),
                    }
                }
                b'x' => {
                    self.advance();
                    match self.text_hex_escape() {
                        Ok(c) => c,
                        Err(msg) => return self.make_spanned(Token::Error(msg)),
                    }
                }
                _ => {
                    let other = self.consume_codepoint();
                    return self.make_spanned(Token::Error(format!(
                        "Unknown escape sequence in character literal: \\{other}"
                    )));
                }
            }
        } else {
            self.consume_codepoint()
        };

        if self.is_at_end() || self.peek() != b'\'' {
            return self.make_spanned(Token::Error("Unterminated character literal".to_string()));
        }
        self.advance(); // closing quote
        self.make_spanned(Token::CharLiteral(ch))
    }

    /// `b'X'` byte char literal. The leading `b'` has already been
    /// consumed. Per design.md § Byte and Byte-String Literals: payload
    /// is one ASCII byte (or one `\xHH` / simple escape). `\u{...}` is
    /// rejected with a specced diagnostic; multi-byte UTF-8 in the body
    /// is rejected (non-ASCII codepoints have no valid `u8`
    /// representation).
    /// Lex a `b"..."` byte-string body; the opening `b"` is already
    /// consumed. Returns [`Token::ByteStringLiteral`] carrying the
    /// escape-resolved bytes, which the parser turns into the `Array[u8, N]`
    /// literal `[b'h', b'e', …]` (B-2026-08-20-37).
    ///
    /// The escape table is deliberately the SAME set `byte_char_literal`
    /// accepts — design.md § Byte and Byte-String Literals gives one table
    /// for both forms, so `\n`, `\t`, `\r`, `\0`, `\\`, `\'`, `\"` and
    /// `\xHH` mean the same byte in either, and `\u{...}` is refused in
    /// both with the same wording. A raw byte >= 0x80 is rejected rather
    /// than silently UTF-8 encoded: the literal's length is part of its
    /// TYPE, so a two-byte codepoint would silently change `N`.
    fn byte_string_literal(&mut self) -> SpannedToken {
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            if self.is_at_end() {
                return self
                    .make_spanned(Token::Error("Unterminated byte string literal".to_string()));
            }
            match self.peek() {
                b'"' => {
                    self.advance(); // closing quote
                    return self.make_spanned(Token::ByteStringLiteral(bytes));
                }
                b'\\' => {
                    self.advance(); // consume backslash
                    if self.is_at_end() {
                        return self.make_spanned(Token::Error(
                            "Unterminated byte string literal".to_string(),
                        ));
                    }
                    let b = match self.peek() {
                        b'n' => {
                            self.advance();
                            b'\n'
                        }
                        b't' => {
                            self.advance();
                            b'\t'
                        }
                        b'r' => {
                            self.advance();
                            b'\r'
                        }
                        b'0' => {
                            self.advance();
                            0
                        }
                        b'\\' => {
                            self.advance();
                            b'\\'
                        }
                        b'\'' => {
                            self.advance();
                            b'\''
                        }
                        b'"' => {
                            self.advance();
                            b'"'
                        }
                        b'x' => {
                            self.advance();
                            match self.parse_hex_byte_escape() {
                                Ok(v) => v,
                                Err(msg) => return self.literal_error(msg),
                            }
                        }
                        b'u' => {
                            // Same refusal as the byte-CHAR form, verbatim.
                            self.advance();
                            if self.peek() == b'{' {
                                self.advance();
                                while !self.is_at_end()
                                    && self.peek() != b'}'
                                    && self.peek() != b'"'
                                {
                                    self.advance();
                                }
                                if self.peek() == b'}' {
                                    self.advance();
                                }
                            }
                            // Eat the closing quote so the next token starts
                            // cleanly — the byte-CHAR form does this and the
                            // comment above claimed parity with it, but the
                            // step was missing, so the `"` was left to open a
                            // stray string and cascade. Caught by the
                            // self-host lexer oracle once the Kāra port (which
                            // had it) could finally be compared
                            // (B-2026-08-21-17).
                            if self.peek() == b'"' {
                                self.advance();
                            }
                            return self.make_spanned(Token::Error(
                                "Unicode escapes are not permitted in byte literals; use \\xFF for byte 0xFF."
                                    .to_string(),
                            ));
                        }
                        _ => {
                            let other = self.consume_codepoint();
                            return self.literal_error(format!(
                                "Unknown escape sequence in byte literal: \\{other}"
                            ));
                        }
                    };
                    bytes.push(b);
                }
                b'\n' => {
                    return self.make_spanned(Token::Error(
                        "Unterminated byte string literal: a raw newline is not permitted; use \\n"
                            .to_string(),
                    ));
                }
                b if b >= 0x80 => {
                    let other = self.consume_codepoint();
                    return self.literal_error(format!(
                        "non-ASCII character `{other}` in byte string literal — use \\xHH for byte values above 0x7F"
                    ));
                }
                b => {
                    self.advance();
                    bytes.push(b);
                }
            }
        }
    }

    fn byte_char_literal(&mut self) -> SpannedToken {
        if self.is_at_end() {
            return self.make_spanned(Token::Error("Unterminated byte literal".to_string()));
        }
        // Empty body `b''` is rejected here — closing quote with no payload.
        if self.peek() == b'\'' {
            self.advance();
            return self.make_spanned(Token::Error(
                "empty byte literal: `b''` must contain exactly one byte".to_string(),
            ));
        }

        let byte: u8 = if self.peek() == b'\\' {
            self.advance(); // consume backslash
            if self.is_at_end() {
                return self.make_spanned(Token::Error("Unterminated byte literal".to_string()));
            }
            match self.peek() {
                b'n' => {
                    self.advance();
                    b'\n'
                }
                b't' => {
                    self.advance();
                    b'\t'
                }
                b'r' => {
                    self.advance();
                    b'\r'
                }
                b'\\' => {
                    self.advance();
                    b'\\'
                }
                b'\'' => {
                    self.advance();
                    b'\''
                }
                b'"' => {
                    self.advance();
                    b'"'
                }
                b'0' => {
                    self.advance();
                    0
                }
                b'x' => {
                    self.advance();
                    match self.parse_hex_byte_escape() {
                        Ok(b) => b,
                        Err(msg) => return self.make_spanned(Token::Error(msg)),
                    }
                }
                b'u' => {
                    // `\u{...}` is the canonical "use \xHH instead" footgun
                    // — emit the design-specced diagnostic verbatim. Consume
                    // up through the closing quote (or the `}` if present)
                    // so the error recovery doesn't cascade. The user-facing
                    // wording lives in design.md § Byte and Byte-String
                    // Literals.
                    self.advance(); // consume the `u`
                                    // Consume `{...}` greedily if present.
                    if self.peek() == b'{' {
                        self.advance();
                        while !self.is_at_end() && self.peek() != b'}' && self.peek() != b'\'' {
                            self.advance();
                        }
                        if self.peek() == b'}' {
                            self.advance();
                        }
                    }
                    // Eat the closing quote if present so the next token starts cleanly.
                    if self.peek() == b'\'' {
                        self.advance();
                    }
                    return self.make_spanned(Token::Error(
                        "Unicode escapes are not permitted in byte literals; use \\xFF for byte 0xFF.".to_string(),
                    ));
                }
                _ => {
                    let other = self.consume_codepoint();
                    return self.make_spanned(Token::Error(format!(
                        "Unknown escape sequence in byte literal: \\{other}"
                    )));
                }
            }
        } else {
            // Direct byte: must be ASCII and not a control char or quote.
            let b = self.peek();
            if b >= 0x80 {
                // Multi-byte UTF-8 codepoint — consume it (so the diagnostic
                // spans the whole non-ASCII sequence) and emit the specced
                // E_NON_ASCII_IN_BYTE_LITERAL error.
                let other = self.consume_codepoint();
                // Eat the trailing `'` if present so error recovery is clean.
                if self.peek() == b'\'' {
                    self.advance();
                }
                return self.make_spanned(Token::Error(format!(
                    "non-ASCII character `{other}` in byte literal — byte literals must be a single ASCII byte; use \\xHH for byte values"
                )));
            }
            self.advance();
            b
        };

        if self.is_at_end() {
            return self.make_spanned(Token::Error("Unterminated byte literal".to_string()));
        }
        if self.peek() != b'\'' {
            // Multi-byte non-escape body — `b'AB'` etc.
            return self.make_spanned(Token::Error(
                "byte literal must contain exactly one byte".to_string(),
            ));
        }
        self.advance(); // closing quote
        self.make_spanned(Token::ByteLiteral(byte))
    }

    /// `"""` block (`f"""` when `interpolated`); the opening quotes are
    /// consumed. Swift's rules (design review 2026-10-07 § 5): the opening
    /// quotes end their line, the closing `"""` sits on a line of its own,
    /// and that line's indentation is removed from every line of the body.
    /// Escapes are processed after the indentation is removed. The newline
    /// before the closing line is not part of the value.
    fn triple_string(&mut self, interpolated: bool) -> SpannedToken {
        let layout = match self.triple_layout() {
            Ok(layout) => layout,
            Err((msg, resume_at)) => {
                self.skip_to(resume_at);
                return self.make_spanned(Token::Error(msg));
            }
        };
        // The newline after the opening quotes. (Line bookkeeping first, then
        // the advance, so the column is 1-based like every other newline here.)
        if self.peek() == b'\r' {
            self.advance();
        }
        self.line += 1;
        self.column = 0;
        self.advance();
        self.skip_indent(layout.indent);
        let token = if interpolated {
            match self.interpolation_parts(Some(&layout)) {
                Ok(parts) => Token::InterpolatedStringLiteral(parts),
                Err(msg) => Token::Error(msg),
            }
        } else {
            let mut value = String::new();
            let mut failed = None;
            while self.current < layout.body_end {
                if self.at_crlf() {
                    self.advance();
                } else if self.peek() == b'\n' {
                    value.push('\n');
                    self.line += 1;
                    self.column = 0;
                    self.advance();
                    self.skip_indent(layout.indent);
                } else if self.peek() == b'\\' {
                    match self.string_escape() {
                        Ok(c) => value.push(c),
                        Err(msg) => {
                            failed = Some(msg);
                            break;
                        }
                    }
                } else {
                    value.push(self.consume_codepoint());
                }
            }
            match failed {
                Some(msg) => Token::Error(msg),
                None => Token::StringLiteral(value),
            }
        };
        self.skip_to(layout.close_end);
        self.make_spanned(token)
    }

    /// Find where a `"""` body ends and how deep its closing line is
    /// indented, without moving the cursor (which sits just past the opening
    /// quotes). An error carries the offset to resume lexing at.
    fn triple_layout(&self) -> Result<TripleLayout, (String, usize)> {
        let src = self.source;
        let open = self.current;
        let eof = src.len();
        let line_end = |from: usize| {
            src[from..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(eof, |i| from + i)
        };
        let lead_ws = |from: usize| {
            src[from..]
                .iter()
                .take_while(|&&b| b == b' ' || b == b'\t')
                .count()
        };
        // A CRLF file ends the opening line with `\r\n`; the `\r` belongs to
        // the line break, here and on every line of the body.
        let open = if src[open..].starts_with(b"\r\n") {
            open + 1
        } else {
            open
        };
        if src.get(open) != Some(&b'\n') {
            let resume = line_end(open);
            return Err((
                "a `\"\"\"` string starts on the line after its opening quotes; \
                 put a line break right after `\"\"\"`"
                    .to_string(),
                resume,
            ));
        }
        let body_start = open + 1;
        let mut line = body_start;
        let (close_line, indent) = loop {
            if line >= eof {
                return Err(("Unterminated multi-line string".to_string(), eof));
            }
            let ws = lead_ws(line);
            if src[line + ws..].starts_with(b"\"\"\"") {
                break (line, ws);
            }
            line = line_end(line) + 1;
        };
        let indent_bytes = &src[close_line..close_line + indent];
        let close_end = close_line + indent + 3;
        let mut line = body_start;
        while line < close_line {
            let end = line_end(line);
            let ws = lead_ws(line);
            let blank = line + ws == end || (line + ws + 1 == end && src[line + ws] == b'\r');
            if !blank && !src[line..end].starts_with(indent_bytes) {
                return Err((
                    "a line of a `\"\"\"` string is indented less than its closing \
                     `\"\"\"`; indent it at least as far as the closing quotes"
                        .to_string(),
                    close_end,
                ));
            }
            line = end + 1;
        }
        let body_end = if close_line == body_start {
            body_start
        } else if close_line >= body_start + 2 && src[close_line - 2] == b'\r' {
            close_line - 2
        } else {
            close_line - 1
        };
        Ok(TripleLayout {
            body_end,
            indent,
            close_end,
        })
    }

    /// At the `\r` of a `\r\n` line break: a `"""` body's line breaks are
    /// `\n` in the value whatever the file's line endings are.
    fn at_crlf(&self) -> bool {
        self.source[self.current..].starts_with(b"\r\n")
    }

    /// Skip up to `indent` leading spaces/tabs at the start of a `"""` line
    /// (fewer only on a whitespace-only line, which becomes empty).
    fn skip_indent(&mut self, indent: usize) {
        let mut n = 0;
        while n < indent && (self.peek() == b' ' || self.peek() == b'\t') {
            self.advance();
            n += 1;
        }
    }

    /// Advance to `offset`, keeping the line count right across newlines.
    fn skip_to(&mut self, offset: usize) {
        while self.current < offset && !self.is_at_end() {
            if self.peek() == b'\n' {
                self.line += 1;
                self.column = 0;
            }
            self.consume_codepoint();
        }
    }

    fn interpolated_string(&mut self) -> SpannedToken {
        let parts = match self.interpolation_parts(None) {
            Ok(parts) => parts,
            Err(msg) => {
                let escaped = msg == ESCAPED_QUOTE_IN_HOLE;
                let mut t = self.literal_error(msg);
                let fixed = self
                    .source_str
                    .get(self.start..self.current)
                    .filter(|_| escaped)
                    .and_then(unescape_hole_quotes);
                if let (Token::Error(message), Some(fixed)) = (&t.token, fixed) {
                    t.token = Token::ErrorWithFix {
                        message: message.clone(),
                        fixed,
                    };
                }
                return t;
            }
        };
        if self.is_at_end() {
            return self.make_spanned(Token::Error("Unterminated interpolated string".to_string()));
        }
        self.advance(); // closing quote
        self.make_spanned(Token::InterpolatedStringLiteral(parts))
    }

    /// The body of an f-string, as text and `{expr}` parts. For `f"..."`
    /// (`layout` is `None`) it stops at the closing `"`, unconsumed; for an
    /// `f"""` block it stops at the end of the body and removes the closing
    /// line's indentation after each newline. `{{` and `}}` are literal braces.
    fn interpolation_parts(
        &mut self,
        layout: Option<&TripleLayout>,
    ) -> Result<Vec<crate::token::InterpolationPart>, String> {
        use crate::token::InterpolationPart;
        let mut parts = Vec::new();
        let mut current_text = String::new();

        loop {
            let done = match layout {
                Some(l) => self.current >= l.body_end,
                None => self.peek() == b'"' || self.is_at_end(),
            };
            if done {
                break;
            }
            if layout.is_some() && self.at_crlf() {
                self.advance();
                continue;
            }
            if self.peek() == b'\n' {
                if let Some(l) = layout {
                    current_text.push('\n');
                    self.line += 1;
                    self.column = 0;
                    self.advance();
                    self.skip_indent(l.indent);
                    continue;
                }
                self.line += 1;
                self.column = 0;
            }

            if self.peek() == b'{' && self.peek_next() == b'{' {
                self.advance();
                self.advance();
                current_text.push('{');
            } else if self.peek() == b'}' {
                if self.peek_next() != b'}' {
                    return Err(
                        "unmatched `}` in an f-string; a literal brace is written `}}`".to_string(),
                    );
                }
                self.advance();
                self.advance();
                current_text.push('}');
            } else if self.peek() == b'{' {
                if !current_text.is_empty() {
                    parts.push(InterpolationPart::Text(current_text.clone()));
                    current_text.clear();
                }
                self.advance(); // consume '{'
                                // Absolute source position of the expression's first byte. After
                                // consuming `{`, `current`/`line`/`column` point at `raw`'s first
                                // char (1-indexed line/column). `expr_text` is a verbatim copy from
                                // here to the matching `}`, so byte i of `raw` maps to source
                                // offset `expr_start + i`. The parser uses these to rebase the
                                // re-parsed sub-expression's spans to absolute coordinates: the
                                // offset fixes the SpanKey collision (B-2026-06-09-1), the
                                // line/column fix diagnostics that point into the hole
                                // (B-2026-06-09-1a).
                let expr_start = self.current;
                let expr_line = self.line;
                let expr_column = self.column;
                let mut expr_text = String::new();
                let mut brace_depth = 1;
                // String-aware brace matching: a `{` / `}` inside a string or char
                // literal nested in the interpolation must NOT change the brace
                // depth — `f"{ m["a}b"] }"`'s `}` in `"a}b"` closes nothing, and a
                // brace-only counter truncates the expression there. `in_lit` holds
                // the open delimiter (`"` or `'`) while inside such a literal.
                // `expr_text` stays a byte-for-byte verbatim copy of the source
                // slice — the B-2026-06-09-1 span rebasing relies on
                // `byte i of expr_text == source offset expr_start + i` — so every
                // branch still copies the raw bytes; string-awareness only gates the
                // brace counting and the nested-quote handling.
                let mut in_lit: Option<u8> = None;
                while brace_depth > 0 && !self.is_at_end() {
                    let c = self.peek();
                    if let Some(q) = in_lit {
                        if c == b'\\' {
                            // Copy the backslash and its escaped char as a pair so a
                            // `\"` / `\'` inside the literal does not close it. Both
                            // bytes are copied verbatim; nothing is interpreted here.
                            expr_text.push(self.consume_codepoint());
                            if !self.is_at_end() {
                                if self.peek() == b'\n' {
                                    self.line += 1;
                                    self.column = 0;
                                }
                                expr_text.push(self.consume_codepoint());
                            }
                            continue;
                        }
                        if c == q {
                            in_lit = None;
                        }
                    } else if c == b'{' {
                        brace_depth += 1;
                    } else if c == b'}' {
                        brace_depth -= 1;
                        if brace_depth == 0 {
                            self.advance(); // consume '}'
                            break;
                        }
                    } else if c == b'"' || c == b'\'' {
                        in_lit = Some(c);
                    } else if c == b'\\' {
                        // A backslash in *expression* position (outside any nested
                        // literal) is the invalid escaped-quote case
                        // (`f"{ id(\"hi\") }"`): expression context wants plain
                        // quotes. Previously copied verbatim, then silently emitted
                        // as literal text (the `\` fails to re-parse) — wrong output,
                        // no error. Emit a clear diagnostic instead.
                        return Err(ESCAPED_QUOTE_IN_HOLE.to_string());
                    }
                    if c == b'\n' {
                        self.line += 1;
                        self.column = 0;
                    }
                    expr_text.push(self.consume_codepoint());
                }
                parts.push(InterpolationPart::Expr {
                    raw: expr_text,
                    offset: expr_start,
                    line: expr_line,
                    column: expr_column,
                });
            } else if self.peek() == b'\\' {
                current_text.push(self.string_escape()?);
            } else {
                current_text.push(self.consume_codepoint());
            }
        }

        if !current_text.is_empty() {
            parts.push(InterpolationPart::Text(current_text));
        }
        Ok(parts)
    }

    /// Raw-identifier escape `r#NAME` (design.md § Raw Identifiers). On entry
    /// the leading `r` has been consumed and `self.peek()` is `#`. The keyword
    /// table is bypassed entirely so reserved-for-future-use words can flow
    /// through as ordinary identifiers; structural markers (`self`, `Self`, `_`,
    /// `super`, `crate`, `mod`, `pub`, `priv`, `private`, `mut`, `ref`, `own`)
    /// remain unescapable and are rejected here.
    fn raw_identifier(&mut self) -> SpannedToken {
        self.advance(); // consume `#`
        let name_start = self.current;
        while is_alpha(self.peek()) || is_digit(self.peek()) {
            self.advance();
        }
        let name = self.slice_text(name_start, self.current);
        // `UNESCAPABLE_MARKERS` is shared with the parser, which consults it
        // before suggesting `r#NAME` — a suggestion the lexer would reject is
        // worse than no suggestion (B-2026-09-02-30).
        if let Some(marker) = unescapable_marker_spelling(name) {
            return self.make_spanned(Token::RawIdentNotAllowed(marker));
        }
        self.make_spanned(Token::Identifier {
            name: name.to_string(),
            raw: true,
        })
    }

    /// Consume a quoted body whose opening quote `q` is at the cursor,
    /// through its closing quote or the end of the file; backslash escapes
    /// skip the byte after them unless `raw`. For an error token that takes
    /// the whole misprefixed literal, so lexing goes on after it.
    fn skip_quoted_body(&mut self, q: u8, raw: bool) {
        self.advance(); // opening quote
        while !self.is_at_end() && self.peek() != q {
            if self.peek() == b'\n' {
                self.line += 1;
                self.column = 0;
            }
            if !raw && self.peek() == b'\\' {
                self.advance();
                if self.is_at_end() {
                    break;
                }
                if self.peek() == b'\n' {
                    self.line += 1;
                    self.column = 0;
                }
            }
            self.consume_codepoint();
        }
        if !self.is_at_end() {
            self.advance(); // closing quote
        }
    }

    /// design.md §3 Prefixes: `f`, `r`, `b` and `c` do not combine (`rf`,
    /// `br`, `rb`, `cr`, ...), and the lexer reports a combination touching
    /// the quote with a focused error rather than lexing an identifier and a
    /// string. `c'x'` is refused the same way: a C `char` is a byte.
    fn misprefixed_literal(&mut self, text: &str) -> Option<SpannedToken> {
        let b = text.as_bytes();
        let combo = b.len() >= 2
            && b.iter().all(|c| b"frbc".contains(c))
            && (0..b.len()).all(|i| !b[i + 1..].contains(&b[i]));
        if combo && self.peek() == b'"' {
            let raw = b.contains(&b'r');
            self.skip_quoted_body(b'"', raw);
            return Some(self.make_spanned(Token::Error(format!(
                "`{text}\"...\"` is not a literal form: string prefixes do not combine \
                 in v1 (design.md §3 String literals); `f`, `r`, `b` and `c` each stand \
                 alone, so write one of them"
            ))));
        }
        let char_closes = match self.peek_at(1) {
            b'\\' => true,
            b'\'' | b'\n' | b'\0' => false,
            lead => {
                let w = utf8_byte_len(lead).unwrap_or(1);
                self.peek_at(1 + w) == b'\''
            }
        };
        if text == "c" && self.peek() == b'\'' && char_closes {
            self.skip_quoted_body(b'\'', false);
            return Some(
                self.make_spanned(Token::Error(
                    "there is no `c'...'` literal: a C `char` is a byte, so write `b'A'` \
                 (design.md §3 C-string literals)"
                        .to_string(),
                )),
            );
        }
        None
    }

    fn identifier(&mut self) -> SpannedToken {
        let mut non_ascii_seen: Option<char> = None;
        loop {
            if is_alpha(self.peek()) || is_digit(self.peek()) {
                self.advance();
                continue;
            }
            if let Some(nc) = self.try_consume_non_ascii_ident_continue() {
                if non_ascii_seen.is_none() {
                    non_ascii_seen = Some(nc);
                }
                continue;
            }
            break;
        }

        if let Some(nc) = non_ascii_seen {
            return self.make_spanned(Token::Error(format!(
                "non-ASCII identifier (containing '{nc}') is deferred to a future edition (docs/deferred.md § Non-ASCII Identifiers); identifiers must be ASCII in 0.8"
            )));
        }

        if matches!(self.peek(), b'"' | b'\'') {
            let text = self.token_text().to_string();
            if let Some(err) = self.misprefixed_literal(&text) {
                return err;
            }
        }

        let text = self.token_text();
        let token = match text {
            // Declarations
            "fn" => Token::Fn,
            "struct" => Token::Struct,
            "enum" => Token::Enum,
            "trait" => Token::Trait,
            "impl" => Token::Impl,
            "import" => Token::Import,
            "const" => Token::Const,
            "type" => Token::Type,
            // Visibility
            "pub" => Token::Pub,
            "private" => Token::Private,
            // Control flow
            "if" => Token::If,
            "else" => Token::Else,
            "match" => Token::Match,
            "while" => Token::While,
            "for" => Token::For,
            "in" => Token::In,
            "loop" => Token::Loop,
            "return" => Token::Return,
            "break" => Token::Break,
            "continue" => Token::Continue,
            "defer" => Token::Defer,
            "errdefer" => Token::ErrDefer,
            "try" => Token::Try,
            "asm" => Token::Asm,
            "global_asm" => Token::GlobalAsm,
            // Bindings
            "let" => Token::Let,
            "mut" => Token::Mut,
            // Logical (keyword forms; `&&`/`||`/`!` are rejected by the parser)
            "and" => Token::And,
            "or" => Token::Or,
            "not" => Token::Not,
            // Ownership. `own`, like `distinct`, `shared`, `where`, `with` and
            // `effect`, is a contextual keyword (design.md § Keywords): it
            // lexes as an identifier and the parser reads it as a keyword only
            // where it introduces syntax.
            "ref" => Token::Ref,
            // Closure capture: `own |...|` is the explicit capture-by-value
            // prefix (see Rule 2½). `move` is reserved against the Rust idiom
            // and is rejected by the parser with a redirect to `own`.
            "move" => Token::Move,
            // Effects
            "yield" => Token::Yield,
            // Type system
            "as" => Token::As,
            "dyn" => Token::Dyn,
            // Contracts: `requires`, `ensures` and `invariant` are not
            // keywords in v1 (design.md §3); the parser reads them as
            // contextual words where a contract can start, so they stay
            // usable as names (B-2026-11-06-18).
            // Safety
            "unsafe" => Token::Unsafe,
            "extern" => Token::Extern,
            // Comptime — compile-time evaluation (see deferred.md § Comptime).
            "comptime" => Token::Comptime,
            // Literals
            "true" => Token::True,
            "false" => Token::False,
            // Other
            "self" => Token::SelfValue,
            "Self" => Token::SelfType,
            // Underscore as identifier
            "_" => Token::Underscore,
            // `f16` / `bf16` are ordinary type-name identifiers (like `f32` /
            // `f64`), resolved to `Type::Float(FloatSize::{F16,BF16})` by the
            // typechecker's builtin-type lowering. They fall through to the
            // identifier arm below.
            // Reserved-for-future-use keywords — see design.md § Reserved-for-Future-Use
            // Keywords, and `token::RESERVED_FUTURE_KEYWORDS` for the list itself.
            //
            // These carry their spelling as a keyword token rather than a lexer
            // `Error`, so the parser reports them through the same `E0003` path
            // as an active keyword instead of printing the internal token
            // (B-2026-09-02-29). The wording still distinguishes the two — a
            // future-reserved word is not a v1 feature at all — but it now
            // arrives as a diagnostic rather than as a `Debug` rendering.
            // Spelled out rather than routed through a lookup over
            // `RESERVED_FUTURE_KEYWORDS`: this `match` runs for every
            // identifier in the source, and rustc compiles the literal arms to
            // a length/prefix switch, where a slice scan would add up to twelve
            // string comparisons per identifier on the lexer's hot path.
            // `tests/lexer.rs::test_v60_reserved_for_future_use_keywords`
            // iterates the constant and asserts each entry lands here, so the
            // two cannot drift apart silently.
            "async" => Token::ReservedFuture("async"),
            "await" => Token::ReservedFuture("await"),
            "become" => Token::ReservedFuture("become"),
            "box" => Token::ReservedFuture("box"),
            "do" => Token::ReservedFuture("do"),
            "final" => Token::ReservedFuture("final"),
            "gen" => Token::ReservedFuture("gen"),
            "override" => Token::ReservedFuture("override"),
            "priv" => Token::ReservedFuture("priv"),
            "pure" => Token::ReservedFuture("pure"),
            "typeof" => Token::ReservedFuture("typeof"),
            "virtual" => Token::ReservedFuture("virtual"),
            // Regular identifier
            _ => Token::Identifier {
                name: text.to_string(),
                raw: false,
            },
        };
        self.make_spanned(token)
    }

    // ── Whitespace and comments ───────────────────────────────

    fn skip_whitespace(&mut self) {
        loop {
            match self.peek() {
                b' ' | b'\r' | b'\t' => {
                    self.advance();
                }
                b'\n' => {
                    self.line += 1;
                    self.column = 0; // will be incremented by advance()
                    self.advance();
                }
                b'/' if self.peek_next() == b'/' => {
                    // Check for doc comment (`///`) or module-level doc
                    // comment (`//!`); either way, hand off to scan_token.
                    if self.current + 2 < self.source.len()
                        && (self.source[self.current + 2] == b'/'
                            || self.source[self.current + 2] == b'!')
                    {
                        break;
                    }
                    // Regular line comment
                    while self.peek() != b'\n' && !self.is_at_end() {
                        self.advance();
                    }
                }
                b'/' if self.peek_next() == b'*' => {
                    // Block comment (with nesting)
                    let opened = (self.current, self.line, self.column);
                    self.advance(); // consume '/'
                    self.advance(); // consume '*'
                    let mut depth = 1;
                    while depth > 0 && !self.is_at_end() {
                        if self.peek() == b'/' && self.peek_next() == b'*' {
                            self.advance();
                            self.advance();
                            depth += 1;
                        } else if self.peek() == b'*' && self.peek_next() == b'/' {
                            self.advance();
                            self.advance();
                            depth -= 1;
                        } else {
                            if self.peek() == b'\n' {
                                self.line += 1;
                                self.column = 0;
                            }
                            self.advance();
                        }
                    }
                    if depth > 0 {
                        self.unterminated_comment = Some(opened);
                    }
                }
                _ => break,
            }
        }
    }

    // ── Non-ASCII recovery ────────────────────────────────────

    /// Dispatched from `next_token` when the leading byte is `>= 0x80`. The
    /// lead byte was already consumed (and `column` advanced by 1); we read
    /// the remaining UTF-8 continuation bytes without further column bumps so
    /// the span advances by one *codepoint*, not one byte. A letter-class
    /// codepoint then enters the would-be-identifier recovery path so the
    /// diagnostic spans the full token (e.g. all of `αβγ`) rather than firing
    /// once per codepoint.
    fn non_ascii_at_lead(&mut self, lead: u8) -> SpannedToken {
        let len = utf8_byte_len(lead).unwrap_or(1);
        for _ in 1..len {
            if self.current < self.source.len() {
                self.current += 1;
            }
        }
        let cp = std::str::from_utf8(&self.source[self.start..self.current])
            .ok()
            .and_then(|s| s.chars().next())
            .unwrap_or('\u{FFFD}');
        if cp.is_alphabetic() || cp == '_' {
            loop {
                if is_alpha(self.peek()) || is_digit(self.peek()) {
                    self.advance();
                    continue;
                }
                if self.try_consume_non_ascii_ident_continue().is_some() {
                    continue;
                }
                break;
            }
            self.make_spanned(Token::Error(format!(
                "non-ASCII identifier (containing '{cp}') is deferred to a future edition (docs/deferred.md § Non-ASCII Identifiers); identifiers must be ASCII in 0.8"
            )))
        } else {
            self.make_spanned(Token::Error(format!("Unexpected character: '{cp}'")))
        }
    }

    /// Consume the next codepoint (1–4 UTF-8 bytes) and return it. ASCII bytes
    /// advance via the normal `advance()` path; multi-byte sequences advance
    /// `current` by their byte length but `column` by exactly one (codepoint).
    /// Invalid UTF-8 falls back to U+FFFD with a single-byte advance — source
    /// is already validated UTF-8 at the lib boundary, so this is a defensive
    /// fallback rather than a normal path. Used by string / char / multi-string
    /// / interpolated-string body lexers so non-ASCII codepoints land in the
    /// resulting `String` as one `char`, not a sequence of misinterpreted bytes.
    fn consume_codepoint(&mut self) -> char {
        let lead = self.peek();
        if lead < 0x80 {
            return self.advance() as char;
        }
        let len = utf8_byte_len(lead).unwrap_or(1);
        let end = (self.current + len).min(self.source.len());
        let cp = std::str::from_utf8(&self.source[self.current..end])
            .ok()
            .and_then(|s| s.chars().next())
            .unwrap_or('\u{FFFD}');
        self.current = end;
        self.column += 1;
        cp
    }

    /// If the byte at `current` starts a valid UTF-8 sequence whose codepoint
    /// is identifier-continue-class (Unicode letter, numeric, or `_`), consume
    /// the full sequence (advancing `column` by 1 per codepoint, not per byte)
    /// and return the codepoint. Otherwise leave the cursor untouched and
    /// return `None`.
    fn try_consume_non_ascii_ident_continue(&mut self) -> Option<char> {
        let lead = self.peek();
        if lead < 0x80 {
            return None;
        }
        let len = utf8_byte_len(lead)?;
        if self.current + len > self.source.len() {
            return None;
        }
        let s = std::str::from_utf8(&self.source[self.current..self.current + len]).ok()?;
        let c = s.chars().next()?;
        if c.is_alphabetic() || c.is_numeric() || c == '_' {
            self.current += len;
            self.column += 1;
            Some(c)
        } else {
            None
        }
    }

    // ── Low-level character operations ────────────────────────

    fn advance(&mut self) -> u8 {
        let c = self.source[self.current];
        self.current += 1;
        self.column += 1;
        c
    }

    fn peek(&self) -> u8 {
        if self.is_at_end() {
            b'\0'
        } else {
            self.source[self.current]
        }
    }

    fn peek_next(&self) -> u8 {
        if self.current + 1 >= self.source.len() {
            b'\0'
        } else {
            self.source[self.current + 1]
        }
    }

    fn peek_at(&self, offset: usize) -> u8 {
        let pos = self.current + offset;
        if pos >= self.source.len() {
            b'\0'
        } else {
            self.source[pos]
        }
    }

    fn match_char(&mut self, expected: u8) -> bool {
        if self.is_at_end() || self.source[self.current] != expected {
            false
        } else {
            self.current += 1;
            self.column += 1;
            true
        }
    }

    fn is_at_end(&self) -> bool {
        self.current >= self.source.len()
    }

    /// Panic-free text slice of `source[start..end]`. The scanning loops keep
    /// both offsets on UTF-8 boundaries (they stop only on ASCII bytes), so
    /// the fallback is unreachable today — `debug_assert` catches a future
    /// edit that breaks the invariant in tests, while release builds degrade
    /// to an empty slice instead of aborting the compiler on user input.
    fn slice_text(&self, start: usize, end: usize) -> &'a str {
        match self.source_str.get(start..end) {
            Some(s) => s,
            None => {
                debug_assert!(false, "lexer slice {start}..{end} splits a UTF-8 codepoint");
                ""
            }
        }
    }

    fn token_text(&self) -> &str {
        self.slice_text(self.start, self.current)
    }

    fn make_spanned(&self, token: Token) -> SpannedToken {
        SpannedToken {
            token,
            span: Span {
                line: self.start_line,
                column: self.start_column,
                offset: self.start,
                length: self.current - self.start,
            },
        }
    }
}

/// Where a `"""` body ends (the offset of the newline before the closing
/// line, which is not part of the value), how many bytes of indentation each
/// line drops, and the offset just past the closing quotes.
struct TripleLayout {
    body_end: usize,
    indent: usize,
    close_end: usize,
}

/// Whether the float literal `v` rounds to infinity in the type its
/// suffix names (`f64` without one).
pub(crate) fn float_literal_overflows(v: f64, suffix: Option<FloatSuffix>) -> bool {
    match suffix {
        Some(FloatSuffix::F32) => (v as f32).is_infinite(),
        // (2 - 2^-11) * 2^15 and (2 - 2^-8) * 2^127: the midpoints past each
        // type's largest finite value, from which round-to-nearest gives inf.
        Some(FloatSuffix::F16) => v.abs() >= 65520.0,
        Some(FloatSuffix::BF16) => v.abs() >= 3.396_177_529_230_4e38,
        _ => v.is_infinite(),
    }
}

fn is_alpha(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_digit(c: u8) -> bool {
    c.is_ascii_digit()
}

fn is_bin_digit(c: u8) -> bool {
    c == b'0' || c == b'1'
}

fn is_oct_digit(c: u8) -> bool {
    (b'0'..=b'7').contains(&c)
}

/// A number's text with design.md §3's digit rules applied: a `_` stands
/// only between two digits (or between the last digit and a type suffix,
/// `1_i64`), and a point is followed by a digit (`1.e5` is `1.0e5`).
/// `prefix` bytes (`0x`) open `text`, its digits end at `body_end`, and a
/// suffix may follow. `None` when the text already keeps both rules.
fn digits_fixed(
    text: &str,
    prefix: usize,
    body_end: usize,
    digit: fn(u8) -> bool,
) -> Option<String> {
    let b = text.as_bytes();
    let suffixed = body_end < b.len();
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..prefix]);
    for i in prefix..body_end {
        let c = b[i];
        if c == b'_' {
            let before = i > prefix && digit(b[i - 1]);
            let after = i + 1 < body_end && digit(b[i + 1]);
            let at_suffix = i + 1 == body_end && suffixed;
            if !(before && (after || at_suffix)) {
                continue;
            }
        }
        out.push(c as char);
        if c == b'.' && i + 1 < body_end && !digit(b[i + 1]) {
            out.push('0');
        }
    }
    out.push_str(&text[body_end..]);
    (out != text).then_some(out)
}

fn is_hex_digit(c: u8) -> bool {
    c.is_ascii_hexdigit()
}

/// True if `c` can follow the `e`/`E` in a float exponent:
/// a digit, `+`, or `-`.
fn is_exp_start(c: u8) -> bool {
    is_digit(c) || c == b'+' || c == b'-'
}

/// UTF-8 byte length implied by a lead byte, or `None` for an invalid lead.
/// Used by the non-ASCII recovery path so the lexer can advance by whole
/// codepoints rather than emitting one diagnostic per UTF-8 continuation byte.
fn utf8_byte_len(lead: u8) -> Option<usize> {
    if lead < 0x80 {
        Some(1)
    } else if lead & 0xE0 == 0xC0 {
        Some(2)
    } else if lead & 0xF0 == 0xE0 {
        Some(3)
    } else if lead & 0xF8 == 0xF0 {
        Some(4)
    } else {
        None
    }
}

// ── Identifier case-class ─────────────────────────────────────────

/// The three case classes defined by `design.md § Identifiers and Naming`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentClass {
    /// PascalCase or single uppercase letter. Used for types.
    Type,
    /// ALL_CAPS (all alphabetic chars uppercase). Used for module-level constants.
    Const,
    /// snake_case or `_`-prefixed. Used for functions, params, fields, etc.
    Value,
}

/// One uppercase ASCII letter, `N`: by the table a Type-class name, but
/// after `const` a constant's (design.md §3 CN-7: a `const` item, a block
/// `const` and a const generic parameter may each have such a name).
pub fn is_one_letter_const(name: &str) -> bool {
    name.len() == 1 && name.bytes().all(|b| b.is_ascii_uppercase())
}

/// Classify an identifier by its case pattern. The rules follow CN-1 through
/// CN-7 in `design.md § Identifiers and Naming`:
///
/// - Leading `_` characters are stripped before classifying (CN-5).
/// - After stripping, if the first alphabetic char is lowercase → Value.
/// - If the first alphabetic char is uppercase AND all alphabetic chars are
///   uppercase → Const.
/// - If the first alphabetic char is uppercase AND at least one subsequent
///   alphabetic char is lowercase, OR the stripped name is exactly one
///   alphabetic character → Type (covers CN-7 single-letter generics).
/// - Pure `_` / `__` / no alphabetic chars → Value.
pub fn classify_ident(name: &str) -> IdentClass {
    let stripped = name.trim_start_matches('_');
    classify_stripped(stripped)
}

fn classify_stripped(name: &str) -> IdentClass {
    let first_alpha = name.chars().find(|c| c.is_ascii_alphabetic());
    match first_alpha {
        None => IdentClass::Value,
        Some(c) if c.is_lowercase() => IdentClass::Value,
        Some(_) => {
            // First alphabetic char is uppercase.
            // Type-class: single letter (CN-7) OR at least one subsequent lowercase (PascalCase).
            // Const-class: all alphabetic chars uppercase (SCREAMING_SNAKE).
            let alpha_chars: Vec<char> = name.chars().filter(|c| c.is_ascii_alphabetic()).collect();
            if alpha_chars.len() == 1 || alpha_chars.iter().any(|c| c.is_lowercase()) {
                IdentClass::Type
            } else {
                IdentClass::Const
            }
        }
    }
}

/// Suggest a Type-class rename for `name` (convert to PascalCase).
pub fn suggest_type_name(name: &str) -> String {
    let stripped = name.trim_start_matches('_');
    if stripped.is_empty() {
        return "T".to_string();
    }
    // Split on underscores and capitalize each word.
    // Also split on transitions from lowercase to uppercase (already PascalCase fragments).
    let words = split_words(stripped);
    words
        .into_iter()
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                None => String::new(),
                Some(c) => c.to_uppercase().to_string() + &cs.as_str().to_lowercase(),
            }
        })
        .collect()
}

/// Suggest a Value-class rename for `name` (convert to snake_case).
pub fn suggest_value_name(name: &str) -> String {
    let stripped = name.trim_start_matches('_');
    if stripped.is_empty() {
        return "_value".to_string();
    }
    // Insert `_` before uppercase letters that follow lowercase ones, then lowercase all.
    let mut result = String::new();
    let mut prev_lower = false;
    for c in stripped.chars() {
        if c.is_uppercase() && prev_lower {
            result.push('_');
        }
        result.push(c.to_lowercase().next().unwrap_or(c));
        prev_lower = c.is_lowercase();
    }
    // Collapse sequences of underscores left by all-caps acronyms.
    result
}

/// Suggest a Const-class rename for `name` (convert to SCREAMING_SNAKE_CASE).
pub fn suggest_const_name(name: &str) -> String {
    let stripped = name.trim_start_matches('_');
    if stripped.is_empty() {
        return "CONST_VALUE".to_string();
    }
    let words = split_words(stripped);
    words
        .into_iter()
        .map(|w| w.to_uppercase())
        .collect::<Vec<_>>()
        .join("_")
}

/// Suggest a rename of `name` into `target`'s class, but only when the
/// suggestion is actually **usable** — i.e. it differs from `name` and really
/// does classify as `target`. Returns `None` when the case transform cannot
/// get there, so callers can drop the "consider renaming to `X`" clause rather
/// than emit advice that changes nothing.
///
/// B-2026-07-31-32. The raw `suggest_*_name` functions are pure case
/// transforms with no idea whether their output satisfies the rule that
/// prompted the diagnostic. For a name with exactly ONE letter that is
/// uppercase — `M`, `M2`, `M_2` — `suggest_const_name` is the IDENTITY
/// (uppercasing an already-uppercase letter), while `classify_ident` puts it
/// in Type-class by rule CN-7 (so `T` / `K` / `V` read as type parameters).
/// The result was `consider renaming to \`M\`` for a binding already named
/// `M`, and — because the resolver hangs a machine-applicable rename off the
/// same string — a NO-OP `karac fix` edit that reported "applied 1 fix(es)"
/// forever without changing a byte.
///
/// Checking `classify_ident(&s) == target` rather than merely `s != name` is
/// what makes this general: it also rejects a suggestion that changes the name
/// but still violates the rule (`_M` -> `M` is a different string and still
/// Type-class, which would have stalled one step later).
/// `name` with each acronym written as a word (design.md §3 CN-4):
/// `HTTPClient` is `HttpClient`, `IOError` is `IoError`, `PyJWS` is `PyJws`.
/// An acronym is a run of three or more capitals, less its last when a
/// lowercase letter follows (that capital begins the next word); two
/// capitals (`AVal`, `JValue`) read as a one-letter word and a word. `None`
/// when `name` has no such run.
pub fn acronyms_as_words(name: &str) -> Option<String> {
    let chars: Vec<char> = name.chars().collect();
    let (mut out, mut i, mut changed) = (String::with_capacity(name.len()), 0, false);
    while i < chars.len() {
        if !chars[i].is_ascii_uppercase() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_uppercase() {
            j += 1;
        }
        if j - i >= 3 {
            let end = if chars.get(j).is_some_and(|c| c.is_ascii_lowercase()) {
                j - 1
            } else {
                j
            };
            out.push(chars[i]);
            out.extend(chars[i + 1..end].iter().map(|c| c.to_ascii_lowercase()));
            out.extend(&chars[end..j]);
            changed = true;
        } else {
            out.extend(&chars[i..j]);
        }
        i = j;
    }
    changed.then_some(out)
}

pub fn suggest_name_for_class(name: &str, target: IdentClass) -> Option<String> {
    let suggestion = match target {
        IdentClass::Type => suggest_type_name(name),
        IdentClass::Value => suggest_value_name(name),
        IdentClass::Const => suggest_const_name(name),
    };
    if suggestion != name && classify_ident(&suggestion) == target {
        escape_if_keyword(suggestion)
    } else {
        None
    }
}

/// `name` as it must be written to name an identifier: `r#name` when it
/// spells a keyword (`r#Async` renamed to Value class is `r#async`, not the
/// reserved word), and `None` for a structural marker no escape admits.
fn escape_if_keyword(name: String) -> Option<String> {
    let plain = matches!(
        Lexer::new(&name).next_token().token,
        Token::Identifier { name: ref n, .. } if *n == name
    );
    if plain {
        Some(name)
    } else if unescapable_marker_spelling(&name).is_some() {
        None
    } else {
        Some(format!("r#{name}"))
    }
}

/// Whether `name` carries exactly one alphabetic character. Such a name is
/// unconditionally Type-class per `classify_stripped`'s CN-7 arm, so no
/// capitalization change can move it to Const- or Value-class — the fact a
/// diagnostic needs in order to say something useful when
/// [`suggest_name_for_class`] declines. Split out so the explanation stays
/// pinned to the rule it describes.
pub fn has_single_letter(name: &str) -> bool {
    name.chars().filter(|c| c.is_ascii_alphabetic()).count() == 1
}

/// Split `name` into words on `_` boundaries and PascalCase transitions.
fn split_words(name: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c == '_' {
            if !current.is_empty() {
                words.push(current.clone());
                current.clear();
            }
            prev_lower = false;
        } else if c.is_uppercase() && prev_lower {
            // Transition lower→upper: start new word.
            if !current.is_empty() {
                words.push(current.clone());
                current.clear();
            }
            current.push(c);
            prev_lower = false;
        } else {
            current.push(c);
            prev_lower = c.is_lowercase();
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    if words.is_empty() {
        words.push(name.to_string());
    }
    words
}
