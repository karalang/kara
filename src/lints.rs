//! Lint registry + lint-level data types.
//!
//! Implements the v1 surface of `design.md § Lint Level Attributes`:
//! the four lint-level attributes (`#[allow]`, `#[warn]`, `#[deny]`,
//! `#[expect]`), the central lint registry enumerating named lints
//! with default levels, and the data types the parser/resolver use
//! to attach lint-level overrides to AST items.
//!
//! **Scope of slice 1+2+3 (this module).**
//!
//! - Defines `LintLevel`, `LintLevelOverride`, and `LintInfo`.
//! - Defines the v1 starter set of 15 lint names with their
//!   default levels. The name set is closed at the registry — new
//!   lints are added here, not invented at use sites.
//! - Provides `lint_by_name` lookup so the parser can decide
//!   whether a name in `#[allow(NAME)]` is known.
//!
//! **Out of scope for this slice.** The scope cascade (slice 4 of
//! the parent entry — walking outer attributes when emitting a
//! lint), `#[expect]` semantics (slice 5 — tracking whether the
//! lint fired anywhere in the attributed scope), the
//! `unknown_lint` warning emission (parser-time unknown lints are
//! currently silently accepted so `#[allow(removed_lint)]` from
//! older code keeps building — see "Naming" in design.md), and
//! the per-warning lint-name carryover into structured diagnostic
//! output (slice 7) all land in follow-up slices.

use crate::token::Span;

/// The level a lint attribute among `attrs` (`#[allow(name)]`, `#[warn]`,
/// `#[deny]`, `#[expect]`) gives the lint `name`; the last one wins.
pub fn attr_level(attrs: &[crate::ast::Attribute], name: &str) -> Option<LintLevel> {
    attrs.iter().rev().find_map(|a| {
        let level = ["allow", "warn", "deny", "expect"]
            .into_iter()
            .find_map(|k| a.is_bare(k).then(|| LintLevel::from_attr_name(k)).flatten())?;
        a.args
            .iter()
            .any(|arg| {
                arg.name.as_deref() == Some(name)
                    || matches!(
                        arg.value.as_ref().map(|v| &v.kind),
                        Some(crate::ast::ExprKind::Identifier(n)) if n == name
                    )
            })
            .then_some(level)
    })
}

/// The four level overrides per `design.md § Lint Level
/// Attributes`. `Expect` carries cleanup-tracking semantics in
/// slice 5; today it is structurally identical to `Allow` at
/// parse time (suppresses the lint) and exists so the spec's
/// surface compiles round-trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LintLevel {
    Allow,
    Warn,
    Deny,
    Expect,
}

impl LintLevel {
    /// The attribute name (`"allow"`, `"warn"`, `"deny"`,
    /// `"expect"`) that introduces this level. Used by parser-side
    /// dispatch (the four `#[...]` attribute names map 1:1 here).
    pub fn from_attr_name(name: &str) -> Option<Self> {
        match name {
            "allow" => Some(Self::Allow),
            "warn" => Some(Self::Warn),
            "deny" => Some(Self::Deny),
            "expect" => Some(Self::Expect),
            _ => None,
        }
    }

    pub fn as_attr_name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Warn => "warn",
            Self::Deny => "deny",
            Self::Expect => "expect",
        }
    }
}

/// One `(level, lint-name)` pair extracted from a lint-level
/// attribute. `#[allow(deprecated, rc_fallback)]` produces two
/// overrides, both `LintLevel::Allow`, with `lint` set to
/// `"deprecated"` and `"rc_fallback"` respectively. `span` points
/// at the lint-name token inside the attribute parens so the
/// scope-cascade diagnostic (slice 4) can underline the precise
/// authoring site.
#[derive(Debug, Clone)]
pub struct LintLevelOverride {
    pub span: Span,
    pub level: LintLevel,
    pub lint: String,
}

/// Per-lint metadata in the central registry. `default_level` is
/// the level the lint emits at when no override is in scope.
/// `description` is the short blurb surfaced by `karac lint --list`
/// (post-v1; today the field exists for future use and as a
/// reviewer-friendly identifier).
#[derive(Debug, Clone, Copy)]
pub struct LintInfo {
    pub name: &'static str,
    pub default_level: LintLevel,
    pub description: &'static str,
}

