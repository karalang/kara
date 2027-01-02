//! Leave out the parts of the appended Kāra library a program cannot reach.
//!
//! The MIR pipeline appends the whole library (`lower::library_source`) to
//! every program and then resolves, typechecks and ownership-checks all of
//! it, which was most of a small program's `karac build --mir` time. This
//! pass runs on the parsed program, before any of that, and drops the
//! library methods whose NAME the program never mentions, directly or
//! through a part of the library it keeps, and the impls of library types
//! it never names.
//!
//! Reachability is by word, not by resolved name, so it over-keeps: a
//! program that says `len` anywhere outside a comment keeps every library
//! method called `len`. What it must never do is drop something reached
//! without its name being written, so these are always kept:
//!
//! - every name in [`ALWAYS_KEPT`], the methods the compiler calls for an
//!   operator, a `for` loop, `?`, an f-string, a derive or a drop, except
//!   that one in [`ANSWERED_WHEN_SPELLED`] keeps a library trait's default
//!   body only when it is spelled;
//! - a trait method without a default body, and every impl's definition of
//!   it (dropping one would leave an impl incomplete);
//! - a method of an impl of a trait the library does not define, since
//!   whether that trait requires it is not known here;
//! - every free function that takes no value of a library type, and one
//!   that does once each of those types is reached (the compiler calls some
//!   by name: `parse_result_int` decides what `i64.parse` returns,
//!   `vec_extend_deque` extends a `Vec` by a `VecDeque`);
//! - every item that is not an impl, a trait or a function (types, consts),
//!   which cost little to check;
//! - an impl whose target is not a type the library defines, other than
//!   the built-in collections in [`NAMED_ONLY`].
//!
//! Spans are left as they are: only whole items and methods are removed.
//! `KARAC_MIR_PRUNE_LIBRARY=0` keeps the whole library.

use crate::ast::{ImplItem, Item, Program, TraitItem, TypeKind};
use rustc_hash::{FxHashMap, FxHashSet};

