# Strings

Kāra has two string types, both UTF-8:

| Type | What it is | When to use |
|---|---|---|
| `String` | Owned, heap-allocated text | The default: to own and change text |
| `Str` | A borrowed view of UTF-8 text (pointer and length) | Reading, parsing and splitting without copying |

What the types are, how a `String` argument passes as `Str`, why `s[i]` is a compile error, and what `s[a..b]` yields are in [design.md §5](../design.md#strings). This file lists the methods.

**String literals.** A string literal is a `String` by default and a `Str` where a `Str` is expected, as an integer literal is `i64` by default and takes an expected type ([design.md §3](../design.md#string-literals)). A literal typed `Str` is a view of static data: it allocates nothing and borrows nothing, so it may go anywhere, a `const` included. `const NAME: Str = "x";` is the form for string constants. `f"..."` interpolation is in [design.md §3](../design.md#interpolated-strings).

## `Str` and `String`

Every reading method below is defined on `Str`. A `String` receiver finds them too: method lookup on a `String` searches `String`'s own methods first, then `Str`'s, through the same coercion that passes a `String` argument as `Str` ([design.md §9](../design.md#method-resolution)). When a result borrows, it borrows from the receiver ([core-semantics.md §5.4](../core-semantics.md#5-references-and-views-c5)). A `Str` cannot outlive the text it views; to keep one longer, take an owned copy with `to_string()`.

```kara
fn first_word(s: Str) -> Str {
    let end = s.find(" ") ?? s.len();
    s[0..end]                              // no allocation: a view into s
}

let line = "alice,30,engineer";
let w = first_word(line);                  // Str, borrows from line
let owned: String = w.to_string();         // an owned copy, to keep
```

`first_word` has a single view parameter, so its result borrows from `s`. A view of an owned local cannot be returned, because it would dangle.

Splitters return lazy iterators of views, so splitting copies nothing until asked to:

```kara,uses=l-line
let parts: Vec[Str] = line.split(",").collect();                         // views into line
let fields: Vec[String] = line.split(",").map(|p| p.to_string()).collect();  // owned copies
```

## Reading: `Str` and `String`

An empty pattern matches at every char boundary, the start and the end included, for every method below that takes one; each row says what that gives. Every backend agrees, and the answers are Rust's.

| Method | Signature | Notes |
|---|---|---|
| `len` | `fn len(self) -> i64` | Length in bytes. O(1) |
| `is_empty` | `fn is_empty(self) -> bool` | `self.len() == 0` |
| `chars` | `fn chars(self) -> impl DoubleEndedIterator[Item = char]` | Unicode scalar values, decoded from UTF-8. `s.chars().count()` is the number of scalars; `s.chars().rev()` walks them back to front; the iterator's `as_str()` is the text it has not yet read, as Rust's `Chars::as_str` |
| `char_count` | `fn char_count(self) -> i64` | The number of Unicode scalar values, the same as `s.chars().count()`. O(n), since UTF-8 is decoded to count; `len` is the O(1) byte count |
| `char_indices` | `fn char_indices(self) -> impl DoubleEndedIterator[Item = (i64, char)]` | Each scalar value with its byte offset, a valid place to cut with `s[a..b]` (B-2026-11-09-57) |
| `bytes` | `fn bytes(self) -> Slice[u8]` | The raw UTF-8 bytes. `s.bytes()[i]` is a `u8` and panics if out of bounds. Use it for protocols and binary formats, not text |
| `char_at` | `fn char_at(self, i: i64) -> Option[char]` | The `i`-th scalar value. O(n); `None` if out of range. For many indexed reads, collect once (`let cs: Vec[char] = s.chars().collect();`) and index the `Vec`, where indexing really is O(1). For a pass over every character, `for c in s.chars()` is O(n) in total |
| `contains` | `fn contains(self, pat: Str) -> bool` | Substring search. An empty `pat` is in every text: `"abc".contains("")` is `true` |
| `count` | `fn count(self, pat: Str) -> i64` | Non-overlapping occurrences of `pat`, as `s.matches(pat).count()`: `"aaa".count("aa")` is 1, `"abc".count("")` is 4 |
| `starts_with` | `fn starts_with(self, pat: Str) -> bool` | `true` for an empty `pat` |
| `ends_with` | `fn ends_with(self, pat: Str) -> bool` | `true` for an empty `pat` |
| `eq_ignore_ascii_case` | `fn eq_ignore_ascii_case(self, other: Str) -> bool` | Rust's: the same byte length, and each byte equal once ASCII letters are put in lower case, so `"Content-Type"` matches `"content-type"` and `"É"` does not match `"é"`. For HTTP header names and other ASCII tokens (B-2026-11-25-81) |
| `cmp` | `fn cmp(self, other: Str) -> Ordering` | The order of the bytes, compared lexicographically, which is the order `<` and `>` use and `Vec[String].sort` sorts by. It is not a locale's collation: `"Z".cmp("a")` is `Ordering.Less` |
| `find` | `fn find(self, pat: Str) -> Option[i64]` | Byte offset of the first match. A valid place to cut with `s[a..b]`. An empty `pat` is found at the start: `"abc".find("")` is `Some(0)` |
| `index_of` | `fn index_of(self, p: Str) -> Option[i64]` | Alias of `find`: the UTF-8 byte offset of the first match, or `None` (B-2026-12-25-11) |
| `find_from` | `fn find_from(self, p: Str, from: i64) -> Option[i64]` | Byte offset of first match at or after the UTF-8 byte offset `from`. A negative, past-end or non-char-boundary `from` returns `None`; an empty pattern at a valid boundary returns that offset, including the end. |
| `rfind` | `fn rfind(self, pat: Str) -> Option[i64]` | Byte offset of the last match. An empty `pat` is found at the end: `"abc".rfind("")` is `Some(3)` |
| `match_indices` | `fn match_indices(self, pat: Str) -> impl Iterator[Item = (i64, Str)]` | Every non-overlapping match, left to right, with its byte offset; the `Str` is a view into `self`. An empty `pat` matches at every char boundary, the end included (B-2026-11-09-57) |
| `matches` | `fn matches(self, pat: Str) -> impl Iterator[Item = Str]` | Every non-overlapping match, left to right, each a view into `self`: `match_indices` without the offsets. `s.matches(pat).count()` counts the occurrences of `pat` without overlap; for an empty `pat` that is one more than the number of chars (`"abc".matches("").count()` is 4) |
| `split_once` | `fn split_once(self, sep: Str) -> Option[(Str, Str)]` | The text before and after the first `sep`, both views into `self`; `None` when `sep` does not occur. An empty `sep` occurs at the start: `"abc".split_once("")` is `Some(("", "abc"))` |
| `rsplit_once` | `fn rsplit_once(self, sep: Str) -> Option[(Str, Str)]` | The same at the last `sep`. An empty `sep` occurs at the end: `"abc".rsplit_once("")` is `Some(("abc", ""))` |
| `split_at` | `fn split_at(self, mid: i64) -> (Str, Str)` | The text before and after byte `mid`, both views into `self`. Panics if `mid` is negative, past the end or inside a multi-byte code point, as `s[a..b]` does |
| `strip_prefix` | `fn strip_prefix(self, prefix: Str) -> Option[Str]` | The text after `prefix`, a view into `self`; `None` when it does not start with `prefix`. An empty `prefix` strips nothing: `Some(self)` |
| `strip_suffix` | `fn strip_suffix(self, suffix: Str) -> Option[Str]` | The text before `suffix`, a view into `self`; `None` when it does not end with `suffix`. An empty `suffix` strips nothing: `Some(self)` |
| `split` | `fn split(self, sep: Str) -> impl Iterator[Item = Str]` | Lazy; each piece is a view into `self`. Empty text is one empty piece: `"".split(",")` yields `""` once (review-thread ruling 2026-11-16). An empty `sep` matches at every char boundary, the ends included, so `"abc".split("")` yields `""`, `"a"`, `"b"`, `"c"`, `""` |
| `splitn` | `fn splitn(self, n: i64, sep: Str) -> impl Iterator[Item = Str]` | At most `n` pieces, as `split` makes them; the last holds the rest of the text. `n <= 0` makes none. With an empty `sep`, `"abc".splitn(2, "")` yields `""`, `"abc"` |
| `lines` | `fn lines(self) -> impl Iterator[Item = Str]` | Lazy; splits at line ends. Only `\n` and `\r\n` end a line; a lone `\r` is text. A final line end makes no empty last line (review-thread ruling 2026-11-16) |
| `split_whitespace` | `fn split_whitespace(self) -> impl Iterator[Item = Str]` | Lazy; splits at runs of whitespace, as `trim` reads it. Empty or all-whitespace text yields no pieces, unlike `split` (review-thread ruling 2026-11-16) |
| `windows` | `fn windows(self, n: i64) -> Vec[String]` | Eager overlapping windows of `n` Unicode scalar values, from left to right, each an independent owned String. If `n` exceeds the scalar count, returns an empty Vec. A size of zero or less panics with `windows: size must be positive`. |
| `trim` | `fn trim(self) -> Str` | Strips leading and trailing whitespace; a view into `self`, like the splitters. Whitespace is Unicode `White_Space`: U+3000, U+00A0 and U+0085 are stripped as well as ASCII space, tab and line ends (review-thread ruling 2026-11-16) |
| `trim_start` | `fn trim_start(self) -> Str` | Strips leading whitespace only; a view into `self` |
| `trim_end` | `fn trim_end(self) -> Str` | Strips trailing whitespace only; a view into `self` |
| `replace` | `fn replace(self, from: Str, to: Str) -> String` | Replaces every non-overlapping occurrence, left to right. An empty `from` matches at every char boundary, so `to` is inserted before each char and at the end: `"abc".replace("", "<>")` is `"<>a<>b<>c<>"` |
| `replacen` | `fn replacen(self, from: Str, to: Str, n: i64) -> String` | As `replace`, for the first `n` occurrences only, as Rust's `str::replacen`: `"banana".replacen("a", "o", 2)` is `"bonona"`. A count of zero or less replaces nothing. An empty `from` matches at char boundaries as for `replace`, so `"banana".replacen("", "-", 2)` is `"-b-anana"` |
| `to_uppercase` | `fn to_uppercase(self) -> String` | Unicode uppercasing |
| `repeat` | `fn repeat(self, n: i64) -> String` | The text `n` times over, a new `String`: `"ab".repeat(3)` is `"ababab"`; a count of zero or less returns the empty string. A length the allocator cannot hold is an allocation failure, as for any `String` |
| `sorted` | `fn sorted(self) -> String` | The text's chars sorted by scalar value into a new `String`; `self` is unchanged. Not by grapheme or locale: `"bBaAéz".sorted()` is `"ABabzé"`. The sort is stable and O(n log n). The anagram key: two words are anagrams when their `sorted()` texts are equal. Rust's `str` has no such method (Rust collects the chars into a `Vec<char>`, sorts it and collects it back) |
| `sorted_by` | `fn sorted_by(self, cmp: Fn(char, char) -> Ordering) -> String` | As `sorted`, ordered by `cmp` over `char`, stable, so chars `cmp` calls equal keep their order: `"bBaA".sorted_by(\|a, b\| a.to_ascii_lowercase().cmp(b.to_ascii_lowercase()))` is `"aAbB"`. O(n log n). Rust's `str` has no such method |
| `to_lowercase` | `fn to_lowercase(self) -> String` | Unicode lowercasing |
| `capitalize` | `fn capitalize(self) -> String` | Full Unicode uppercase of the first scalar, then lowercase of the remaining text separately; empty text stays empty. May change byte length: `"ßETA".capitalize()` is `"SSeta"`; `"ΟΣ".capitalize()` is `"Οσ"`. Not Python titlecase or whole-string contextual casing (B-2026-12-25-11) |
| `to_ascii_uppercase` | `fn to_ascii_uppercase(self) -> String` | Rust's: ASCII letters put in upper case, every other byte kept, so the byte length is the same (`"é"` stays `"é"`). For protocol tokens such as LDAP attribute names (B-2026-11-26-63) |
| `to_ascii_lowercase` | `fn to_ascii_lowercase(self) -> String` | Rust's: ASCII letters put in lower case, every other byte kept (B-2026-11-26-63) |
| `normalize` | `fn normalize(self, form: NormalizationForm) -> String` | See [Equality and normalization](#equality-and-normalization) |
| `to_string` | `fn to_string(self) -> String` | An owned copy of a `Str`. For a `String`, use `clone()` |
| `clone` | `fn clone(self) -> String` | The same owned copy as `to_string()`. A `Str` is a view, so `clone()` copies the text it views, not the view |
| `to_cstring` | `fn to_cstring(self) -> Result[CString, NulError]` | A NUL-terminated copy for FFI, or `Err` when the text holds a NUL. See [C strings](#c-strings-cstr-and-cstring) |
| `[]` | `s[a..b]` | A `Str` over the byte range `[a, b)`, through `Index` ([design.md §5](../design.md#5-types)). Panics if either end falls inside a multi-byte code point (`byte index 2 is not a char boundary`), or if a bound is negative or past the end or the range is inverted (`string slice bounds 4..2 out of range (len 6)`); unlike `substring`, nothing saturates |
| `substring` | `fn substring(self, start: i64) -> String` / `fn substring(self, start: i64, end: i64) -> String` | An owned copy of the bytes from `start` to the end, or of the byte range `[start, end)`. Out-of-range, negative or inverted bounds saturate, so the result may be empty. An end that falls inside a multi-byte code point panics, as `s[a..b]` does, including both ends of an empty range there |
| `slice` | `fn slice(self, start: i64, end: i64) -> Str` | **Deprecated**: a second spelling of `s[a..b]`. `karac check` warns and `karac fix` rewrites `s.slice(a, b)` to `s[a..b]`; it is removed in the 0.9 cycle. Until then it is exactly `s[a..b]`: the same bounds and code-point-boundary checks, and the same panic messages (B-2026-11-25-63, B-2026-11-26-67) |

Byte offsets (`len`, `find`, `s[a..b]`, `bytes()`) count bytes, not characters. Locate a valid cut with `find`, or work in characters with `chars()` and `char_at`.

Parsing text into a number is `T.parse(s)` on the target type, which returns `Result[T, ParseError]` ([core-types.md](core-types.md#parsing)).

## Building: `String` only

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> String` | Empty string |
| `with_capacity` | `fn with_capacity(cap: i64) -> String` | Preallocates `cap` bytes. `cap < 0` counts as 0 |
| `from_utf8` | `fn from_utf8(bytes: Slice[u8]) -> Result[String, Utf8Error]` | Checks that the bytes are valid UTF-8 |
| `from_utf8_lossy` | `fn from_utf8_lossy(bytes: Slice[u8]) -> String` | Decodes the bytes, replacing each invalid sequence with U+FFFD, as Rust's `String::from_utf8_lossy`: `[104, 105, 255]` is `"hi\u{FFFD}"`. Borrows its bytes |
| `as_str` | `fn as_str(self) -> Str` | The whole string as a `Str` value, for places other than call boundaries |
| `reversed` | `fn reversed(ref self) -> String` | A new string with the Unicode scalar values in reverse order, leaving the original untouched; not grapheme-cluster reversal. For a `Str` view, use `s.to_string().reversed()` (B-2026-12-24-10) |
| `push` | `fn push(mut ref self, c: char)` | Appends one scalar value, encoded as UTF-8 |
| `push_str` | `fn push_str(mut ref self, s: Str)` | Appends text |
| `extend` | `fn extend[I: IntoIterator[Item = char]](mut ref self, items: own I)`, and the same over `String` items | Appends every `char`, or every `String`, in order: `s.extend(t.chars())`. `String` implements both `Extend[char]` and `Extend[String]`, and a call picks the one its argument's items are |
| `clear` | `fn clear(mut ref self)` | Empties the string |
| `retain` | `fn retain(mut ref self, pred: own MutFn(char) -> bool)` | Keeps the scalar values `pred` accepts, in order, as Rust's `String::retain` |
| `pop` | `fn pop(mut ref self) -> Option[char]` | Removes and returns the last scalar value; `None` when empty |
| `truncate` | `fn truncate(mut ref self, len: i64)` | Keeps the first `len` bytes. A `len` at or past the end does nothing and a negative one empties the string, as `Vec.truncate`; a `len` inside a char panics |
| `reserve` | `fn reserve(mut ref self, additional: i64)` | Makes room for `additional` more bytes. A hint: `additional <= 0` does nothing, and there is no `capacity()` |
| `+` | `fn add(self, other: String) -> String` | Concatenation into a new `String`. Borrows both operands, so `a + b` leaves both usable ([core-semantics.md §4.7](../core-semantics.md#4-parameters-calls-and-patterns)). In a loop, prefer `push_str` |

Each allocating method has a `try_*` twin ([collections.md](collections.md#fallible-allocation)).

## Equality and normalization

`String` and `Str` equality (`==`) compares the raw UTF-8 bytes. Two strings that look the same but use different Unicode normalization forms (NFC and NFD, for example) are **not** equal. For a normalization-aware comparison, normalize both sides:

```kara,uses=l-ab-strings
let same = a.normalize(NormalizationForm.Nfc) == b.normalize(NormalizationForm.Nfc);
```

`normalize` takes a `NormalizationForm` and returns a new `String`:

```kara
enum NormalizationForm { Nfc, Nfd, Nfkc, Nfkd }
```

`NormalizationForm` is in the prelude; its variants are written qualified, as `NormalizationForm.Nfc`. The compatibility forms (`Nfkc`, `Nfkd`) also fold formatting distinctions (the ligature `ﬁ` becomes `fi`), which loses information and cannot be undone, so prefer `Nfc` unless that folding is what you want.

`Hash` is consistent with `==`: it hashes the raw bytes. A `Map` keyed by un-normalized strings has the same trap, with the same remedy.

## C strings: `CStr` and `CString`

These types exist for FFI. `CStr` is a run of bytes ending in a NUL that its surface does not show. `c"..."` literals have type `ref CStr` and point into read-only data ([design.md §3](../design.md#c-string-literals)). `CString` is the owning, heap-allocated counterpart: a `String`-shaped buffer with a guaranteed trailing NUL. `CString` owns and `ref CStr` borrows, as `String` owns and `Str` borrows.

| Method | Signature | Notes |
|---|---|---|
| `as_ptr` | `fn as_ptr(self) -> *const u8` | The pointer to pass to an `extern "C"` function. For a literal it is valid for the whole program; otherwise while the `CStr` reference is held |
| `len` | `fn len(self) -> i64` | Bytes, not counting the NUL. O(1) for a `c"..."` literal; O(n) for a `CStr` built from a raw `*const u8` (which needs `unsafe`), because it walks to the NUL |
| `is_empty` | `fn is_empty(self) -> bool` | |
| `bytes` | `fn bytes(self) -> Slice[u8]` | The bytes, without the NUL |
| `to_str` | `fn to_str(self) -> Result[Str, Utf8Error]` | A `Str` view, if the bytes are valid UTF-8 |
| `to_string` | `fn to_string(self) -> Result[String, Utf8Error]` | An owned copy, if the bytes are valid UTF-8 |
| `to_string_lossy` | `fn to_string_lossy(self) -> String` | An owned copy, with each sequence that is not valid UTF-8 replaced by U+FFFD, as `String.from_utf8_lossy` does. This is the usual way to read a message a C library returns (`sqlite3_errmsg`) |

A `CStr` never converts implicitly, even when its bytes are valid UTF-8.

`String.to_cstring(self) -> Result[CString, NulError]` copies the text into a new buffer with a NUL appended, and fails if the text contains a NUL. A `CString` can also be built from a `Slice[u8]` that need not be UTF-8: `CString.from_bytes(bytes: Slice[u8]) -> Result[CString, NulError]` borrows the bytes, copies them and fails the same way. A `CString` has the reading surface of the table above. It drops normally, and its `as_ptr()` returns the `*const u8` to pass to C.