/// The v1 starter set of named lints per `design.md § Lint Level
/// Attributes > Built-in lints (v1 starter set)`. The list is
/// closed — adding a new lint requires a new entry here so the
/// registry stays the single source of truth.
///
/// `unsafe_op_in_unsafe_fn` is intentionally absent: per the spec
/// it is a *hard rule*, not a lint, and the four lint-level
/// attributes are rejected on it (slice 6 enforcement).
pub const STARTER_LINTS: &[LintInfo] = &[
    LintInfo {
        name: "deprecated",
        default_level: LintLevel::Warn,
        description: "Use of an item annotated with `#[deprecated]`.",
    },
    LintInfo {
        name: "unstable_api",
        default_level: LintLevel::Warn,
        description:
            "Use of an item annotated with `#[unstable]` — the API surface may change \
             before 1.0. Opt in with `#[allow(unstable_api)]` on the enclosing item \
             or globally via `[lints].allow_unstable_api = true` in `kara.toml`.",
    },
    LintInfo {
        name: "map_value_clone_reinsert",
        default_level: LintLevel::Warn,
        description: "A map's container VALUE is extended by clone-modify-reinsert, which \
             copies the whole value on every append and makes building the map O(k\u{b2}) in \
             occurrences per key. `entry(k).or_insert(..)` returns a `mut ref` into the \
             map's own slot and appends in place.",
    },
    LintInfo {
        name: "rc_fallback",
        default_level: LintLevel::Warn,
        description: "An owned binding fell back to RC because a closure or borrow conflict made stack ownership infeasible.",
    },
    LintInfo {
        name: "mutual_recursion_note",
        default_level: LintLevel::Warn,
        description: "Per-SCC mutual recursion advisory — the effect ceiling spans a recursion group.",
    },
    LintInfo {
        name: "module_mut_binding",
        default_level: LintLevel::Warn,
        description: "A module-level `let mut` binding is mutable global state (default profile).",
    },
    LintInfo {
        name: "prelude_shadow",
        default_level: LintLevel::Warn,
        description: "A user type declaration takes a prelude type's name; built-in paths keyed on that name no longer apply to it.",
    },
    LintInfo {
        name: "acronym_case",
        default_level: LintLevel::Warn,
        description: "A Type name writes an acronym in capitals (design.md §3 CN-4): \
             `HTTPClient` for `HttpClient`, `IOError` for `IoError`.",
    },
    LintInfo {
        name: "unused_doc_comment",
        default_level: LintLevel::Warn,
        description: "A `///` doc comment that documents nothing (design.md §3 Doc comments): \
             a statement, an `impl` block or nothing follows it, or a blank line separates it \
             from the item. The text is discarded.",
    },
    LintInfo {
        name: "unreachable_errdefer",
        default_level: LintLevel::Warn,
        description: "An `errdefer` in a function whose return type is neither `Result` nor \
             `Option` (design.md §10 Rules): there is no failure exit, so it never runs.",
    },
    LintInfo {
        name: "redundant_suffix",
        default_level: LintLevel::Warn,
        description: "A numeric literal's explicit suffix matches the context's inferred type.",
    },
    LintInfo {
        name: "later_track",
        default_level: LintLevel::Warn,
        description: "A feature core-semantics.md §13 leaves to a later track (`#[gpu]`, `comptime` beyond `#[derive]`), which compiles as ordinary code today.",
    },
    LintInfo {
        name: "dollar_interpolation",
        // Allow by default: over the corpus, kara-katas and examples every
        // hit (9, in three apps) was a sigil that is meant as text, Mongo's
        // `"$id"`, PHP's `"$sql"`, a JSON `"$call"` key (B-2026-11-24-47).
        default_level: LintLevel::Allow,
        description: "`$name` or `${expr}` in a plain string literal where `name` (every name in \
             `expr`) is a binding in scope: Kāra interpolates only in an f-string, so the text \
             prints as written. `karac fix` writes the f-string.",
    },
    LintInfo {
        name: "nil_coalesce_arithmetic",
        default_level: LintLevel::Warn,
        description: "`a ?? 0 + c` over a number: `??` binds loosest, so the `+ c` applies \
             only to the fallback `0`. Fires when the fallback is unparenthesized arithmetic \
             starting with a number literal; `karac fix` writes `(a ?? 0) + c`.",
    },
    LintInfo {
        name: "entry_copy_let_mut",
        default_level: LintLevel::Warn,
        description: "`let mut v = m.entry(k).or_insert(x)`: `or_insert` gives a `mut ref`, and              `let mut` of a reference to a `Copy` value copies it, so writes to `v` never reach              the map. Write `let v = ...; *v += 1` or annotate `let mut v: mut ref T`.",
    },
    LintInfo {
        name: "usize_outside_ffi",
        default_level: LintLevel::Warn,
        description: "An `as usize` or `as isize` cast used as an index or bound by a `let`, in a program with no FFI surface (no \
             `extern` item, `#[repr]` struct or raw pointer) and no `usize` type of its own: `usize` and `isize` are for FFI \
             signatures, and Kāra writes sizes, lengths, counts and indices as `i64` \
             (design.md §5). `karac fix` writes `as i64`, or drops a narrow index cast.",
    },
    LintInfo {
        name: "reexport_narrower_than_pub",
        default_level: LintLevel::Warn,
        description: "A `pub import` of an item that is not `pub`: a re-export never widens \
             visibility (design.md § Re-exports), so the name is a package-internal alias and \
             dependents cannot import it. Make the item `pub` to export it, or drop the `pub` \
             from the import.",
    },
    LintInfo {
        name: "redundant_cast",
        default_level: LintLevel::Warn,
        description: "An `as` cast to the type its operand already has.",
    },
    LintInfo {
        name: "vec_per_element",
        default_level: LintLevel::Warn,
        description: "`Vec.filled(n, [a, b])` whose rows are only indexed: the list literal is a `Vec` per element; `[v; N]` is an inline `Array`.",
    },
    LintInfo {
        name: "redundant_clone",
        default_level: LintLevel::Warn,
        description: "`f(x.clone())` where `f`'s parameter only borrows: the call can borrow `x` itself.",
    },
    LintInfo {
        name: "redundant_alias_bound",
        default_level: LintLevel::Warn,
        description: "A bound on a type alias's parameter that the aliased type already requires (`type Sk[T: Ord] = SortedMap[T, i32]`).",
    },
    LintInfo {
        name: "unused_mut",
        default_level: LintLevel::Warn,
        description: "A `let mut` binding that nothing writes, assigns through or borrows as `mut`.",
    },
    LintInfo {
        name: "lossless_cast",
        default_level: LintLevel::Warn,
        description: "An `as` cast whose lossless widening happens implicitly where it stands (a binding, argument or return of the target type).",
    },
    LintInfo {
        name: "float_in_serialized_type",
        default_level: LintLevel::Warn,
        description: "A `f32`/`f64` field appears in a `#[derive(Serialize)]` type — IEEE NaN equality may break round-trip.",
    },
    LintInfo {
        name: "f16_software_emulated",
        default_level: LintLevel::Warn,
        description: "`f16` arithmetic on a target without native half-precision support is software-emulated.",
    },
    LintInfo {
        name: "pure_loop_in_par",
        default_level: LintLevel::Warn,
        description: "A loop inside a `par { }` branch has no effect boundary, so cooperative cancellation cannot be observed inside it.",
    },
    LintInfo {
        name: "undocumented_unsafe",
        default_level: LintLevel::Warn,
        description: "An `unsafe { }` block or `unsafe fn` declaration is missing a SAFETY: doc comment.",
    },
    LintInfo {
        name: "malformed_diagnostic_attribute",
        default_level: LintLevel::Warn,
        description: "A `#[diagnostic::*]` attribute has the wrong shape — accepted but ignored.",
    },
    LintInfo {
        name: "unfulfilled_lint_expectation",
        default_level: LintLevel::Warn,
        description: "An `#[expect(NAME)]` attribute did not see the named lint fire in its attributed scope.",
    },
    LintInfo {
        name: "unknown_lint",
        default_level: LintLevel::Warn,
        description: "A lint-level attribute names a lint the compiler does not recognise.",
    },
    LintInfo {
        // phase-8-stdlib-floor item 5 / 9. Registered so
        // `#[allow(derive_clone_allocates)]` is a recognised lint name (no
        // `unknown_lint` warning); the diagnostic itself is a hard error
        // (`E_DERIVE_CLONE_ALLOCATES`) emitted directly under
        // `panic_on_alloc_failure = false`, and the `#[allow]` suppression is
        // honoured by the derive-clone validator reading the type's
        // `lint_overrides`. `Deny` reflects its error class.
        name: "derive_clone_allocates",
        default_level: LintLevel::Deny,
        description: "A `#[derive(Clone)]` type's synthesized `clone` may panic on allocation failure under `panic_on_alloc_failure = false`.",
    },
    LintInfo {
        name: "unreachable_arm",
        default_level: LintLevel::Warn,
        description:
            "A match arm pattern is fully covered by an earlier (unguarded) arm, so its body \
             can never execute.",
    },
    LintInfo {
        // design.md § Exhaustiveness (B-2026-11-16-245): `if let` / `while
        // let` test a pattern expected to be refutable.
        name: "irrefutable_let_pattern",
        default_level: LintLevel::Warn,
        description:
            "An `if let`, `while let` or `let ... else` pattern matches every value of its type, so the \
             `else` is unreachable or the loop never ends by a failed match.",
    },
    LintInfo {
        name: "refinement_domain_too_wide",
        default_level: LintLevel::Warn,
        description:
            "A match scrutinee is a bounded integer refinement whose domain (B − A) exceeds \
             1024, so exhaustiveness requires a wildcard arm instead of enumerating the range; \
             consider an `enum` for a domain that large.",
    },
    LintInfo {
        name: "missing_non_exhaustive",
        default_level: LintLevel::Deny,
        description:
            "A stdlib `pub enum` whose name ends in `Error` lacks `#[non_exhaustive]`, blocking \
             future variant additions across packages without a source break.",
    },
    // Slice 4b cross-cutting — registry entries for the per-module
    // lint names so CLI `-A`/`-W`/`-D`/`-F` fall-through works for
    // them and so source-level `#[allow(NAME)]` doesn't trigger
    // spurious `unknown_lint` warnings. The lint *emitters* live in
    // dedicated modules (`must_use_lint`, `missing_must_use_lint`,
    // `logical_lint`, `ffi_lint`); registering the names here makes
    // the cascade walker treat them like any other registered lint.
    LintInfo {
        name: "must_use",
        default_level: LintLevel::Warn,
        description:
            "Discarded value of an implicitly-must-use type (`Result[T, E]` or `Option[T]`) \
             at statement position — silently dropping the value abandons the error / absence \
             branch the author meant to handle.",
    },
    LintInfo {
        name: "missing_must_use",
        default_level: LintLevel::Warn,
        description:
            "A stdlib `pub fn` returns an iterator-shaped or new-value-from-self value but \
             lacks `#[must_use]` — discarding the return drops the work without surfacing.",
    },
    LintInfo {
        name: "missing_track_caller",
        default_level: LintLevel::Warn,
        description:
            "A stdlib `pub fn` with `panics` in its effect set lacks `#[track_caller]` — \
             callers will see the panic point at the stdlib frame rather than at their own \
             call site.",
    },
    LintInfo {
        name: "ambiguous_not_comparison",
        default_level: LintLevel::Warn,
        description:
            "`not` is adjacent to a comparison operator (`not x == y` parses as `(not x) == y`); \
             disambiguate with explicit parentheses.",
    },
    LintInfo {
        name: "len_saturating_sub",
        default_level: LintLevel::Warn,
        description: "`x.len().saturating_sub(n)` (or `count()`): a length is an `i64`, so \
             this clamps at `i64.MIN`, not at 0 as Rust's `usize` does. `karac fix` writes \
             `(x.len() - n).max(0)`.",
    },
    LintInfo {
        name: "self_rebinding",
        default_level: LintLevel::Warn,
        description: "A `let` that binds names to themselves and nothing else (`let n = n;`, \
             what `karac fix` leaves of Rust's `let n = n as i64;`), where none of them is \
             `mut`. `karac fix` deletes it.",
    },
    LintInfo {
        name: "weak_read_unwrap",
        default_level: LintLevel::Warn,
        description:
            "`.unwrap()` directly on a `weak` read (`node.parent.unwrap()`, \
             `w.upgrade().unwrap()`): the read is `None` once the referent is gone, so the \
             invariant that keeps it alive belongs at the use site as `.expect(\"…\")` \
             (design.md § Cycles and `weak`, Ergonomics). On any other `Option` the same \
             rewrite is an editor code action, never this warning.",
    },
    LintInfo {
        name: "borrow_projection_copy",
        default_level: LintLevel::Warn,
        description:
            "A non-`Copy` field read out of a BORROWED value (`let m = s.r;` where \
             `s: ref S`) mints an implicit copy — the heap is allocated again and any \
             user `Drop` body runs a second time, neither of which is visible at the \
             read. `.clone()` says the same thing out loud where the type has one. \
             A core rule (core-semantics.md §4.1), so always an error.",
    },
    LintInfo {
        name: "for_element_drop_copy",
        default_level: LintLevel::Deny,
        description:
            "An element of a `for` loop over a BORROWED collection (`for g in v`), or a field \
             of one, is stored (`let`, `push`, `return`, a tuple, `vec!`, a variant \
             constructor) while its type runs a user `Drop` body. A bare `for` borrows, so the \
             move is an implicit copy and the body runs twice: once for the copy and once from \
             the collection. A by-value call argument is not covered: a discarding callee \
             receives it without a copy. Write `.clone()` where the type has one, or \
             use the element in place. `String` and plain-struct elements are left to \
             `borrow_projection_copy`. A core rule, so always an error.",
    },
    LintInfo {
        name: "partial_move_of_drop_enum",
        default_level: LintLevel::Deny,
        description:
            "A payload is moved out of an ENUM VARIANT whose enum has its own `impl Drop` \
             (`match x { Option.Some(K.A(r)) => acc.push(r) }`, `let Option.Some(K.A(r)) = x \
             else { .. }`): the enum sibling of `partial_move_of_drop_struct`. The enum stays \
             bound and still reaches its destructor, so whether its drop body runs would \
             depend on what the arm does with the payload. It fires only where the payload \
             is consumed; reading it in place is fine. Clone the payload, or match on a \
             reference and use it in place. A core rule, so always an error.",
    },
    LintInfo {
        name: "partial_move_of_drop_struct",
        default_level: LintLevel::Deny,
        description:
            "A field is moved out of a struct that has its own `impl Drop` (`let m = h.r;`, \
             `match h { H { r, .. } }`). design.md § Part 8 `Drop` rejects the shape: the \
             struct stays bound and still reaches its destructor, so the drop body would run \
             over a half-moved value. The rule fires at every position that CONSUMES the \
             projection (`let` and assignment right-hand sides, `return`, a block, `if` or \
             `match` tail, a call or method argument, a struct, tuple or array literal \
             element, `Vec.push`, and a `Some` / `Ok` / `Err` payload); the `w.r` in \
             `println(w.r.s)` moves nothing and is not reported. Clone the field, or borrow \
             it. A core rule, so always an error.",
    },
    LintInfo {
        name: "chained_field_receiver",
        default_level: LintLevel::Deny,
        description:
            "A method call or index whose receiver is a field chain of depth >= 2 \
             (`e.doc.lines.len()`), a shape the compiled backend does not build in the \
             checks this lint runs in; bind the inner field to a temporary. \
             Deny by default because the program cannot compile; `-A` it for interp-only code.",
    },
    LintInfo {
        name: "escaping_closure",
        default_level: LintLevel::Deny,
        description:
            "A capturing closure escapes in a shape the compiled backend does not build in \
             the checks this lint runs in (stored into an escaping struct or collection, an \
             unbound `make(..)` use, a branch return, …): the build would fail with \
             E_ESCAPING_CLOSURE_NOT_YET. The lint uses the build's own escape analysis, so \
             check and build agree. Deny by default because the program cannot compile; `-A` \
             it for interpreter-only code.",
    },
    LintInfo {
        name: "ffi_float_eq",
        default_level: LintLevel::Warn,
        description:
            "An `extern \"C\"` function returning a float is directly compared with `==` or `!=`; \
             FFI floats may not round-trip exactly, so prefer an epsilon comparison.",
    },
    LintInfo {
        name: "return_clause_on_fn",
        default_level: LintLevel::Warn,
        description: "A function returning a bare `dyn` or function type with no clause of its own \
             is followed by its own `with` clause, which leaves the returned value with every \
             effect. Write `-> (dyn T with X)` to give the value the clause, or `-> (dyn T) with \
             X` to keep it the function's (design.md § `dyn Trait`).",
    },
    LintInfo {
        name: "unused_effect",
        default_level: LintLevel::Allow,
        description: "A function's `with` clause names an effect its body never performs. A \
             declaration may reserve one, so a library can add it later without breaking callers; \
             turn this on to find the ones that are not meant (design.md § Effects).",
    },
    // `unused_variable` (B-2026-11-20-146), reported with the style lints
    // below and off by default as they are.
    LintInfo {
        name: "unused_variable",
        default_level: LintLevel::Allow,
        description: "A `let`, `for` or pattern binding that nothing names again. A name that \
             starts with `_` is unused on purpose and is not reported (design.md § Naming, \
             CN-5); `karac fix` writes the `_`, which keeps the binding and its value's \
             lifetime.",
    },
    LintInfo {
        name: "inferred_dependency_effects",
        default_level: LintLevel::Warn,
        description: "The package imports a dependency whose manifest sets `public_effects = \
             \"inferred\"`. That dependency's public functions declare no effects: the compiler \
             infers them from their bodies, so they are not part of its API contract and any \
             release of it can change them (design.md § Effects).",
    },
    // The five style lints of design.md § `karac fix` and `karac explain`
    // (B-2026-11-05-31), reported from source text by `crate::style_lints`.
    // Off by default in `check`, `build` and `run`; `karac fix` turns them
    // on, and `-W NAME` or `#[warn(NAME)]` shows them.
    LintInfo {
        name: "qualified_prelude_variant",
        default_level: LintLevel::Allow,
        description: "A prelude variant written with its type (`Option.Some(x)`, \
             `Result.Err(e)`), whose canonical spelling is bare. `karac fix` drops the \
             qualifier.",
    },
    LintInfo {
        name: "counter_while_loop",
        default_level: LintLevel::Allow,
        description: "A `while` loop counts a fresh variable up by one to a bound; \
             `for i in a..b` says the same. `karac fix` rewrites it.",
    },
    LintInfo {
        name: "manual_compound_assign",
        default_level: LintLevel::Allow,
        description: "`x = x + e` on a number is `x += e` (and so for `-`, `*`, `/`, `%`). \
             `karac fix` rewrites it.",
    },
    LintInfo {
        name: "needless_return",
        default_level: LintLevel::Allow,
        description: "A function body ends in `return e;`; its last expression `e` is \
             already its value. `karac fix` drops the `return` and the `;`.",
    },
    LintInfo {
        name: "redundant_literal_method",
        default_level: LintLevel::Allow,
        description: "`.to_string()` on a string literal (already a `String`), or `.iter()` \
             on an array literal a `for` iterates (`for` borrows the items itself). \
             `karac fix` removes the call.",
    },
    LintInfo {
        name: "redundant_ref_param",
        default_level: LintLevel::Allow,
        description: "`ref` on a parameter's type: a parameter borrows by default, so \
             `x: ref T` means `x: T` (design.md § Parameter modes). `karac fix` removes it.",
    },
];