/// Names the compiler reaches without the program spelling them.
const ALWAYS_KEPT: &[&str] = &[
    // Comparison, hashing, copying, dropping and printing.
    "eq",
    "ne",
    "cmp",
    "partial_cmp",
    "lt",
    "le",
    "gt",
    "ge",
    "min",
    "max",
    "hash",
    // A table's hash glue calls its hasher's (B-2026-10-25-31).
    "write",
    "finish",
    // A user hasher's table calls its builder's `build`; a library
    // hasher's `finish` reaches its native `digest` (B-2026-11-17-66).
    "build",
    "digest",
    "clone",
    "cloned",
    "drop",
    "fmt",
    "to_string",
    "default",
    // Operators.
    "add",
    "sub",
    "mul",
    "div",
    "rem",
    "neg",
    "not",
    "index",
    "index_mut",
    "contains",
    // `Slice`'s, beside `Str`'s natives of the same names (B-2026-11-19-84).
    "starts_with",
    "ends_with",
    "range",
    "range_inclusive",
    "Range",
    "RangeInclusive",
    "RangeFrom",
    "RangeTo",
    "RangeToInclusive",
    "RangeFull",
    "Ordering",
    // `Ordering.then`: the backend's `"then"` basic-block label reads as
    // a reference to it, so the guard below asks for it to be kept.
    "then",
    // `Iterator.chain`: the builder matches `(a..b).chain(c..d).collect()`
    // by that name (B-2026-11-14-15) and never calls it, but the guard below
    // reads the name as a reference.
    "chain",
    // `for`, `?`, conversions and collecting.
    "iter",
    "iter_mut",
    "into_iter",
    "next",
    "next_back",
    "from",
    "into",
    "try_from",
    "try_into",
    "from_iter",
    "extend",
    "collect",
    "unwrap",
    "expect",
    "ok",
    "err",
    "map_err",
    "len",
    "is_empty",
    "new",
    "push",
    "get",
    "get_mut",
    "into_inner",
    "insert",
    "Option",
    "Some",
    "None",
    "Result",
    "Ok",
    "Err",
    "IoError",
    "AllocError",
    // Named in the compiler's own source as strings, so possibly reached by a
    // desugaring rather than by the program's text.
    "and",
    "or",
    "as_str",
    "chars",
    "clear",
    "concat",
    "count",
    "enumerate",
    "find",
    // These Slice methods share names with the native String methods.
    "index_of",
    "find_from",
    "first",
    "last",
    "join",
    "keys",
    "values",
    "lines",
    "pop",
    "remove",
    "retain",
    // `char.repeat` shares its name with the native `String.repeat` the
    // interpreter and backend answer by name.
    "repeat",
    // The integer bits iterator shares a name with native bit operations.
    "bits",
    "reverse",
    "reversed",
    // BitSet.set shares its name with the compiler's Env/Cell natives.
    "set",
    // BitSet methods share names with the native Set operations.
    "union",
    "intersection",
    // `SortedSet`'s, beside the interpreter's `SortedMap` natives of the
    // same names (kata 1818, B-2026-12-02-1).
    "floor",
    "ceiling",
    "lower",
    "higher",
    // The integer rotates the interpreter and backend answer by name share
    // these with `Vec.rotate_left` / `rotate_right` (B-2026-11-06-35).
    "rotate_left",
    "rotate_right",
    // The rotate step compiled code replaces with a runtime call
    // (`src/backend/mir/call.rs`, B-2026-11-26-7).
    "__rotate_left_elems",
    "split",
    // The interpreter and backend answer `Vec.split_at` by name; the name
    // is `Str.split_at`'s too (kata 2023).
    "split_at",
    "split_whitespace",
    "strip_prefix",
    "strip_suffix",
    "sum",
    "swap",
    "swap_remove",
    "take",
    "trim",
    "trim_start",
    "trim_end",
    "truncate",
    "unwrap_or",
    "is_some",
    "is_none",
    "is_ok",
    "is_err",
    // Mutex: the MIR interpreter and coroutine lowering name these (d3124030ef).
    "acquire",
    "release",
    "lock",
    // `Mutex.try_lock` and its natives (B-2026-11-19-30).
    "try_lock",
    "try_mark",
    "held_value",
    // What a `select` stands for (`crate::select_desugar`), written after
    // this pass reads the program.
    "__closed",
    "try_recv",
    "try_send",
    // The builder recognises a `?` on `Result.context(msg)` by name, to put
    // `msg` in the error return trace (B-2026-10-25-44). It calls nothing,
    // and a program that writes `.context(` keeps it anyway.
    "context",
    // The borrow rules read `as_deref` and the `DerefView.__view` it calls
    // as views of their receiver, by name (core semantics §5.4,
    // B-2026-11-11-3). They call nothing, and a program reaches `__view`
    // only through `as_deref`.
    "as_deref",
    "__view",
    // `Vec.set_len`, a `#[compiler_builtin]` both backends answer by name;
    // `VecIntoIter`'s drop calls it (B-2026-11-20-109).
    "set_len",
];

/// Names in [`ALWAYS_KEPT`] the compiler answers, natively or by
/// rewriting, only at a call the program or a kept library body spells; it
/// never calls one on its own. A library trait's default method of one of
/// these names (`Iterator.min`, `ExactSizeIterator.is_empty`), and an
/// impl's own definition of it, is therefore kept only when the name is
/// spelled. Kept through [`ALWAYS_KEPT`], each default was copied into
/// every kept impl of its trait and checked there, a program naming none
/// of them included: 11 defaults times about 26 iterator impls, the bulk
/// of an empty program's library typecheck (B-2026-11-10-38). Every other
/// method of these names (`Vec.last`, `i64.max`) is still always kept.
const ANSWERED_WHEN_SPELLED: &[&str] = &[
    "min",
    "max",
    "sum",
    "count",
    "last",
    "find",
    "collect",
    "cloned",
    "take",
    "enumerate",
    "is_empty",
];

/// `Iterator`'s comparisons (`a.iter().eq(b.iter())`) share their names
/// with the operator methods in [`ALWAYS_KEPT`], so pinning them by name
/// would check and lower a copy of each in every iterator impl a program
/// keeps. And a kept `PartialEq` impl spells `eq`, so the word alone keeps
/// them too. The compiler's `==` never calls them (an iterator is not
/// `PartialEq`), so one is kept only when the program's own words name it
/// or a kept body writes `.name` (B-2026-11-10-26).
const ITERATOR_COMPARISONS: &[&str] = &["eq", "ne", "lt", "le", "gt", "ge", "cmp", "partial_cmp"];