/// Look up a lint by its registered name. Returns `None` for
/// names not in the v1 starter set — the parser uses this to
/// decide whether `#[allow(NAME)]` references a known lint.
pub fn lint_by_name(name: &str) -> Option<&'static LintInfo> {
    STARTER_LINTS.iter().find(|info| info.name == name)
}

/// The registered lint a mistyped name is closest to, if one is within
/// the did-you-mean distance, so an unknown-lint diagnostic can name
/// the candidate (and, in source, rename to it) instead of only
/// pointing at the registry. Sorted, so a tie breaks alphabetically
/// rather than by registry order.
pub fn close_lint_name(name: &str) -> Option<&'static str> {
    let mut candidates: Vec<&str> = STARTER_LINTS.iter().map(|info| info.name).collect();
    candidates.sort_unstable();
    let close = crate::edit_distance::suggest_similar(name, &candidates)?;
    STARTER_LINTS
        .iter()
        .map(|info| info.name)
        .find(|candidate| *candidate == close)
}

/// CLI build-wide lint level overrides — set via `-A NAME` /
/// `-W NAME` / `-D NAME` / `-F NAME` flags (slice 4b polish).
///
/// **Resolution order.** The cascade reader
/// [`crate::typechecker::TypeChecker::effective_lint_level`] walks
/// the per-item `lint_override_stack` innermost-first; on a miss it
/// consults `level_for(lint, registry_default)` here. So a source
/// `#[allow(NAME)]` always wins over a CLI `-D NAME` — the spec's
/// intent is that the inner scope is the most specific authority.
///
/// **`-D warnings` catch-all.** Stored as a separate boolean rather
/// than expanding into per-lint overrides at parse time so its
/// scope (every registry-default-`Warn` lint) can be computed
/// lazily and so a later per-name `-A NAME` flag interacts cleanly
/// (per-name beats catch-all when both name the same lint).
///
/// **`-F NAME` (forbid).** Acts as `-D NAME` *and* additionally
/// rejects any inner `#[allow(NAME)]` with
/// `error[E_FORBIDDEN_LINT_ALLOW]`. Forbidden names land in both
/// `levels` (mapped to `Deny`) and `forbidden`; the typechecker's
/// pre-pass consults `forbidden` to emit the rejection.
#[derive(Debug, Default, Clone)]
pub struct CliLintOverrides {
    /// Per-lint-name level set by `-A NAME` / `-W NAME` /
    /// `-D NAME` / `-F NAME`. Repeated flags for the same name
    /// last-write-wins. `-F NAME` writes `Deny` here and also
    /// records the name in `forbidden`.
    pub levels: std::collections::HashMap<String, LintLevel>,
    /// Names mentioned by `-F NAME` (forbid). The typechecker's
    /// `emit_forbidden_lint_allow_errors` pre-pass emits a hard
    /// error at any source-level `#[allow(NAME)]` whose target name
    /// is in this set. Membership is independent of `levels` — the
    /// `Deny` mapping there drives the cascade severity; this set
    /// drives the inner-`#[allow]` rejection.
    pub forbidden: std::collections::HashSet<String>,
    /// `-D warnings` was set on the command line — every
    /// registry-default-`Warn` lint is promoted to `Deny` on
    /// cascade fall-through. Subordinate to per-name CLI flags and
    /// to source-level `#[allow]` (both win over this).
    pub deny_warnings: bool,
    /// The v2 core rules are in force (`karac check` / `karac fix`; see
    /// `Pipeline::strict_core` in `src/cli.rs`). Not a lint level: it rides
    /// here because this is the one carrier already threaded from the CLI
    /// into the typechecker. It changes what `borrow_projection_copy` treats
    /// as a move out of a borrow (a borrowed `match` scrutinee is not one,
    /// `docs/core-semantics.md` §4.6) and how it words the error.
    pub strict_core: bool,
    /// A legacy command reusing the check driver (the non-`llvm` `karac
    /// build` fallback). `Pipeline::strict_core` leaves the v2 core rules
    /// off for it, so `build` keeps tolerating what legacy accepts.
    pub legacy_core: bool,
    /// A legacy tree check run in front of a v2 command (`karac run` and
    /// `karac test` on a package): `ref` takes any named place, as the v2
    /// core does (core-semantics §5.1), and not only `ref v[i]`, the legacy
    /// backends' limit. Nothing else of the strict core is turned on, so the
    /// check adds no refusal the v2 pipeline behind it would not make
    /// (B-2026-10-22-28: a returned place writes its `ref`).
    pub core_places: bool,
    /// The dependency traits each file of a package does not have in scope
    /// (`crate::trait_scope`, B-2026-11-16-180). Not a lint either: the check of a
    /// package's combined source learns where each file sits through it.
    pub hidden_traits: crate::trait_scope::HiddenTraits,
}