/// Built-in collections a program has a value of only by naming one, since
/// no literal builds one unless an annotation or signature names it: their
/// library impls go with the name, as a library type's do (`Vec`, `Map`
/// and `String` have literals).
const NAMED_ONLY: &[&str] = &["VecDeque", "Set", "SortedSet", "SortedMap"];

pub fn enabled() -> bool {
    std::env::var("KARAC_MIR_PRUNE_LIBRARY").as_deref() != Ok("0")
}

/// The identifier-shaped words of `text`.
fn words(text: &str, out: &mut FxHashSet<String>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if !out.contains(&text[start..i]) {
                out.insert(text[start..i].to_string());
            }
        } else if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
}

/// The identifiers of `text` written right after a `.`: the methods it
/// calls, and the items it names by a path (`Iterator.eq`).
fn dotted_words(text: &str, out: &mut FxHashSet<String>) {
    let b = text.as_bytes();
    for (i, _) in text.match_indices('.') {
        let mut j = i + 1;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let start = j;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
            j += 1;
        }
        if j > start && !b[start].is_ascii_digit() && !out.contains(&text[start..j]) {
            out.insert(text[start..j].to_string());
        }
    }
}

/// `text` with its comments, doc comments included, overwritten with
/// spaces, so offsets into it are offsets into `text`. Every other token
/// keeps its text, a string's included (an f-string's holes are code).
/// `text` as it is when it does not lex cleanly.
fn without_comments(text: &str) -> String {
    code_text(text, &crate::tokenize(text))
}