/// The lints that report a v2 core rule (`docs/core-semantics.md` §3.7: a
/// move out of a borrowed place, or out of a type with a `Drop` body). Under
/// the strict commands they are errors that no `#[allow]`, `#[expect]` or
/// CLI flag can lower: the core has no program in which the move is legal.
pub const CORE_RULE_LINTS: &[&str] = &[
    "borrow_projection_copy",
    "for_element_drop_copy",
    "partial_move_of_drop_struct",
    "partial_move_of_drop_enum",
];

impl CliLintOverrides {
    /// Resolve the build-wide level for a lint after the per-item
    /// cascade missed. Returns `None` when no CLI flag mentions the
    /// lint and `-D warnings` does not apply — caller falls through
    /// to `registry_default`.
    pub fn level_for(&self, lint_name: &str, registry_default: LintLevel) -> Option<LintLevel> {
        if let Some(&lvl) = self.levels.get(lint_name) {
            return Some(lvl);
        }
        if self.deny_warnings && registry_default == LintLevel::Warn {
            return Some(LintLevel::Deny);
        }
        None
    }

    /// True when `-F NAME` named this lint — the typechecker
    /// pre-pass emits `E_FORBIDDEN_LINT_ALLOW` at any inner
    /// `#[allow(NAME)]`.
    pub fn is_forbidden(&self, lint_name: &str) -> bool {
        self.forbidden.contains(lint_name)
    }

    /// Convenience constructor — a single per-name override, no
    /// forbid, no catch-all. Lets tests express the common case
    /// without the `let mut o = Default::default(); o.levels.insert(...)`
    /// pattern that clippy's `field_reassign_with_default` flags.
    pub fn with_level(name: &str, level: LintLevel) -> Self {
        let mut levels = std::collections::HashMap::new();
        levels.insert(name.to_string(), level);
        Self {
            levels,
            ..Self::default()
        }
    }

    /// Convenience constructor — `-F NAME` shape: per-name `Deny`
    /// plus name in the `forbidden` set so inner `#[allow(NAME)]`
    /// is rejected.
    pub fn with_forbid(name: &str) -> Self {
        let mut levels = std::collections::HashMap::new();
        levels.insert(name.to_string(), LintLevel::Deny);
        let mut forbidden = std::collections::HashSet::new();
        forbidden.insert(name.to_string());
        Self {
            levels,
            forbidden,
            ..Self::default()
        }
    }

    /// Convenience constructor — `-D warnings` shape: catch-all
    /// flag only, no per-name overrides.
    pub fn with_deny_warnings() -> Self {
        Self {
            deny_warnings: true,
            ..Self::default()
        }
    }

    /// Phase-8 line 49 prereq 4 — merge a `[lints]` block from a
    /// `kara.toml` manifest into this override set. `allow_unstable_api
    /// = true` installs a per-name `Allow` for `unstable_api` so the
    /// cascade fall-through (after the per-item `lint_override_stack`
    /// misses) returns `Allow` and the use-site lint is suppressed
    /// build-wide. Source-level `#[deny(unstable_api)]` still wins
    /// because it lands earlier in the cascade. Manifest fields that
    /// are absent / false leave the corresponding entry untouched so
    /// later CLI flags layered on top still take effect.
    pub fn apply_manifest_lints(&mut self, lints: &crate::manifest::ManifestLints) {
        if lints.allow_unstable_api {
            // Only install when CLI hasn't already named the lint —
            // an explicit `-D unstable_api` on the CLI wins over the
            // manifest opt-in (CLI is more specific to this build).
            self.levels
                .entry("unstable_api".to_string())
                .or_insert(LintLevel::Allow);
        }
    }
}