/// [`without_comments`] from `text`'s tokens, already lexed
/// ([`crate::parse_with_code_text`]).
pub fn code_text(text: &str, tokens: &[crate::token::SpannedToken]) -> String {
    use crate::token::Token;
    let mut out = vec![b' '; text.len()];
    for t in tokens {
        match t.token {
            Token::EOF => break,
            Token::DocComment(_) | Token::ModuleDocComment(_) => continue,
            Token::Error(_) | Token::ErrorWithFix { .. } => return text.to_string(),
            _ => {}
        }
        let (a, b) = (t.span.offset, t.span.offset + t.span.length);
        if b > text.len() || a > b {
            return text.to_string();
        }
        out[a..b].copy_from_slice(&text.as_bytes()[a..b]);
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Whether the library item `name` is reached. One the program clashes with
/// is renamed out of its way (`Json` to `Json__lib`, `lower`'s
/// `rename_clashing_library_items`), and an import or a gated module still
/// reaches it by its own name.
fn is_reached(reached: &FxHashSet<String>, name: &str) -> bool {
    reached.contains(name)
        || name
            .trim_end_matches('_')
            .strip_suffix("__lib")
            .is_some_and(|base| reached.contains(base))
}

fn last_segment(ty: &crate::ast::TypeExpr) -> Option<&str> {
    match &ty.kind {
        TypeKind::Path(p) => p.segments.last().map(String::as_str),
        _ => None,
    }
}

/// One method of a library impl or trait, and the text it covers.
struct Method {
    name: String,
    text: (usize, usize),
    /// Kept whatever the program says (see the module docs).
    pinned: bool,
    /// A library trait's default body, or an impl's definition of one.
    trait_default: bool,
    /// One of [`ITERATOR_COMPARISONS`] on `trait Iterator`: reached only
    /// by the program's own words or a `.name` in kept text.
    called_only: bool,
    kept: bool,
}

/// One library item.
struct Piece {
    /// The text before the first method (all of it for a non-container).
    head: (usize, usize),
    kind: Kind,
    kept: bool,
    methods: Vec<Method>,
}

enum Kind {
    /// An impl of a type the library defines, kept when that name is reached.
    ImplOf(String),
    /// A type the library defines: always left in, but what it names counts
    /// only once the type itself is reached.
    Type(String),
    /// A free function taking a value of each of these library types: kept
    /// when its name is reached or all of them are.
    Fn { name: String, over: Vec<String> },
    /// Kept when the program's own text says this word: the method a
    /// built-in type's `method_value_{T}_{m}` stands for (B-2026-11-24-7).
    Word(String),
    /// Kept as a frame; its methods are judged one by one.
    Always,
}

/// The inherent library methods [`prune`] left out, by rendered impl target
/// (`Option[T]`): the typechecker still counts them as restating a baked
/// impl (`TypeChecker::pruned_library_methods`).
pub type Pruned = std::collections::HashMap<String, std::collections::HashSet<String>>;

/// Remove the library items and methods `src[..user_len]` cannot reach.
pub fn prune(program: &mut Program, src: &str, user_len: usize) -> Pruned {
    prune_code(program, &without_comments(src), user_len)
}

/// [`prune`], given `src` with its comments already blanked
/// ([`code_text`]).
pub fn prune_code(program: &mut Program, code: &str, user_len: usize) -> Pruned {
    let src = code;
    let mut pruned = Pruned::new();
    // The library's items of the kinds judged here, in text order.
    let lib: Vec<usize> = (0..program.items.len())
        .filter(|&i| item_offset(&program.items[i]).is_some_and(|o| o >= user_len))
        .collect();
    if lib.is_empty() {
        return pruned;
    }
    let starts: Vec<usize> = lib
        .iter()
        .map(|&i| item_offset(&program.items[i]).unwrap_or(user_len))
        .collect();
    if starts.windows(2).any(|w| w[0] > w[1]) {
        return pruned;
    }
    let lib_items = || lib.iter().map(|&i| &program.items[i]);
    let library_types: FxHashSet<&str> = lib_items()
        .filter_map(|it| match it {
            Item::StructDef(s) => Some(s.name.as_str()),
            Item::EnumDef(e) => Some(e.name.as_str()),
            _ => None,
        })
        .chain(NAMED_ONLY.iter().copied())
        .collect();
    // For each library trait, its methods with a default body: an impl's
    // definition of one of those may go when the name is not reached.
    let mut defaults: FxHashMap<&str, FxHashSet<&str>> = FxHashMap::default();
    for it in lib_items() {
        if let Item::TraitDef(t) = it {
            let set = defaults.entry(t.name.as_str()).or_default();
            for ti in &t.items {
                if let TraitItem::Method(m) = ti {
                    if m.body.is_some() {
                        set.insert(m.name.as_str());
                    }
                }
            }
        }
    }

    let mut pieces: Vec<Piece> = Vec::new();
    for (k, it) in lib_items().enumerate() {
        let start = starts[k];
        let end = starts.get(k + 1).copied().unwrap_or(src.len()).max(start);
        // Name, offset, pinned, a library trait's default.
        let mut method_spans: Vec<(String, usize, bool, bool)> = Vec::new();
        // The offsets of `trait Iterator`'s comparison defaults.
        let mut called_only: FxHashSet<usize> = FxHashSet::default();
        let kind = match it {
            // The compiler calls several by name (`parse_result_int` decides
            // what `i64.parse` returns), so one is kept without its name
            // being reached once a value of each library type it takes can
            // exist (`vec_extend_deque` once `VecDeque` is reached).
            // `method_value_i64_abs`, what `i64.abs` named as a value lowers
            // to, is reached through the method's name (B-2026-11-24-7).
            Item::Function(f)
                if f.name
                    .strip_prefix("method_value_")
                    .and_then(|r| r.split_once('_'))
                    .is_some() =>
            {
                let (_, m) = f.name["method_value_".len()..]
                    .split_once('_')
                    .expect("checked");
                Kind::Word(m.to_string())
            }
            Item::Function(f) => {
                let mut named = FxHashSet::default();
                for p in &f.params {
                    words(&crate::formatter::render_type_expr(&p.ty), &mut named);
                }
                let mut over: Vec<String> = named
                    .into_iter()
                    .filter(|n| library_types.contains(n.as_str()))
                    .collect();
                over.sort();
                if over.is_empty() {
                    Kind::Always
                } else {
                    Kind::Fn {
                        name: f.name.clone(),
                        over,
                    }
                }
            }
            Item::ImplBlock(imp) => {
                let trait_defaults = imp
                    .trait_name
                    .as_ref()
                    .map(|p| defaults.get(p.segments.last().map_or("", String::as_str)));
                for ii in &imp.items {
                    if let ImplItem::Method(m) = ii {
                        let (pinned, trait_default) = match trait_defaults {
                            // An inherent method.
                            None => (false, false),
                            // A trait the library does not define.
                            Some(None) => (true, false),
                            Some(Some(d)) => {
                                let default = d.contains(m.name.as_str());
                                (!default, default)
                            }
                        };
                        method_spans.push((m.name.clone(), m.span.offset, pinned, trait_default));
                    }
                }
                match last_segment(&imp.target_type) {
                    Some(t) if library_types.contains(t) => Kind::ImplOf(t.to_string()),
                    _ => Kind::Always,
                }
            }
            Item::StructDef(d) => Kind::Type(d.name.clone()),
            Item::EnumDef(d) => Kind::Type(d.name.clone()),
            Item::TraitDef(t) => {
                for ti in &t.items {
                    if let TraitItem::Method(m) = ti {
                        let default = m.body.is_some();
                        method_spans.push((m.name.clone(), m.span.offset, !default, default));
                        if t.name == "Iterator"
                            && default
                            && ITERATOR_COMPARISONS.contains(&m.name.as_str())
                        {
                            called_only.insert(m.span.offset);
                        }
                    }
                }
                Kind::Always
            }
            _ => Kind::Always,
        };
        // A method's text runs to the next method, the last to the item's end.
        let ordered = method_spans
            .windows(2)
            .all(|w| w[0].1 <= w[1].1 && w[0].1 >= start);
        if !ordered || method_spans.last().is_some_and(|m| m.1 > end) {
            // Not laid out as expected: keep the item whole.
            pieces.push(Piece {
                head: (start, end),
                kind: Kind::Always,
                kept: false,
                methods: Vec::new(),
            });
            continue;
        }
        let head_end = method_spans.first().map_or(end, |m| m.1);
        let methods = method_spans
            .iter()
            .enumerate()
            .map(|(j, (name, off, pinned, trait_default))| Method {
                name: name.clone(),
                text: (*off, method_spans.get(j + 1).map_or(end, |n| n.1)),
                pinned: *pinned,
                trait_default: *trait_default,
                called_only: called_only.contains(off),
                kept: false,
            })
            .collect();
        pieces.push(Piece {
            head: (start, head_end),
            kind,
            kept: false,
            methods,
        });
    }

    // A word in a comment reaches nothing (`code` has them blanked). A file's header comment is the
    // tail of the item before it, so counting comments kept whole impls
    // only a comment names (B-2026-10-28-37).
    // The names in `ANSWERED_WHEN_SPELLED` enter only when spelled; the
    // methods they keep anyway are judged below.
    let answered: FxHashSet<&str> = ANSWERED_WHEN_SPELLED.iter().copied().collect();
    let mut reached: FxHashSet<String> = ALWAYS_KEPT
        .iter()
        .filter(|s| !answered.contains(*s))
        .map(|s| s.to_string())
        .collect();
    let user = &src[..user_len.min(src.len())];
    words(user, &mut reached);
    // `v.windows(k).into_iter()` is typed `SliceRuns[T]`, which no program
    // spells (B-2026-11-20-109).
    if reached.contains("windows") || reached.contains("chunks") {
        reached.insert("SliceRuns".to_string());
    }
    // What `called_only` methods answer to: the program's own words, and
    // every `.name` the program or a kept part of the library writes.
    let mut user_words: FxHashSet<String> = FxHashSet::default();
    words(user, &mut user_words);
    let mut dotted: FxHashSet<String> = FxHashSet::default();
    dotted_words(user, &mut dotted);
    // A gated module the program imports (`std.log`, `std.path`) is checked
    // with it but is not in `src`, so what the module names is reached as
    // the program's own words are: each module whose path the words spell,
    // and each one that module imports in turn.
    let gated = crate::prelude::GATED_STDLIB_SOURCES;
    let mut seeded = vec![false; gated.len()];
    loop {
        let mut more = false;
        for (i, (path, text)) in gated.iter().enumerate() {
            if !seeded[i] && path.iter().all(|s| reached.contains(*s)) {
                seeded[i] = true;
                more = true;
                let text = without_comments(text);
                words(&text, &mut reached);
                dotted_words(&text, &mut dotted);
            }
        }
        if !more {
            break;
        }
    }
    // A provider's handle methods, which the compiler registers by name
    // for a `with_provider` or `providers` block of `FileSystem` or
    // `Network` (core semantics §14.11, §14.12), and the library's `bind`
    // and `connect` under an override.
    for (r, extra) in [
        ("FileSystem", &[][..]),
        ("Network", &["__bind", "__connect"][..]),
    ] {
        if reached.contains(&format!("{r}Provider")) {
            let names = crate::mir::providers::handle_methods(r).unwrap_or_default();
            reached.extend(names.iter().chain(extra).map(|n| n.to_string()));
        }
    }
    // And its client calls, for a program that makes one (a program with no
    // `Client` keeps the HTTP client's natives out of its link).
    if reached.contains("NetworkProvider") && reached.contains("Client") {
        let client = ["__get", "__post", "__send_builder", "send", "__request"];
        reached.extend(client.iter().map(|n| n.to_string()));
    }
    let text = |r: (usize, usize)| src.get(r.0..r.1).unwrap_or("");
    loop {
        let mut changed = false;
        for p in pieces.iter_mut() {
            if !p.kept {
                p.kept = match &p.kind {
                    Kind::ImplOf(n) | Kind::Type(n) => is_reached(&reached, n),
                    // Only the program names a built-in method as a value.
                    Kind::Word(n) => user_words.contains(n),
                    Kind::Fn { name, over } => {
                        is_reached(&reached, name)
                            || answered.contains(name.as_str())
                            || over.iter().all(|t| is_reached(&reached, t))
                    }
                    Kind::Always => true,
                };
                if p.kept {
                    changed = true;
                    words(text(p.head), &mut reached);
                    dotted_words(text(p.head), &mut dotted);
                }
            }
            if !p.kept {
                continue;
            }
            for m in p.methods.iter_mut() {
                let named = if m.called_only {
                    user_words.contains(&m.name) || dotted.contains(&m.name)
                } else {
                    reached.contains(&m.name)
                        || (!m.trait_default && answered.contains(m.name.as_str()))
                };
                if !m.kept && (m.pinned || named) {
                    m.kept = true;
                    changed = true;
                    words(text(m.text), &mut reached);
                    dotted_words(text(m.text), &mut dotted);
                }
            }
        }
        if !changed {
            break;
        }
    }

    if std::env::var("KARAC_MIR_PRUNE_DEBUG").as_deref() == Ok("1") {
        for p in &pieces {
            let kept: Vec<&str> = p
                .methods
                .iter()
                .filter(|m| m.kept && p.kept)
                .map(|m| m.name.as_str())
                .collect();
            eprintln!(
                "[prune] {} {:?} kept {}/{} {:?}",
                if p.kept { "KEEP" } else { "DROP" },
                text((p.head.0, p.head.0 + 40.min(p.head.1 - p.head.0)))
                    .lines()
                    .next()
                    .unwrap_or(""),
                kept.len(),
                p.methods.len(),
                kept
            );
        }
    }
    let mut drop_item: FxHashSet<usize> = FxHashSet::default();
    for (p, &i) in pieces.iter().zip(&lib) {
        if let Item::ImplBlock(imp) = &program.items[i] {
            if imp.trait_name.is_none() && p.methods.iter().any(|m| !(m.kept && p.kept)) {
                pruned
                    .entry(crate::formatter::render_type_expr(&imp.target_type))
                    .or_default()
                    .extend(
                        p.methods
                            .iter()
                            .filter(|m| !(m.kept && p.kept))
                            .map(|m| m.name.clone()),
                    );
            }
        }
        if !p.kept && !matches!(p.kind, Kind::Type(_)) {
            drop_item.insert(i);
            continue;
        }
        if p.methods.iter().all(|m| m.kept) {
            continue;
        }
        let keep: FxHashSet<usize> = p
            .methods
            .iter()
            .filter(|m| m.kept)
            .map(|m| m.text.0)
            .collect();
        match &mut program.items[i] {
            Item::ImplBlock(imp) => imp.items.retain(|ii| match ii {
                ImplItem::Method(m) => keep.contains(&m.span.offset),
                _ => true,
            }),
            Item::TraitDef(t) => t.items.retain(|ti| match ti {
                TraitItem::Method(m) => keep.contains(&m.span.offset),
                _ => true,
            }),
            _ => {}
        }
    }
    let mut i = 0;
    program.items.retain(|_| {
        i += 1;
        !drop_item.contains(&(i - 1))
    });
    pruned
}

fn item_offset(it: &Item) -> Option<usize> {
    Some(match it {
        Item::Function(f) => f.span.offset,
        Item::StructDef(s) => s.span.offset,
        Item::EnumDef(e) => e.span.offset,
        Item::TraitDef(t) => t.span.offset,
        Item::ImplBlock(i) => i.span.offset,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                rust_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// The library item and method names left after pruning `lib` behind
    /// the program `user`.
    fn left(user: &str, lib: &str) -> Vec<String> {
        let src = format!("{user}{lib}");
        let mut program = crate::parse(&src).program;
        prune(&mut program, &src, user.len());
        let mut out = Vec::new();
        for it in &program.items {
            match it {
                Item::Function(f) if f.span.offset >= user.len() => out.push(f.name.clone()),
                Item::ImplBlock(imp) => out.extend(imp.items.iter().filter_map(|ii| match ii {
                    ImplItem::Method(m) => Some(m.name.clone()),
                    _ => None,
                })),
                _ => {}
            }
        }
        out
    }

    const HEAP: &str = "// A Heap of one.\n\
        struct Heap {\n    x: i64,\n}\n\
        impl Heap {\n    fn crest(self) -> i64 {\n        self.x\n    }\n}\n\
        // Deque helpers: a deque_size call needs a Deque.\n\
        struct Deque {\n    x: i64,\n}\n\
        impl Deque {\n    fn size(self) -> i64 {\n        self.x\n    }\n}\n\
        fn deque_size(d: Deque) -> i64 {\n    d.size()\n}\n\
        fn plain(x: i64) -> i64 {\n    x\n}\n";

    /// A word in a comment, the program's or the library's, reaches nothing
    /// (B-2026-10-28-37).
    #[test]
    fn prune_ignores_words_in_comments() {
        assert_eq!(
            left("// the crest of the Heap\nfn main() {}\n", HEAP),
            ["plain"]
        );
        let user = "fn main() {\n    let h = Heap { x: 1 };\n    println(f\"{h.crest()}\");\n}\n";
        assert_eq!(left(user, HEAP), ["crest", "plain"]);
    }

    /// A free function taking a library type goes with that type, and stays
    /// when the program calls it by name.
    #[test]
    fn prune_drops_a_helper_over_an_unreached_type() {
        let deque = "fn main() {\n    let d = Deque { x: 1 };\n}\n";
        assert_eq!(left(deque, HEAP), ["size", "deque_size", "plain"]);
        let by_name = "fn main() {\n    deque_size(make());\n}\n";
        assert_eq!(left(by_name, HEAP), ["size", "deque_size", "plain"]);
    }

    /// A library trait's default named in [`ANSWERED_WHEN_SPELLED`] is kept,
    /// with an impl's own definition of it, only when spelled; an inherent
    /// method of that name is still always kept (B-2026-11-10-38).
    #[test]
    fn an_answered_name_keeps_a_trait_default_only_when_spelled() {
        let lib = "trait Walk {\n    fn next(self) -> i64;\n    fn count(self) -> i64 {\n        0\n    }\n}\n\
            struct W {\n    x: i64,\n}\n\
            impl Walk for W {\n    fn next(self) -> i64 {\n        self.x\n    }\n    fn count(self) -> i64 {\n        1\n    }\n}\n\
            impl W {\n    fn last(self) -> i64 {\n        self.x\n    }\n}\n";
        let trait_methods = |user: &str| {
            let src = format!("{user}{lib}");
            let mut program = crate::parse(&src).program;
            prune(&mut program, &src, user.len());
            program
                .items
                .iter()
                .filter_map(|it| match it {
                    Item::TraitDef(t) => Some(t.items.iter().filter_map(|ti| match ti {
                        TraitItem::Method(m) => Some(m.name.clone()),
                        _ => None,
                    })),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>()
        };
        let unspelled = "fn main() {\n    let w = W { x: 1 };\n}\n";
        assert_eq!(left(unspelled, lib), ["next", "last"]);
        assert_eq!(trait_methods(unspelled), ["next"]);
        let spelled = "fn main() {\n    let w = W { x: 1 };\n    w.count();\n}\n";
        assert_eq!(left(spelled, lib), ["next", "count", "last"]);
        assert_eq!(trait_methods(spelled), ["next", "count"]);
    }

    /// [`ANSWERED_WHEN_SPELLED`] narrows [`ALWAYS_KEPT`], so each of its names
    /// is one of those.
    #[test]
    fn answered_names_are_always_kept_names() {
        for n in ANSWERED_WHEN_SPELLED {
            assert!(ALWAYS_KEPT.contains(n), "{n} is not in ALWAYS_KEPT");
        }
    }

    /// The trait methods left after pruning `lib` behind `user`.
    fn trait_methods_left(user: &str, lib: &str) -> Vec<String> {
        let src = format!("{user}{lib}");
        let mut program = crate::parse(&src).program;
        prune(&mut program, &src, user.len());
        let mut out = Vec::new();
        for it in &program.items {
            if let Item::TraitDef(t) = it {
                out.extend(t.items.iter().filter_map(|ti| match ti {
                    TraitItem::Method(m) => Some(m.name.clone()),
                    _ => None,
                }));
            }
        }
        out
    }

    /// `Iterator.eq` is a default every kept iterator impl copies, so it is
    /// kept only for a program that names it, not for every `==`
    /// (B-2026-11-10-26). An operator trait's `eq` stays pinned.
    #[test]
    fn iterator_comparisons_are_kept_only_when_called() {
        let lib = "trait Iterator {\n    fn next(mut ref self) -> i64;\n    \
            fn eq(own self, other: own i64) -> bool {\n        true\n    }\n}\n\
            trait PartialEq {\n    fn eq(self, other: i64) -> bool {\n        true\n    }\n}\n";
        let eq_op = "fn main() {\n    println(f\"{1 == 1}\");\n}\n";
        assert_eq!(trait_methods_left(eq_op, lib), ["next", "eq"]);
        let called = "fn main() {\n    let v = [1];\n    v.iter().eq(v.iter());\n}\n";
        assert_eq!(trait_methods_left(called, lib), ["next", "eq", "eq"]);
    }

    /// A library method the MIR builder or backend names in a string literal
    /// may be called without the program spelling it, so pruning must never
    /// drop it: every such name is in [`ALWAYS_KEPT`].
    #[test]
    fn library_methods_named_by_the_compiler_are_always_kept() {
        let mut defined: FxHashSet<String> = FxHashSet::default();
        for (_, text) in crate::prelude::LIBRARY_SOURCES {
            let mut rest = *text;
            while let Some(i) = rest.find("fn ") {
                let name: String = rest[i + 3..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                // A free function (`fn` at the start of a line) is always
                // kept, so only methods count.
                let at_line_start = text[..text.len() - rest.len() + i]
                    .rsplit('\n')
                    .next()
                    .is_some_and(|l| l.trim_start() == l && (l.is_empty() || l == "pub "));
                if !name.is_empty() && !at_line_start {
                    defined.insert(name);
                }
                rest = &rest[i + 3..];
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![root.join("typed_hir.rs")];
        rust_files(&root.join("mir"), &mut files);
        rust_files(&root.join("backend/mir"), &mut files);
        let kept: FxHashSet<&str> = ALWAYS_KEPT.iter().copied().collect();
        let mut missing: Vec<String> = Vec::new();
        for f in files {
            let src = std::fs::read_to_string(&f).unwrap();
            // Every `"ident"` in the file, wherever it sits.
            let b = src.as_bytes();
            for (i, _) in src.match_indices('"') {
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                if j > i + 1 && j < b.len() && b[j] == b'"' {
                    let lit = &src[i + 1..j];
                    if defined.contains(lit)
                        && !kept.contains(lit)
                        && !missing.iter().any(|m| m == lit)
                    {
                        missing.push(lit.to_string());
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "library methods the compiler names but ALWAYS_KEPT lacks: {missing:?}"
        );
    }
}