/// The post-cascade severity for a per-module lint emission
/// (slice 4b cross-cutting helper). Each lint module —
/// `unsafe_lint`, `must_use_lint`, `missing_must_use_lint`,
/// `logical_lint`, `ffi_lint` — has its own `LintDiagnostic` shape
/// with a `Warning` / `Error` severity field. This enum is the
/// shared output type the cascade helper hands back, with a
/// `Suppress` variant covering the cases where the lint should not
/// emit at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleLintSeverity {
    /// Don't emit — `#[allow]` / `#[expect]` / CLI `-A` resolved
    /// the lint to silence.
    Suppress,
    /// Emit as a warning (the default for un-promoted Warn lints).
    Warn,
    /// Emit as an error — `#[deny]` / CLI `-D` promoted the lint.
    Deny,
}

/// Resolve the post-cascade severity for a per-module lint
/// emission given the in-source `#[allow]` / `#[deny]` / `#[expect]`
/// flags at the enclosing scope and the CLI build-wide overrides
/// (slice 4b cross-cutting).
///
/// **Precedence (innermost wins, matching the typechecker's
/// `effective_lint_level` rule):**
///
/// 1. Source `#[allow(NAME)]` → `Suppress`.
/// 2. Source `#[expect(NAME)]` → `Suppress`. **Note:** the per-module
///    lint walkers don't record fulfilment back into the typechecker's
///    `fulfilled_expectations` set, so an `#[expect]` whose firing
///    came from one of these modules will surface as `unfulfilled_lint_expectation`
///    at end-of-typecheck. Fixing this requires a fulfilment
///    side-channel from the lint modules into the typechecker —
///    deferred until a concrete need arises (cross-reference the
///    `[->]` sub-bullet under the parent lint-level epic).
/// 3. Source `#[deny(NAME)]` → `Deny`.
/// 4. CLI `-A` / `-W` / `-D` for this lint name → corresponding
///    severity.
/// 5. CLI `-D warnings` catch-all → `Deny` for default-`Warn` lints.
/// 6. Else → registry default level (`Warn` for un-registered names).
///
/// The order pins that source attributes always beat CLI flags —
/// the inner scope is the most specific authority.
/// The lint levels a list of attributes sets, for a position the parser
/// does not record them for (a struct field): each bare lint name under
/// `allow`, `warn`, `deny` or `expect`, in order. The parser reports a
/// malformed list where it scans one; here one is skipped.
pub fn levels_in(attrs: &[crate::ast::Attribute]) -> Vec<LintLevelOverride> {
    let mut out = Vec::new();
    for attr in attrs {
        if attr.path.len() != 1 {
            continue;
        }
        let Some(level) = LintLevel::from_attr_name(&attr.path[0]) else {
            continue;
        };
        for arg in &attr.args {
            if let (None, Some(v)) = (&arg.name, &arg.value) {
                if let crate::ast::ExprKind::Identifier(n) = &v.kind {
                    out.push(LintLevelOverride {
                        span: arg.span,
                        level,
                        lint: n.clone(),
                    });
                }
            }
        }
    }
    out
}

pub fn effective_level_for_module_lint(
    source_allow: bool,
    source_deny: bool,
    source_expect: bool,
    cli: &CliLintOverrides,
    lint_name: &str,
) -> ModuleLintSeverity {
    if source_allow || source_expect {
        return ModuleLintSeverity::Suppress;
    }
    if source_deny {
        return ModuleLintSeverity::Deny;
    }
    let registry_default = lint_by_name(lint_name)
        .map(|info| info.default_level)
        .unwrap_or(LintLevel::Warn);
    let resolved = cli
        .level_for(lint_name, registry_default)
        .unwrap_or(registry_default);
    match resolved {
        LintLevel::Allow | LintLevel::Expect => ModuleLintSeverity::Suppress,
        LintLevel::Warn => ModuleLintSeverity::Warn,
        LintLevel::Deny => ModuleLintSeverity::Deny,
    }
}

/// The severity of `lint` for a finding at `span`, for a lint that runs
/// outside the typechecker's attribute cascade: a CLI forbid; else the
/// innermost attribute naming the lint (the statement's, the statements
/// around it, the function's or method's, its impl block's); else the CLI
/// flags over the registry default. An `#[expect]` suppresses, as
/// [`effective_level_for_module_lint`] has it (B-2026-11-18-48: five lints
/// read only the CLI, so `#[allow]` / `#[deny]` on an item did nothing).
pub fn severity_at(
    program: &crate::ast::Program,
    span: &crate::token::Span,
    cli: &CliLintOverrides,
    lint_name: &str,
) -> ModuleLintSeverity {
    if cli.is_forbidden(lint_name) {
        return ModuleLintSeverity::Deny;
    }
    match crate::typechecker::attribute_lint_level_at(program, span, lint_name).map(|ov| ov.level) {
        Some(LintLevel::Allow | LintLevel::Expect) => ModuleLintSeverity::Suppress,
        Some(LintLevel::Warn) => ModuleLintSeverity::Warn,
        Some(LintLevel::Deny) => ModuleLintSeverity::Deny,
        None => effective_level_for_module_lint(false, false, false, cli, lint_name),
    }
}

#[cfg(test)]
mod emit_site_guard {
    //! A registered lint that nothing emits is a promise the compiler does not
    //! keep (B-2026-08-20-36).
    //!
    //! Registration is three fields — name, default level, description — and
    //! nothing tied any of them to a detection pass. Eight of the 28 lints were
    //! registered at `Warn`, advertised by `karac lint --list`, accepted in
    //! `#[allow(...)]`, and could never fire. design.md documented one of them
    //! (`redundant_suffix`) as live behaviour for as long as it did not exist.
    //!
    //! The check is the one from the filing row, promoted to a test: a lint's
    //! name must appear somewhere in `src/` OUTSIDE this registry. That is a
    //! proxy — a name could appear in a comment — but it is the right
    //! direction, because the failure it guards is a lint with NO mention at
    //! all, and it is cheap enough to run always.

    use std::collections::BTreeSet;
    use std::path::Path;

    /// Lints known to have no emit site, tracked in B-2026-08-21-2.
    ///
    /// This list may only ever SHRINK. A new entry means a lint was registered
    /// without its detection pass, which is exactly what this guard exists to
    /// stop; wire the lint instead. `redundant_suffix` was the ninth and came
    /// off the list when B-2026-08-20-36 implemented it.
    ///
    /// IT IS NOW EMPTY: every registered lint has an emit site. The last two
    /// left together — `f16_software_emulated` was wired (B-2026-08-22-7), and
    /// `implicit_clone` was REMOVED from the registry rather than wired
    /// (B-2026-08-22-8), because compiled Kāra was measured not to insert an
    /// implicit heap copy at any candidate site, so there was nothing for it to
    /// name. An empty list is the intended steady state, not a gap: a lint that
    /// cannot be wired belongs out of the registry, since `#[deny(...)]` on an
    /// unwired lint passes vacuously and reads as a guarantee.
    const KNOWN_UNWIRED: &[&str] = &[];

    fn rust_sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// Every registered lint is either emitted somewhere or listed as known
    /// debt. Nothing may be silently neither.
    #[test]
    fn every_registered_lint_is_emitted_or_declared_unwired() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&root, &mut files);
        let registry = root.join("lints.rs");
        let corpus: String = files
            .iter()
            .filter(|f| **f != registry)
            .filter_map(|f| std::fs::read_to_string(f).ok())
            .collect();
        assert!(
            corpus.len() > 100_000,
            "the source scan collected only {} bytes — it is not seeing src/",
            corpus.len()
        );

        let mut unwired: BTreeSet<&str> = BTreeSet::new();
        for lint in super::STARTER_LINTS {
            if !corpus.contains(lint.name) {
                unwired.insert(lint.name);
            }
        }
        let known: BTreeSet<&str> = KNOWN_UNWIRED.iter().copied().collect();

        let fresh: Vec<&&str> = unwired.difference(&known).collect();
        assert!(
            fresh.is_empty(),
            "these lints are REGISTERED but nothing emits them: {fresh:?}. \
             A registered lint is advertised by `karac lint --list` and \
             accepted in `#[allow(...)]`, so one that cannot fire is a promise \
             the compiler does not keep. Wire its detection pass, or add it to \
             KNOWN_UNWIRED and file a row."
        );

        let fixed: Vec<&&str> = known.difference(&unwired).collect();
        assert!(
            fixed.is_empty(),
            "these lints are listed in KNOWN_UNWIRED but now have an emit \
             site: {fixed:?}. Remove them from the list — a stale entry hides \
             the next real regression."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_set_has_no_duplicate_names() {
        let mut seen = std::collections::HashSet::new();
        for info in STARTER_LINTS {
            assert!(
                seen.insert(info.name),
                "duplicate lint name in registry: {}",
                info.name,
            );
        }
    }

    #[test]
    fn starter_set_covers_spec_listed_lints() {
        // Pin every lint name design.md § "Built-in lints (v1
        // starter set)" lists. Adding a name to the spec without
        // a registry entry breaks this test loudly.
        let required = [
            "deprecated",
            "unstable_api",
            "rc_fallback",
            "mutual_recursion_note",
            "module_mut_binding",
            "redundant_suffix",
            "redundant_cast",
            "lossless_cast",
            "unused_mut",
            "float_in_serialized_type",
            "f16_software_emulated",
            "pure_loop_in_par",
            "undocumented_unsafe",
            "malformed_diagnostic_attribute",
            "unfulfilled_lint_expectation",
            "unknown_lint",
            "missing_non_exhaustive",
            "unused_effect",
        ];
        for name in required {
            assert!(
                lint_by_name(name).is_some(),
                "spec-listed lint missing from registry: {name}",
            );
        }
    }

    #[test]
    fn cli_overrides_per_name_wins_over_registry_default() {
        let o = CliLintOverrides::with_level("unreachable_arm", LintLevel::Deny);
        assert_eq!(
            o.level_for("unreachable_arm", LintLevel::Warn),
            Some(LintLevel::Deny),
        );
    }

    #[test]
    fn cli_overrides_deny_warnings_promotes_default_warn() {
        let o = CliLintOverrides::with_deny_warnings();
        // A default-Warn lint promotes to Deny via the catch-all.
        assert_eq!(
            o.level_for("unreachable_arm", LintLevel::Warn),
            Some(LintLevel::Deny),
        );
        // A default-Deny lint (e.g. missing_non_exhaustive) is unaffected.
        assert_eq!(o.level_for("missing_non_exhaustive", LintLevel::Deny), None);
    }

    #[test]
    fn cli_overrides_per_name_wins_over_deny_warnings() {
        // `-A unreachable_arm` plus `-D warnings`: the per-name flag
        // wins (last-named-wins-by-specificity). Pins the precedence.
        let o = CliLintOverrides {
            deny_warnings: true,
            ..CliLintOverrides::with_level("unreachable_arm", LintLevel::Allow)
        };
        assert_eq!(
            o.level_for("unreachable_arm", LintLevel::Warn),
            Some(LintLevel::Allow),
        );
    }

    #[test]
    fn cli_overrides_empty_falls_through() {
        let o = CliLintOverrides::default();
        assert_eq!(o.level_for("anything", LintLevel::Warn), None);
        assert!(!o.is_forbidden("anything"));
    }

    #[test]
    fn effective_level_for_module_lint_source_allow_suppresses() {
        let cli = CliLintOverrides::default();
        let sev = effective_level_for_module_lint(true, false, false, &cli, "undocumented_unsafe");
        assert_eq!(sev, ModuleLintSeverity::Suppress);
    }

    #[test]
    fn effective_level_for_module_lint_source_expect_suppresses() {
        let cli = CliLintOverrides::default();
        let sev = effective_level_for_module_lint(false, false, true, &cli, "must_use");
        assert_eq!(sev, ModuleLintSeverity::Suppress);
    }

    #[test]
    fn effective_level_for_module_lint_source_deny_promotes() {
        let cli = CliLintOverrides::default();
        let sev = effective_level_for_module_lint(false, true, false, &cli, "ffi_float_eq");
        assert_eq!(sev, ModuleLintSeverity::Deny);
    }

    #[test]
    fn effective_level_for_module_lint_cli_deny_promotes_default_warn() {
        let cli = CliLintOverrides::with_level("must_use", LintLevel::Deny);
        let sev = effective_level_for_module_lint(false, false, false, &cli, "must_use");
        assert_eq!(sev, ModuleLintSeverity::Deny);
    }

    #[test]
    fn effective_level_for_module_lint_cli_allow_suppresses_default_warn() {
        let cli = CliLintOverrides::with_level("must_use", LintLevel::Allow);
        let sev = effective_level_for_module_lint(false, false, false, &cli, "must_use");
        assert_eq!(sev, ModuleLintSeverity::Suppress);
    }

    #[test]
    fn effective_level_for_module_lint_deny_warnings_catch_all_promotes() {
        let cli = CliLintOverrides::with_deny_warnings();
        let sev =
            effective_level_for_module_lint(false, false, false, &cli, "ambiguous_not_comparison");
        assert_eq!(sev, ModuleLintSeverity::Deny);
    }

    #[test]
    fn effective_level_for_module_lint_source_beats_cli() {
        // Source `#[allow]` should win over CLI `-D` per the cascade
        // precedence rule (inner scope is most specific).
        let cli = CliLintOverrides::with_level("must_use", LintLevel::Deny);
        let sev = effective_level_for_module_lint(true, false, false, &cli, "must_use");
        assert_eq!(sev, ModuleLintSeverity::Suppress);
    }

    #[test]
    fn effective_level_for_module_lint_no_overrides_defaults_to_warn() {
        let cli = CliLintOverrides::default();
        let sev = effective_level_for_module_lint(false, false, false, &cli, "undocumented_unsafe");
        assert_eq!(sev, ModuleLintSeverity::Warn);
    }

    #[test]
    fn cli_overrides_forbidden_flag_is_separate_from_levels() {
        let o = CliLintOverrides::with_forbid("deprecated");
        assert!(o.is_forbidden("deprecated"));
        assert!(!o.is_forbidden("unreachable_arm"));
        // Forbid also writes Deny into `levels` so the cascade
        // fall-through promotes the lint.
        assert_eq!(
            o.level_for("deprecated", LintLevel::Warn),
            Some(LintLevel::Deny),
        );
    }

    #[test]
    fn lint_level_round_trips_attribute_name() {
        for level in [
            LintLevel::Allow,
            LintLevel::Warn,
            LintLevel::Deny,
            LintLevel::Expect,
        ] {
            let n = level.as_attr_name();
            assert_eq!(LintLevel::from_attr_name(n), Some(level));
        }
        assert_eq!(LintLevel::from_attr_name("forbid"), None);
        assert_eq!(LintLevel::from_attr_name("deprecated"), None);
    }
}
