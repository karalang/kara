//! v2 core: a shared `ref` place is read-only (`docs/core-semantics.md`
//! §5.9). Writing through one — assigning a place reached through it,
//! calling a `mut ref self` method on it, or passing it as a `mut`
//! argument — is an error. A write through a `mut ref`, or through a handle
//! (`shared` / `par` value, `Rc`, `Arc`) whose `mut` fields carry their own
//! borrow flags (§6.2), is not.
//!
//! A pass over each function body, run by the strict commands only. The
//! place's type at each step of its projection chain comes from the typed
//! node table, so a binding that is a `ref` because of its declaration, its
//! parameter mode, a bare `for` (§4.6) or a `ref` pattern is all one case.
//!
//! Where the borrow's declaration says how to make it writable, the error
//! carries that edit for `karac fix`: a `ref` parameter becomes `mut ref`
//! (its call sites then get their own `mut` marker fix), a `ref self`
//! receiver becomes `mut ref self`, and a bare `for` over a `Vec` or array
//! iterates `.iter_mut()`.
//!
//! The same walk checks that a place a `for` loop iterates is not written
//! in the loop's body through the same binding (§5.6; §6.2 for a `mut` field
//! of a shared value): pushing to `self.items` inside `for x in self.items`.
//! A write through another handle to the same object is §6.2's run-time
//! check, not this one.
//!
//! And it checks function kinds (§9.6): a closure literal that writes a
//! captured binding is a `MutFn`, so passing it to a user function or method whose
//! parameter is a plain `Fn` is an error, as is passing a `MutFn` parameter
//! on to one, or a local bound to such a closure. A closure that moves a
//! capture out is an `OnceFn`, which the type checker already reports where
//! an `Fn` is expected (E0235). The removed capture prefixes are reported
//! here too, with the edit that deletes them, as are calls of the removed
//! `collect_all` and `collect_all_vec` (§11.7) and of the free `spawn`
//! (§11.1).

use super::*;
use crate::index_disjoint::{for_each_child_public, Child};

/// Builtin collection methods that write their receiver.
pub(super) const MUTATING_BUILTINS: &[&str] = &[
    "push",
    "pop",
    "insert",
    "remove",
    "clear",
    "truncate",
    "sort",
    "sort_by",
    "sort_desc",
    "sort_by_key",
    "reverse",
    "swap",
    "extend",
    "append",
    "retain",
    "drain",
    "dedup",
    "dedup_by",
    "dedup_by_key",
    "push_back",
    "push_front",
    "pop_back",
    "pop_front",
    "resize",
    "fill",
    "push_str",
    "set",
    "get_mut",
    "iter_mut",
    "entry",
];

struct Walk<'t, 'a> {
    tc: &'t TypeChecker<'a>,
    node_types: &'t FxHashMap<crate::ids::NodeId, (Type, u32)>,
    self_modes: &'t FxHashMap<String, SelfParam>,
    /// Bindings in scope, innermost last, with where each came from. A
    /// shadowing binding is pushed as `Owned`.
    scopes: Vec<Vec<Binding>>,
    /// Name -> binding positions, innermost last (B-2026-12-04-75).
    scope_index: FxHashMap<String, Vec<(usize, usize)>>,
    /// The function's receiver is `ref self`.
    self_read_only: bool,
    /// The edit that makes a `ref self` receiver `mut ref self`.
    self_fix: Option<FixIt>,
    errors: Vec<(Span, String, Option<FixIt>)>,
    /// Checking an assignment's target: a read-only `Slice[T]` on the way
    /// stops it. A method that writes a slice reports its own error.
    assigning: bool,
    /// The places enclosing `for` loops iterate, innermost last.
    borrowed: Vec<Borrowed>,
    /// Locals bound by `let name = ref <place>`: the local, and the place it
    /// borrows (root, path, through a handle). A `for` over a place inside
    /// such a local borrows that place for the whole loop.
    ref_lets: Vec<(Root, Root, Vec<Option<String>>, bool)>,
    /// The `if` / `match` branches the walk is inside (see `exclusive`).
    branches: Vec<(usize, usize)>,
    /// Conflicting writes to a borrowed place (§5.6, §6.2).
    conflicts: Vec<(Span, String, Option<FixIt>)>,
    /// Reads of a place a `mut ref` local borrows (§5.6). A write at the
    /// same place reports instead.
    read_conflicts: Vec<(Span, String)>,
    /// The place expressions already asked about a read, by address: each
    /// projection chain is asked once, as a whole.
    place_seen: FxHashSet<usize>,
    /// Offsets the current point cannot reach code past: the end of each
    /// `return` it is inside or about to run into. A use of a `ref` local
    /// there is on no path from here, so it does not keep the borrow live
    /// (§5.6; B-2026-10-15-31).
    dead_after: Vec<usize>,
    /// The program's own free functions by name, for the kind check at a
    /// call (§9.6). Library functions are not migrated to `MutFn` yet.
    fn_decls: &'t FxHashMap<String, &'a Function>,
    /// The program's own methods, keyed `Type.method`.
    method_decls: &'t FxHashMap<String, &'a Function>,
    /// Closure literals being walked, innermost last: the scope depth each
    /// starts at, and the first captured binding its body writes.
    closures: Vec<(usize, Option<String>)>,
    /// The captured binding each closure literal writes, by the closure's
    /// span offset.
    closure_writes: FxHashMap<usize, String>,
    /// The current function's `MutFn` parameters.
    mut_fn_params: FxHashSet<String>,
    /// Its parameters that reach a `MutFn` through any `ref`s or a generic
    /// bound (B-2026-11-19-141).
    reaches_mut_fn_params: FxHashSet<String>,
    /// Its `MutFn` parameters held by a shared borrow (a bare or `ref`
    /// one), with the edit that makes each `own` where there is one.
    shared_mut_fn_params: FxHashMap<String, Option<FixIt>>,
    /// Its `OnceFn` parameters held by a shared borrow: calling one moves
    /// it, which a borrow cannot (design.md §7: "A MutFn or OnceFn
    /// parameter is declared own"; B-2026-11-04-69).
    shared_once_fn_params: FxHashMap<String, Option<FixIt>>,
    /// Parameters typed by a generic `F` with a function-trait bound, and
    /// the `F` they name (B-2026-11-19-76).
    generic_fn_param_types: FxHashMap<String, String>,
    /// Calls of a `MutFn` through a shared borrow (§9.6).
    shared_mut_fn_calls: Vec<(Span, String, Option<FixIt>)>,
    /// See [`super::TypeCheckResult::mut_fn_local_calls`].
    mut_fn_local_calls: FxHashSet<SpanKey>,
    /// See [`super::TypeCheckResult::mut_fn_place_calls`].
    mut_fn_place_calls: FxHashSet<SpanKey>,
    /// The written type of each parameter and annotated `let`, by binding:
    /// where a `MutFn` in a collection is told from an `Fn` (§9.6).
    declared_types: Vec<((usize, usize), TypeExpr)>,
    /// See [`super::TypeCheckResult::receiver_write_calls`].
    receiver_write_calls: FxHashMap<SpanKey, bool>,
    /// The scopes that hold a `for` pattern's bindings.
    for_item_scopes: Vec<usize>,
    /// Locals bound to a closure literal that writes a capture, with the
    /// capture's name.
    mut_closure_locals: Vec<((usize, usize), String)>,
    /// The ones a plain `let` binds, with the edit that makes it `let mut`:
    /// calling a local `MutFn` needs `let mut` (design.md §7;
    /// B-2026-11-04-69).
    immutable_mut_closure_locals: Vec<((usize, usize), FixIt)>,
    /// The current function's `own` parameters that are a `MutFn` (written,
    /// or a generic `F` bound by one), with the edit that rebinds each at
    /// the top of the body, `let mut f = f;`: calling a `MutFn` mutates the
    /// binding's value, so it needs a mutable binding (design.md §7;
    /// review ruling 2026-11-24).
    own_mut_fn_params: FxHashMap<String, Option<FixIt>>,
    /// `let` bindings of a `MutFn` that is not a closure literal (an `own`
    /// parameter moved on, an annotated `MutFn`, one taken out of a
    /// collection or a field declared to hold one), with what it came from
    /// and, for a plain `let`, the edit that makes it `let mut`.
    mut_fn_lets: Vec<((usize, usize), String, Option<FixIt>)>,
    /// Bindings of a `match`, `if let` or `while let` pattern over a value
    /// declared to hold a `MutFn` (`Some(f)` over `Option[MutFn()]`), with
    /// what it came from and the edits that rebind each inside its arm,
    /// `let mut f = f;` (review ruling 2026-11-25: no exception for
    /// patterns).
    pattern_mut_fns: Vec<((usize, usize), String, Vec<crate::resolver::TextEdit>)>,
    /// Calls through such a binding, with their message and edits.
    pattern_mut_fn_calls: Vec<(Span, String, Vec<crate::resolver::TextEdit>)>,
    /// MutFn locals a `let` or an owned argument has moved out of (§1.1: a
    /// `MutFn` is never `Copy`), with how each one moved (B-2026-10-19-36,
    /// B-2026-11-05-2).
    moved_mut_fns: Vec<((usize, usize), String)>,
    /// Function-kind errors (§9.6).
    kind_errors: Vec<(Span, String, Option<FixIt>)>,
    /// §3.2: a use of a `MutFn` local a move took (E0500).
    moved_fn_uses: Vec<(Span, String, Option<FixIt>)>,
    /// Removed capture prefixes, with the edit that deletes each (§9.6).
    prefix_errors: Vec<(Span, String, FixIt)>,
    /// Writes into a field of a `shared` or `sync` value that is not `mut`
    /// by a spelling the field gate does not see: a compound assignment
    /// (`n.count += 1`) or a method that writes its receiver
    /// (`n.children.push(1)`), design.md § Shared types (B-2026-12-02-228).
    shared_field_writes: Vec<(Span, String, Option<FixIt>)>,
    /// `Server.serve*` calls whose handler's `Response` is misshaped: a type
    /// mismatch.
    handler_shapes: Vec<(Span, String)>,
    /// Calls of removed library functions (§11.7).
    removed_calls: Vec<(Span, String)>,
    /// Offsets of plain pattern bindings some write goes through.
    written_pattern_bindings: FxHashSet<usize>,
    /// A plain pattern binding of a `match`, `if let` or `while let` over a
    /// place reached through a shared `ref`, by the binding's offset: where
    /// the place is read-only, and the scrutinee as written. A non-`Copy`
    /// binding is a `ref` into that place (§4.6), so a write through it is
    /// a write through the `ref` (§5.9; B-2026-10-24-21).
    pattern_read_only: FxHashMap<usize, (ReadOnlyAt, String)>,
    /// This function's borrowed parameters by the offset of their type
    /// (where an `Origin::Param` binding's fix goes): the name, and whether
    /// it is bare (D5's implied `ref`), so a local bound from one is told
    /// apart from it (B-2026-10-24-37).
    params_by_fix: FxHashMap<usize, (String, bool)>,
    /// The callee of each call of an `OnceFn` value, for the ownership
    /// pass's E0500 wording (§9.6).
    once_calls: FxHashSet<SpanKey>,
    /// The body of the function being walked.
    fn_body: Option<&'a Block>,
    /// Each bare `for` in scope over an owned local collection: the scope its
    /// elements are bound in, the collection's name, the loop's span and
    /// where `.into_iter()` goes (B-2026-12-02-208).
    owned_walks: Vec<(usize, Option<String>, Span, Span)>,
}

/// A place a `for` loop borrows for its whole body, or a `ref` pattern
/// binding borrows until its last use.
struct Borrowed {
    root: Root,
    /// Field and tuple steps from the root; `None` is an index.
    path: Vec<Option<String>>,
    /// The place as written, for the message.
    text: String,
    /// Reached through a `shared` handle (§6.2 rather than §5.6).
    handle: bool,
    /// For a `ref` pattern binding: what it borrows until its last use.
    binding: Option<RefHold>,
    /// The edit that removes a conflict with this borrow, when one is known.
    fix: Option<FixIt>,
    /// A `let name = mut ref <place>` borrow: while it is live the place is
    /// not read either (§5.6).
    unique: bool,
}

/// A `ref` pattern binding's borrow (§5.6): a write to the place conflicts
/// while some use of the binding can still follow it.
#[derive(Clone)]
struct RefHold {
    name: String,
    /// The binding's offset, which identifies the hold.
    at: usize,
    /// The binding's line and column, which the conflict names.
    pos: (usize, usize),
    /// Each use: its offset, the branches it sits in, and its line and column.
    uses: Vec<Use>,
}

/// One use of a held binding: its offset, the branches on the path to it,
/// and its line and column for the message that names it.
type Use = (usize, Vec<(usize, usize)>, (usize, usize));

/// `line:column`.
fn show_pos((line, column): (usize, usize)) -> String {
    format!("{line}:{column}")
}

/// The position of the first use of `h` at or after `after` that the
/// conflicting access can reach: the use that keeps the borrow live.
fn next_use(
    h: &RefHold,
    after: usize,
    branches: &[(usize, usize)],
    dead: &[usize],
) -> (usize, usize) {
    h.uses
        .iter()
        .filter(|(u, p, _)| *u >= after && !exclusive(p, branches) && !dead.iter().any(|d| u >= d))
        .min_by_key(|(u, ..)| *u)
        .map_or(h.pos, |(.., pos)| *pos)
}

/// The branches (`if` / `match` node offset, branch index) on the path to a
/// point. Two points whose paths take different branches of one node are
/// never both reached.
fn exclusive(a: &[(usize, usize)], b: &[(usize, usize)]) -> bool {
    a.iter()
        .any(|(n, i)| b.iter().any(|(m, j)| n == m && i != j))
}

/// Which binding a place is rooted at: `self`, or a position in `scopes`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    SelfValue,
    Local(usize, usize),
}

/// A binding in scope: its name, why it is read-only, and the edit to its
/// declaration that would make it writable, when there is one.
type Binding = (String, Origin, Option<FixIt>);

/// Why a binding is a read-only borrow, for the error's fix.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Not a borrow its declaration makes read-only (its type may still be).
    Owned,
    /// A plain pattern binding at this offset: owned, as `Owned` is. A write
    /// through it means the `ref` its move fix inserts must be `mut ref`
    /// (B-2026-10-18-28).
    OwnedPattern(usize),
    /// A `ref T` parameter.
    Param,
    /// The item of a bare `for` over a collection (§4.6).
    ForElem,
    /// `let mut x = item;` over such an item: Rust's way to change a copy of
    /// an element it owns, so its fix is `.clone()` on the initializer, not
    /// the loop's `.iter_mut()`, which would change the collection
    /// (kata 1125, B-2026-11-11-84).
    ForElemCopy,
    /// [`Origin::ForElemCopy`] where the loop iterates an owned local that
    /// nothing uses in or after it, so `.into_iter()` makes the element
    /// owned rather than a `.clone()` copying it (B-2026-12-02-208).
    ForElemInto,
    /// The key of a `for (k, v) in m.iter_mut()` over a map: only the
    /// value is lent mutably (collections.md; B-2026-11-03-17).
    MapKey,
    /// A `ref name` pattern binding.
    RefPattern,
    /// A `mut ref name` pattern binding: writable, and the write through
    /// its scrutinee is checked where it is bound.
    MutRefPattern,
    /// `let b = self;` over a borrowed receiver: `b` is a `ref Self` (§4.6).
    SelfCopy,
    /// An annotated bare closure parameter (`|v: Vec[i64]|`), which D5
    /// reads as a `ref` where the closure's slot lends it; its fix is
    /// `own` (B-2026-10-29-45). Its type decides, as `Owned`'s does.
    ClosureParam,
}

/// The read-only step of a place: the expression, where its binding came
/// from, and the edit that makes it writable.
#[derive(Clone)]
struct ReadOnlyAt {
    at: Expr,
    origin: Origin,
    fix: Option<FixIt>,
}

/// What a step of a place's projection chain says about writing through it.
enum Step {
    /// A shared reference: the write goes through a read-only borrow.
    ReadOnly,
    /// A `mut ref`, or a handle with its own borrow flags: writable.
    Writable,
    /// Owned so far: look at the place this one projects from.
    Continue,
}

impl<'a> TypeChecker<'a> {
    pub(super) fn emit_core_ref_write_errors(
        &mut self,
        node_types: &FxHashMap<crate::ids::NodeId, (Type, u32)>,
    ) -> FxHashSet<SpanKey> {
        let mut self_modes: FxHashMap<String, SelfParam> = FxHashMap::default();
        let mut fns: Vec<&Function> = Vec::new();
        let mut fn_decls: FxHashMap<String, &Function> = FxHashMap::default();
        let mut method_decls: FxHashMap<String, &Function> = FxHashMap::default();
        for item in &self.program.items {
            match item {
                Item::Function(f) => {
                    if !f.stdlib_origin {
                        fn_decls.insert(f.name.clone(), f);
                    }
                    fns.push(f)
                }
                Item::ImplBlock(imp) => {
                    let head = match &imp.target_type.kind {
                        TypeKind::Path(p) => p.segments.last().cloned(),
                        _ => None,
                    };
                    for it in &imp.items {
                        if let ImplItem::Method(m) = it {
                            if let (Some(h), Some(sp)) = (&head, &m.self_param) {
                                self_modes.insert(format!("{h}.{}", m.name), sp.clone());
                            }
                            // An associated function of the library is checked
                            // too: `Server.serve`'s handler is an `own Fn`
                            // (B-2026-10-25-49).
                            if let (Some(h), false) =
                                (&head, m.stdlib_origin && m.self_param.is_some())
                            {
                                method_decls.insert(format!("{h}.{}", m.name), m.as_ref());
                            }
                            fns.push(m.as_ref());
                        }
                    }
                }
                _ => {}
            }
        }
        let mut w = Walk {
            tc: self,
            node_types,
            self_modes: &self_modes,
            scopes: Vec::new(),
            scope_index: FxHashMap::default(),
            self_read_only: false,
            self_fix: None,
            errors: Vec::new(),
            assigning: false,
            borrowed: Vec::new(),
            ref_lets: Vec::new(),
            branches: Vec::new(),
            conflicts: Vec::new(),
            read_conflicts: Vec::new(),
            place_seen: FxHashSet::default(),
            dead_after: Vec::new(),
            fn_decls: &fn_decls,
            method_decls: &method_decls,
            closures: Vec::new(),
            closure_writes: FxHashMap::default(),
            mut_fn_params: FxHashSet::default(),
            reaches_mut_fn_params: FxHashSet::default(),
            shared_mut_fn_params: FxHashMap::default(),
            shared_once_fn_params: FxHashMap::default(),
            generic_fn_param_types: FxHashMap::default(),
            shared_mut_fn_calls: Vec::new(),
            mut_fn_local_calls: FxHashSet::default(),
            mut_fn_place_calls: FxHashSet::default(),
            declared_types: Vec::new(),
            receiver_write_calls: FxHashMap::default(),
            for_item_scopes: Vec::new(),
            mut_closure_locals: Vec::new(),
            immutable_mut_closure_locals: Vec::new(),
            own_mut_fn_params: FxHashMap::default(),
            mut_fn_lets: Vec::new(),
            pattern_mut_fns: Vec::new(),
            pattern_mut_fn_calls: Vec::new(),
            moved_mut_fns: Vec::new(),
            kind_errors: Vec::new(),
            moved_fn_uses: Vec::new(),
            prefix_errors: Vec::new(),
            shared_field_writes: Vec::new(),
            once_calls: FxHashSet::default(),
            fn_body: None,
            owned_walks: Vec::new(),
            removed_calls: Vec::new(),
            handler_shapes: Vec::new(),
            written_pattern_bindings: FxHashSet::default(),
            pattern_read_only: FxHashMap::default(),
            params_by_fix: FxHashMap::default(),
        };
        for f in fns.into_iter().filter(|f| !f.stdlib_origin) {
            w.fn_body = Some(&f.body);
            w.owned_walks.clear();
            w.self_read_only = matches!(f.self_param, Some(SelfParam::Ref));
            w.self_fix = match &f.self_span {
                Some(sp) if w.self_read_only && !f.self_is_frozen => Some(FixIt {
                    span: *sp,
                    replacement: "mut ref self".to_string(),
                }),
                _ => None,
            };
            w.params_by_fix = f
                .params
                .iter()
                .filter_map(
                    |p| match (&p.ty.kind, p.pattern.binding_names().as_slice()) {
                        (TypeKind::Ref(inner), [n]) => {
                            Some((p.ty.span.offset, (n.clone(), inner.span == p.ty.span)))
                        }
                        _ => None,
                    },
                )
                .collect();
            w.scopes = vec![f
                .params
                .iter()
                .flat_map(|p| {
                    let (origin, fix) = if let TypeKind::Ref(inner) = &p.ty.kind {
                        // `ref T` → `mut ref T`: insert before the `ref`. A
                        // bare `T` is D5's `ref T` with `T`'s own span and no
                        // `ref` written, so it gets the whole `mut ref `
                        // (B-2026-10-24-37).
                        let span = Span {
                            length: 0,
                            ..p.ty.span
                        };
                        let bare = inner.span == p.ty.span;
                        let fix = (!p.is_frozen).then(|| FixIt {
                            span,
                            replacement: if bare { "mut ref " } else { "mut " }.to_string(),
                        });
                        (Origin::Param, fix)
                    } else {
                        (Origin::Owned, None)
                    };
                    p.pattern
                        .binding_names()
                        .into_iter()
                        .map(move |n| (n, origin, fix.clone()))
                })
                .collect()];
            w.scope_index.clear();
            for (j, (n, _, _)) in w.scopes[0].iter().enumerate() {
                w.scope_index.entry(n.clone()).or_default().push((0, j));
            }
            w.borrowed.clear();
            w.place_seen.clear();
            w.dead_after.clear();
            w.ref_lets.clear();
            w.branches.clear();
            w.mut_fn_params.clear();
            w.mut_closure_locals.clear();
            w.immutable_mut_closure_locals.clear();
            w.mut_fn_lets.clear();
            w.pattern_mut_fns.clear();
            w.moved_mut_fns.clear();
            w.declared_types.clear();
            for p in &f.params {
                for n in p.pattern.binding_names() {
                    if let Some(Root::Local(i, j)) = w.binding_root(&n) {
                        w.declared_types.push(((i, j), p.ty.clone()));
                    }
                }
            }
            let mut_fns: Vec<String> = f
                .params
                .iter()
                .filter(|p| w.is_mut_fn(&p.ty))
                .flat_map(|p| p.pattern.binding_names())
                .collect();
            w.mut_fn_params.extend(mut_fns);
            w.reaches_mut_fn_params = f
                .params
                .iter()
                .filter(|p| {
                    let mut t = &p.ty;
                    while let TypeKind::Ref(i) | TypeKind::MutRef(i) = &t.kind {
                        t = i;
                    }
                    w.is_mut_fn(generic_fn_bound(f, t).unwrap_or(t))
                })
                .flat_map(|p| p.pattern.binding_names())
                .collect();
            w.shared_mut_fn_params = f
                .params
                .iter()
                .filter(|p| !p.is_own)
                .filter_map(|p| {
                    let fix = match &p.ty.kind {
                        // A bare `f: F` under `F: MutFn(..)`: the D5 rewrite's
                        // borrow carries the parameter's own span.
                        TypeKind::Ref(inner)
                            if inner.span == p.ty.span
                                && generic_fn_bound(f, inner).is_some_and(|b| w.is_mut_fn(b)) =>
                        {
                            Some(FixIt {
                                span: Span {
                                    length: 0,
                                    ..p.ty.span
                                },
                                replacement: "own ".to_string(),
                            })
                        }
                        TypeKind::Ref(inner)
                            if generic_fn_bound(f, inner).is_some_and(|b| w.is_mut_fn(b)) =>
                        {
                            None
                        }
                        TypeKind::Ref(inner) if w.is_mut_fn(inner) => None,
                        _ if crate::d5_params::on() && w.is_mut_fn(&p.ty) => {
                            let escaping =
                                w.tc.program
                                    .escaping_fn_types
                                    .contains(&SpanKey::from_span(&p.ty.span));
                            (!escaping).then(|| FixIt {
                                span: Span {
                                    length: 0,
                                    ..p.ty.span
                                },
                                replacement: "own ".to_string(),
                            })
                        }
                        _ => return None,
                    };
                    Some((p, fix))
                })
                .flat_map(|(p, fix)| {
                    p.pattern
                        .binding_names()
                        .into_iter()
                        .map(move |n| (n, fix.clone()))
                })
                .collect();
            w.generic_fn_param_types = f
                .params
                .iter()
                .filter_map(|p| {
                    let mut t = &p.ty;
                    while let TypeKind::Ref(i) | TypeKind::MutRef(i) = &t.kind {
                        t = i;
                    }
                    generic_fn_bound(f, t)?;
                    let TypeKind::Path(path) = &t.kind else {
                        return None;
                    };
                    Some((p, path.segments.join(".")))
                })
                .flat_map(|(p, g)| {
                    p.pattern
                        .binding_names()
                        .into_iter()
                        .map(move |n| (n, g.clone()))
                })
                .collect();
            w.shared_once_fn_params = f
                .params
                .iter()
                .filter(|p| !p.is_own && crate::d5_params::on())
                .filter_map(|p| {
                    let own = FixIt {
                        span: Span {
                            length: 0,
                            ..p.ty.span
                        },
                        replacement: "own ".to_string(),
                    };
                    let once_bound = |t: &TypeExpr| {
                        generic_fn_bound(f, t).is_some_and(|b| {
                            matches!(b.kind, TypeKind::FnType { is_once: true, .. })
                        })
                    };
                    match &p.ty.kind {
                        TypeKind::FnType { is_once: true, .. }
                            if !w
                                .tc
                                .program
                                .escaping_fn_types
                                .contains(&SpanKey::from_span(&p.ty.span)) =>
                        {
                            Some((p, Some(own)))
                        }
                        // `f: F` under `F: OnceFn(..)` (B-2026-11-19-76).
                        TypeKind::Ref(inner) if inner.span == p.ty.span && once_bound(inner) => {
                            Some((p, Some(own)))
                        }
                        // `f: ref F` or `f: mut ref F`: a call moves it.
                        TypeKind::Ref(inner) | TypeKind::MutRef(inner) if once_bound(inner) => {
                            Some((p, None))
                        }
                        _ => None,
                    }
                })
                .flat_map(|(p, fix)| {
                    p.pattern
                        .binding_names()
                        .into_iter()
                        .map(move |n| (n, fix.clone()))
                })
                .collect();
            // design.md §7: an `own` `MutFn` parameter is rebound with `let
            // mut` before it is called. The edit goes before the body's
            // first statement, on its own line when the body has lines.
            let first = f.body.stmts.first().map(|st| st.span).or(f
                .body
                .final_expr
                .as_ref()
                .map(|e| e.span));
            w.own_mut_fn_params = f
                .params
                .iter()
                .filter(|p| {
                    p.is_own
                        && (w.is_mut_fn(&p.ty)
                            || generic_fn_bound(f, &p.ty).is_some_and(|b| w.is_mut_fn(b)))
                })
                .flat_map(|p| p.pattern.binding_names())
                .map(|n| {
                    let fix = first.map(|sp| {
                        let sep = if sp.line > f.body.span.line {
                            format!("\n{}", " ".repeat(sp.column.saturating_sub(1)))
                        } else {
                            " ".to_string()
                        };
                        FixIt {
                            span: Span { length: 0, ..sp },
                            replacement: format!("let mut {n} = {n};{sep}"),
                        }
                    });
                    (n, fix)
                })
                .collect();
            w.block(&f.body);
        }
        let mut_fn_closures: Vec<usize> = w.closure_writes.keys().copied().collect();
        let mut conflicts = w.conflicts;
        let mut errors = w.errors;
        let kind_errors = w.kind_errors;
        let moved_fn_uses = w.moved_fn_uses;
        let shared_mut_fn_calls = w.shared_mut_fn_calls;
        let pattern_mut_fn_calls = w.pattern_mut_fn_calls;
        let mut_fn_local_calls = w.mut_fn_local_calls;
        let mut_fn_place_calls = w.mut_fn_place_calls;
        let receiver_write_calls = w.receiver_write_calls;
        let prefix_errors = w.prefix_errors;
        let shared_field_writes = w.shared_field_writes;
        let once_calls = w.once_calls;
        let read_conflicts = w.read_conflicts;
        let removed_calls = w.removed_calls;
        let handler_shapes = w.handler_shapes;
        // A binding the fix makes `ref` that its arm writes through must be
        // `mut ref` instead (B-2026-10-18-28).
        let written = w.written_pattern_bindings;
        self.mut_fn_closures.extend(mut_fn_closures);
        for edits in self.core_moving_scrutinees.values_mut() {
            for e in edits.iter_mut().filter(|e| written.contains(&e.offset)) {
                e.replacement = e.replacement.replace("ref ", "mut ref ");
            }
        }
        // §4.6 / §3.7: a plain binding over an element of an owned local
        // moves out of the index. Its repair borrows the element in place,
        // `mut ref` where the arm writes through it (B-2026-11-18-47).
        // §4.6: an index place is a `ref` scrutinee whatever its root, so a
        // plain binding of a non-`Copy` part of an owned local's element is
        // a `ref` too; a write through it is §5.9's error, repaired by
        // binding it `mut ref` (B-2026-11-18-47).
        for (span, name, place, shorthand) in std::mem::take(&mut self.core_index_ref_bindings) {
            if !written.contains(&span.offset) {
                continue;
            }
            let replacement = if shorthand {
                format!("{name}: mut ref ")
            } else {
                "mut ref ".to_string()
            };
            let message = format!(
                "cannot write through `{name}`: `{place}` is an index place, which is a `ref` \
                 scrutinee whatever its root, since nothing moves out of an index \
                 (core-semantics.md §4.6), so the plain binding `{name}` is a shared `ref`, \
                 which is read-only (§5.9). Bind it `mut ref {name}` to change the element \
                 in place"
            );
            let fix = FixIt {
                span: Span { length: 0, ..span },
                replacement,
            };
            self.type_error_with_fix_it(message, span, TypeErrorKind::WriteThroughSharedRef, fix);
        }
        self.mut_fn_local_calls.extend(mut_fn_local_calls);
        self.mut_fn_place_calls.extend(mut_fn_place_calls);
        self.receiver_write_calls.extend(receiver_write_calls);
        for (span, message) in removed_calls {
            self.type_error(message, span, TypeErrorKind::RemovedInCore);
        }
        for (span, message) in handler_shapes {
            self.type_error(message, span, TypeErrorKind::TypeMismatch);
        }
        for (span, message, fix) in kind_errors {
            match fix {
                Some(fix) => {
                    self.type_error_with_fix_it(message, span, TypeErrorKind::FnKindMismatch, fix)
                }
                None => self.type_error(message, span, TypeErrorKind::FnKindMismatch),
            }
        }
        for (span, message, fix) in moved_fn_uses {
            match fix {
                Some(fix) => {
                    self.type_error_with_fix_it(message, span, TypeErrorKind::UseAfterMove, fix)
                }
                None => self.type_error(message, span, TypeErrorKind::UseAfterMove),
            }
        }
        for (span, message, fix) in shared_mut_fn_calls {
            match fix {
                Some(fix) => {
                    self.type_error_with_fix_it(message, span, TypeErrorKind::FnKindMismatch, fix)
                }
                None => self.type_error(message, span, TypeErrorKind::FnKindMismatch),
            }
        }
        for (span, message, edits) in pattern_mut_fn_calls {
            self.type_error(message, span, TypeErrorKind::FnKindMismatch);
            self.error_fix_diffs
                .insert(SpanKey::from_span(&span), edits);
        }
        for (span, message, fix) in prefix_errors {
            self.type_error_with_fix_it(message, span, TypeErrorKind::CapturePrefixRemoved, fix);
        }
        // Several writes into one field share its declaration's edit; attach
        // it once, or `karac fix` would write `mut mut`.
        let mut fixed_fields: FxHashSet<usize> = FxHashSet::default();
        for (span, message, fix) in shared_field_writes {
            match fix.filter(|f| fixed_fields.insert(f.span.offset)) {
                Some(fix) => self.type_error_with_fix_it(
                    message,
                    span,
                    TypeErrorKind::SharedFieldNotMut,
                    fix,
                ),
                None => self.type_error(message, span, TypeErrorKind::SharedFieldNotMut),
            }
        }
        let reads: Vec<_> = read_conflicts
            .into_iter()
            .filter(|(r, _)| {
                !conflicts
                    .iter()
                    .any(|(c, _, _)| r.offset >= c.offset && r.offset <= c.offset + c.length)
            })
            .map(|(r, m)| (r, m, None))
            .collect();
        conflicts.extend(reads);
        conflicts.sort_by_key(|(s, _, _)| s.offset);
        conflicts.dedup_by(|a, b| a.0.offset == b.0.offset);
        let mut fixed_loops: FxHashSet<usize> = FxHashSet::default();
        for (span, message, fix) in conflicts {
            match fix.filter(|f| fixed_loops.insert(f.span.offset)) {
                Some(fix) => {
                    self.type_error_with_fix_it(message, span, TypeErrorKind::BorrowConflict, fix)
                }
                None => self.type_error(message, span, TypeErrorKind::BorrowConflict),
            }
        }
        errors.sort_by_key(|(s, _, _)| s.offset);
        errors.dedup_by(|a, b| a.0.offset == b.0.offset);
        // Several writes through one borrow share its declaration's edit;
        // attach it once, or `karac fix` would apply it once per write.
        let mut fixed: FxHashSet<usize> = FxHashSet::default();
        for (span, message, fix) in errors {
            // A `mut` argument from a borrowed place also fails the
            // argument's type check (`expected 'mut ref T', found 'ref T'`)
            // at the same span; this error says why and how to fix it, so
            // the bare mismatch is dropped (B-2026-11-23-74).
            self.errors.retain(|e| {
                !(e.span.offset == span.offset
                    && e.kind == TypeErrorKind::TypeMismatch
                    && e.message.starts_with("expected 'mut ref "))
            });
            match fix.filter(|f| fixed.insert(f.span.offset)) {
                Some(fix) => self.type_error_with_fix_it(
                    message,
                    span,
                    TypeErrorKind::WriteThroughSharedRef,
                    fix,
                ),
                None => self.type_error(message, span, TypeErrorKind::WriteThroughSharedRef),
            }
        }
        once_calls
    }
}

impl Walk<'_, '_> {
    fn block(&mut self, b: &Block) {
        // A block that ends in `return` and holds no `break` or `continue`
        // leaves the function from every point in it.
        let ends = self
            .closures
            .is_empty()
            .then(|| block_return_end(b))
            .flatten();
        if let Some(end) = ends {
            self.dead_after.push(end);
        }
        self.block_inner(b);
        if ends.is_some() {
            self.dead_after.pop();
        }
    }

    fn block_inner(&mut self, b: &Block) {
        self.push_scope();
        let lets = self.ref_lets.len();
        let mut held = Vec::new();
        for (i, s) in b.stmts.iter().enumerate() {
            self.stmt(s);
            held.extend(self.hold_ref_let(s, &b.stmts[i + 1..], b.final_expr.as_deref()));
        }
        if let Some(e) = &b.final_expr {
            self.expr(e);
        }
        self.release(&held);
        self.ref_lets.truncate(lets);
        self.pop_scope();
        let depth = self.scopes.len();
        self.mut_closure_locals.retain(|((i, _), _)| *i < depth);
        self.immutable_mut_closure_locals
            .retain(|((i, _), _)| *i < depth);
        self.mut_fn_lets.retain(|((i, _), _, _)| *i < depth);
        self.pattern_mut_fns.retain(|((i, _), _, _)| *i < depth);
        self.moved_mut_fns.retain(|((i, _), _)| *i < depth);
        self.declared_types.retain(|((i, _), _)| *i < depth);
    }

    /// Bring `pattern`'s bindings into the innermost scope with `origin`;
    /// a `ref name` binding is read-only whatever `origin` says.
    fn bind(&mut self, pattern: &Pattern, origin: Origin, fix: Option<FixIt>) {
        let program = self.tc.program;
        let names: Vec<Binding> = pattern
            .binding_name_spans()
            .into_iter()
            .map(|(n, sp)| {
                let key = SpanKey::from_span(&sp);
                if program.mut_ref_binding_spans.contains(&key) {
                    (n, Origin::MutRefPattern, None)
                } else if program.ref_binding_spans.contains(&key) {
                    // `ref name` → `mut ref name`: insert before the `ref`.
                    let fix = program.ref_binding_keywords.get(&key).map(|&offset| FixIt {
                        span: Span {
                            offset,
                            length: 0,
                            ..sp
                        },
                        replacement: "mut ".to_string(),
                    });
                    (n, Origin::RefPattern, fix)
                } else if origin == Origin::Owned {
                    (n, Origin::OwnedPattern(sp.offset), fix.clone())
                } else {
                    (n, origin, fix.clone())
                }
            })
            .collect();
        for binding in names {
            let name = binding.0.clone();
            if let Some(scope) = self.scopes.last_mut() {
                scope.push(binding);
                self.index_binding(&name);
            }
        }
    }

    /// A `mut ref name` binding writes through the scrutinee it borrows
    /// from, so the scrutinee must not be reached through a shared `ref`.
    fn check_mut_ref_bindings(&mut self, pattern: &Pattern, scrutinee: &Expr) {
        for (name, sp) in pattern.binding_name_spans() {
            if self
                .tc
                .program
                .mut_ref_binding_spans
                .contains(&SpanKey::from_span(&sp))
            {
                let action = format!("the `mut ref {name}` binding");
                self.check_through(scrutinee, sp, &action);
            }
        }
    }

    /// The binding `name` resolves to.
    fn root_of(&self, name: &str) -> Root {
        self.binding_root(name).unwrap_or(Root::SelfValue)
    }

    /// The binding `name` resolves to, or `None` when it names no local,
    /// parameter or `self`: a `const` or other global is not a place under
    /// any of them (B-2026-10-24-25).
    fn binding_root(&self, name: &str) -> Option<Root> {
        if name == "self" {
            return Some(Root::SelfValue);
        }
        let &(i, j) = self.scope_index.get(name)?.last()?;
        Some(Root::Local(i, j))
    }

    /// A place's root binding and its projection steps, and whether a step
    /// goes through a `shared` handle.
    fn place_path(&self, e: &Expr) -> Option<(Root, Vec<Option<String>>, bool)> {
        let mut path = Vec::new();
        let mut handle = false;
        let mut cur = e;
        loop {
            let (object, step) = match &cur.kind {
                ExprKind::FieldAccess { object, field } => (object, Some(field.clone())),
                ExprKind::TupleIndex { object, index } => (object, Some(index.to_string())),
                ExprKind::Index { object, .. } => (object, None),
                ExprKind::Identifier(n) => {
                    path.reverse();
                    return Some((self.binding_root(n)?, path, handle));
                }
                ExprKind::SelfValue => {
                    path.reverse();
                    return Some((Root::SelfValue, path, handle));
                }
                _ => return None,
            };
            path.push(step);
            handle |= self
                .node_types
                .get(&object.id)
                .is_some_and(|(t, _)| match t {
                    Type::Ref(inner) | Type::MutRef(inner) => self.is_handle(inner),
                    t => self.is_handle(t),
                });
            cur = object;
        }
    }

    /// The place a `for` over `iterable` borrows for its whole body: the
    /// collection place under any iterator adaptors (`v.iter()`,
    /// `v.iter_mut().enumerate()`). A temporary, or a consuming
    /// `.into_iter()`, borrows nothing.
    fn iterated_place(&self, iterable: &Expr) -> Option<Borrowed> {
        let mut e = iterable;
        while let ExprKind::MethodCall { object, method, .. } = &e.kind {
            // A call that hands back an owned collection (a user `keys`
            // returning a cloned `Vec[i64]`) borrows nothing, whatever its
            // name (B-2026-10-21-2).
            if self
                .node_types
                .get(&e.id)
                .is_some_and(|(t, _)| owned_collection(t))
            {
                return None;
            }
            match method.as_str() {
                "iter" | "iter_mut" | "keys" | "values" | "values_mut" | "enumerate" | "rev"
                | "skip" | "take" | "step_by" | "filter" | "peekable" | "skip_while"
                | "take_while" | "chars" | "bytes" | "lines" => e = object,
                _ => return None,
            }
        }
        let (root, path, handle) = self.place_path(e)?;
        Some(Borrowed {
            root,
            path,
            text: place_text(e)?,
            handle,
            binding: None,
            fix: None,
            unique: false,
        })
    }

    /// Push `held`, returning what identifies each for `release`.
    fn hold(&mut self, held: Vec<Borrowed>) -> Vec<usize> {
        let keys = held
            .iter()
            .filter_map(|b| b.binding.as_ref().map(|h| h.at))
            .collect();
        self.borrowed.extend(held);
        keys
    }

    /// Drop the borrows `hold` pushed. An assignment in between may have
    /// removed some already.
    fn release(&mut self, keys: &[usize]) {
        self.borrowed
            .retain(|b| b.binding.as_ref().is_none_or(|h| !keys.contains(&h.at)));
    }

    /// §5.6: `let name = ref <place>` borrows the place from here to the
    /// last use of `name` in `rest` / `tail`, as a `ref` pattern binding
    /// does. Returns what identifies the hold for `release`.
    fn hold_ref_let(&mut self, s: &Stmt, rest: &[Stmt], tail: Option<&Expr>) -> Vec<usize> {
        let StmtKind::Let { pattern, value, .. } = &s.kind else {
            return Vec::new();
        };
        let (
            PatternKind::Binding(name),
            ExprKind::Unary {
                op: op @ (UnaryOp::Ref | UnaryOp::MutRef),
                operand,
            },
        ) = (&pattern.kind, &value.kind)
        else {
            return Vec::new();
        };
        let unique = matches!(op, UnaryOp::MutRef);
        let (Some((root, path, handle)), Some(text)) =
            (self.place_path(operand), place_text(operand))
        else {
            return Vec::new();
        };
        self.ref_lets
            .push((self.root_of(name), root, path.clone(), handle));
        let rest = Block {
            stmts: rest.to_vec(),
            final_expr: tail.map(|e| Box::new(e.clone())),
            span: s.span,
        };
        let mut uses = Vec::new();
        uses_in_block(&rest, name, &mut self.branches.clone(), &mut uses);
        if uses.is_empty() {
            return Vec::new();
        }
        self.hold(vec![Borrowed {
            root,
            path,
            text,
            handle,
            binding: Some(RefHold {
                name: name.clone(),
                at: pattern.span.offset,
                pos: (pattern.span.line, pattern.span.column),
                uses,
            }),
            fix: None,
            unique,
        }])
    }

    /// The place a `for` over `iterable` borrows through a `let … = ref`
    /// local it is rooted at: `rel.deps` after `let rel = ref self.rels[i]`
    /// borrows `self.rels[..].deps` for the whole loop.
    fn iterated_through_ref_let(&self, iterable: &Expr) -> Option<Borrowed> {
        let inner = self.iterated_place(iterable)?;
        let (_, base, base_path, handle) = self
            .ref_lets
            .iter()
            .rev()
            .find(|(local, ..)| *local == inner.root)?;
        let mut path = base_path.clone();
        path.extend(inner.path);
        Some(Borrowed {
            root: *base,
            path,
            text: inner.text,
            handle: *handle || inner.handle,
            binding: None,
            fix: None,
            unique: false,
        })
    }

    /// The scrutinee place each `ref` / `mut ref` binding of `pattern`
    /// borrows while the binding is live: from here to its last use in
    /// `body` (§5.6). A binding never used after the pattern borrows
    /// nothing a write could conflict with.
    fn ref_binding_borrows(
        &self,
        pattern: &Pattern,
        scrutinee: &Expr,
        body: &[&Expr],
        blocks: &[&Block],
    ) -> Vec<Borrowed> {
        let program = self.tc.program;
        let Some((root, path, handle)) = self.place_path(scrutinee) else {
            return Vec::new();
        };
        let Some(text) = place_text(scrutinee) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (name, sp) in pattern.binding_name_spans() {
            let key = SpanKey::from_span(&sp);
            if !program.ref_binding_spans.contains(&key)
                && !program.mut_ref_binding_spans.contains(&key)
            {
                continue;
            }
            let mut uses = Vec::new();
            let mut branch = self.branches.clone();
            for e in body {
                uses_in_expr(e, &name, &mut branch, &mut uses);
            }
            for b in blocks {
                uses_in_block(b, &name, &mut branch, &mut uses);
            }
            if !uses.is_empty() {
                out.push(Borrowed {
                    root,
                    path: path.clone(),
                    text: text.clone(),
                    handle,
                    binding: Some(RefHold {
                        name,
                        at: sp.offset,
                        pos: (sp.line, sp.column),
                        uses,
                    }),
                    fix: None,
                    unique: false,
                });
            }
        }
        out
    }

    /// §5.6 / §6.2: a write to `place` while an enclosing `for` loop iterates
    /// it, a place inside it, or a place it is inside, through the same
    /// binding.
    fn check_borrowed_write(&mut self, place: &Expr, at: Span, verb: &str) {
        self.check_borrowed_write_after(place, at, at.offset, verb);
    }

    /// [`Self::check_borrowed_write`] for a write that happens once the code
    /// up to `after` has run: an assignment's right side and a call's
    /// arguments are evaluated before the place is written, so a `ref`
    /// binding last used there no longer borrows it (two-phase, as for every
    /// `mut ref` argument; B-2026-10-15-109).
    fn check_borrowed_write_after(&mut self, place: &Expr, at: Span, after: usize, verb: &str) {
        if self.borrowed.is_empty() {
            return;
        }
        let Some((root, path, handle)) = self.place_path(place) else {
            return;
        };
        // §5.3: a borrow of a place through a reference local `r` borrows
        // `r`'s origins, not `r`, so `r` may be reassigned while it is live
        // (B-2026-11-27-49). The earlier referent stays borrowed, which the
        // origin checker enforces; the rebind below drops the borrows of
        // places through `r`, which now name another value.
        let rebinds_ref = path.is_empty()
            && !handle
            && matches!(
                self.node_types.get(&place.id),
                Some((Type::Ref(_) | Type::MutRef(_), _))
            );
        let branches = &self.branches;
        let dead = &self.dead_after;
        let overlaps = |b: &Borrowed| {
            !(rebinds_ref && !b.path.is_empty())
                && b.binding.as_ref().is_none_or(|h| {
                    h.uses.iter().any(|(u, p, _)| {
                        *u >= after && !exclusive(p, branches) && !dead.iter().any(|d| u >= d)
                    })
                })
                && b.root == root
                && b.path
                    .iter()
                    .zip(&path)
                    .all(|(x, y)| x.is_none() || y.is_none() || x == y)
        };
        let Some(b) = self.borrowed.iter().rev().find(|b| overlaps(b)) else {
            return;
        };
        let text = place_text(place).unwrap_or_else(|| b.text.clone());
        let message = if let Some(h @ RefHold { name, .. }) = &b.binding {
            let kw = if b.unique { "mut ref" } else { "ref" };
            format!(
                "cannot {verb} `{text}` while `{kw} {name}` borrows `{}`: `{name}` is used \
                 after this, at {} (`{name}` is bound at {}; core-semantics.md §5.6). Use \
                 `{name}` before the write, or clone what you need from it first",
                b.text,
                show_pos(next_use(h, after, branches, dead)),
                show_pos(h.pos),
            )
        } else if b.handle || handle {
            format!(
                "cannot {verb} `{text}` while the `for` loop over `{}` borrows it: a `mut` \
                 field of a shared value is borrowed for the whole loop, and this write \
                 goes through the same handle (core-semantics.md §6.2). Collect the \
                 changes and apply them after the loop",
                b.text
            )
        } else {
            format!(
                "cannot {verb} `{text}` while the `for` loop over `{}` borrows it \
                 (core-semantics.md §5.6). Collect the changes and apply them after the \
                 loop, or iterate over a copy",
                b.text
            )
        };
        let fix = b.fix.clone();
        self.conflicts.push((at, message, fix));
    }

    /// §5.6: a read of a place while a `mut ref` local that borrows it, or a
    /// place inside it, is still used later. Asked once per projection
    /// chain, for the whole chain.
    fn check_borrowed_read(&mut self, place: &Expr) {
        let key = place as *const Expr as usize;
        if !self.place_seen.insert(key) {
            return;
        }
        let mut cur = place;
        while let ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } = &cur.kind
        {
            self.place_seen
                .insert(object.as_ref() as *const Expr as usize);
            cur = object;
        }
        if !self.borrowed.iter().any(|b| b.unique) {
            return;
        }
        let Some((root, path, _)) = self.place_path(place) else {
            return;
        };
        let after = place.span.offset;
        let branches = &self.branches;
        let dead = &self.dead_after;
        let Some(b) = self.borrowed.iter().rev().find(|b| {
            b.unique
                && b.binding.as_ref().is_some_and(|h| {
                    h.uses.iter().any(|(u, p, _)| {
                        *u > after && !exclusive(p, branches) && !dead.iter().any(|d| u >= d)
                    })
                })
                && b.root == root
                && b.path
                    .iter()
                    .zip(&path)
                    .all(|(x, y)| x.is_none() || y.is_none() || x == y)
        }) else {
            return;
        };
        let Some(h) = b.binding.as_ref() else {
            return;
        };
        let name = h.name.as_str();
        let text = place_text(place).unwrap_or_else(|| b.text.clone());
        let message = format!(
            "cannot read `{text}` while `mut ref {name}` borrows `{}`: `{name}` is used \
             after this, at {} (`{name}` is bound at {}; core-semantics.md §5.6). Read it \
             through `{name}`, or use `{name}` for the last time first",
            b.text,
            show_pos(next_use(h, after + 1, branches, dead)),
            show_pos(h.pos),
        );
        self.read_conflicts.push((place.span, message));
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        if let Some(scope) = self.scopes.pop() {
            for (n, _, _) in scope.iter().rev() {
                if let Some(v) = self.scope_index.get_mut(n) {
                    v.pop();
                }
            }
        }
    }

    fn index_binding(&mut self, name: &str) {
        let i = self.scopes.len() - 1;
        let j = self.scopes[i].len() - 1;
        self.scope_index
            .entry(name.to_string())
            .or_default()
            .push((i, j));
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        let &(i, j) = self.scope_index.get(name)?.last()?;
        self.scopes.get(i)?.get(j)
    }

    /// Whether `e` is a `Copy` value, or a reference to one.
    fn holds_a_copy(&self, e: &Expr) -> bool {
        let Some((t, _)) = self.node_types.get(&e.id) else {
            return false;
        };
        let mut t = t;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        self.tc.is_copy_type_during_check(t)
    }

    /// Whether `name` is a bare (D5-borrowing) parameter that can be
    /// redeclared, as opposed to one written `ref T`.
    fn is_bare_param(&self, name: &str) -> bool {
        let Some(b) = self.lookup(name) else {
            return false;
        };
        matches!(b.1, Origin::Param)
            && b.2
                .as_ref()
                .and_then(|fix| self.params_by_fix.get(&fix.span.offset))
                .is_some_and(|(p, bare)| *bare && p == name)
    }

    fn origin_of(&self, name: &str) -> Origin {
        self.lookup(name).map_or(Origin::Owned, |b| b.1)
    }

    /// Where `.into_iter()` makes the bare `for` element `name` owned: its
    /// loop iterates an owned local that nothing names inside the loop's
    /// body or after it (B-2026-12-02-208).
    fn owned_walk_into_iter(&self, name: &str) -> Option<Span> {
        let Some(Root::Local(i, _)) = self.binding_root(name) else {
            return None;
        };
        let (_, root, lp, at) = self.owned_walks.iter().rev().find(|w| w.0 == i)?;
        // A list literal is a temporary nothing else names
        // (B-2026-12-03-72).
        let Some(root) = root else {
            return Some(*at);
        };
        let body = self.fn_body?;
        let inside = (at.offset, lp.offset + lp.length);
        let mut named_inside = false;
        crate::span_visitor::for_each_expr_in_block(body, &mut |e| {
            if matches!(&e.kind, ExprKind::Identifier(n) if n == root)
                && e.span.offset >= inside.0
                && e.span.offset < inside.1
            {
                named_inside = true;
            }
        });
        (!named_inside && super::items::consumable_after(body, root, None, lp)).then_some(*at)
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let {
                is_mut,
                pattern,
                ty,
                value,
            } => {
                self.expr(value);
                self.check_mut_ref_bindings(pattern, value);
                // A local bound to a read-only borrow is one too (§5.9),
                // and the same edit to the borrow's declaration fixes it.
                // A `let mut` of a `Copy` value read through a reference
                // copies it, so that local is its own (§3; B-2026-10-23-11).
                let (origin, fix) = match &value.kind {
                    ExprKind::Identifier(_) if *is_mut && self.holds_a_copy(value) => {
                        (Origin::Owned, None)
                    }
                    // Rust's `let mut x = x;` over a bare parameter `x` is
                    // how Rust changes an owned argument: the edit that
                    // keeps that meaning is `x: own T`, not `mut ref`, which
                    // would change the caller's value (kata 2007). So is
                    // `let mut sorted = costs;`, a binding named apart that
                    // reads as a copy of its own (kata 1833,
                    // B-2026-11-27-5).
                    ExprKind::Identifier(n)
                        if *is_mut
                            && matches!(&pattern.kind, PatternKind::Binding(_))
                            && self.is_bare_param(n) =>
                    {
                        let fix = self.lookup(n).and_then(|b| b.2.clone()).map(|f| FixIt {
                            replacement: "own ".to_string(),
                            ..f
                        });
                        (Origin::Param, fix)
                    }
                    ExprKind::Identifier(n)
                        if *is_mut && matches!(self.origin_of(n), Origin::ForElem) =>
                    {
                        // Over an owned local the loop can move its elements
                        // out instead, when nothing uses the collection in
                        // or after it: the copy is then for nothing
                        // (B-2026-12-02-208).
                        if let Some(at) = self.owned_walk_into_iter(n) {
                            let fix = FixIt {
                                span: at,
                                replacement: ".into_iter()".to_string(),
                            };
                            (Origin::ForElemInto, Some(fix))
                        } else {
                            let fix = FixIt {
                                span: Span {
                                    offset: value.span.offset + value.span.length,
                                    length: 0,
                                    ..value.span
                                },
                                replacement: ".clone()".to_string(),
                            };
                            (Origin::ForElemCopy, Some(fix))
                        }
                    }
                    ExprKind::Identifier(n) => self
                        .lookup(n)
                        .map_or((Origin::Owned, None), |b| (b.1, b.2.clone())),
                    // `let mut b = self;` over a borrowed receiver copies the
                    // reference (§4.6; B-2026-10-22-33).
                    ExprKind::SelfValue if self.self_read_only => {
                        (Origin::SelfCopy, self.self_fix.clone())
                    }
                    // A `match`, `if` or block whose every result is a
                    // reference is one (§4.6; B-2026-10-28-25).
                    ExprKind::Block(_)
                    | ExprKind::If { .. }
                    | ExprKind::IfLet { .. }
                    | ExprKind::Match { .. }
                        if self.tc.core_ref_copy_nodes.contains(&value.id) =>
                    {
                        (Origin::RefPattern, None)
                    }
                    // A local bound from a read-only view (`let mut b =
                    // s.bytes()`) is one; an assignment through it is
                    // fixed by copying the view, `.to_vec()` on its
                    // initializer (B-2026-11-08-64). A range subscript is
                    // left alone: `mut v[a..b]` may be what was meant.
                    _ => (Origin::Owned, self.to_vec_fix(value)),
                };
                // Where a `MutFn` comes from is read before the new binding
                // can shadow it (`let mut f = f;`).
                let mut_fn_from = match ty {
                    Some(t) if self.is_mut_fn(t) => Some(String::new()),
                    _ if matches!(value.kind, ExprKind::Closure { .. }) => None,
                    _ => self.mut_fn_source(value),
                };
                self.bind(pattern, origin, fix);
                if let (Some(t), PatternKind::Binding(name)) = (ty, &pattern.kind) {
                    if let Root::Local(i, j) = self.root_of(name) {
                        self.declared_types.push(((i, j), t.clone()));
                    }
                }
                if let (Some(from), PatternKind::Binding(name)) = (mut_fn_from, &pattern.kind) {
                    if let Root::Local(i, j) = self.root_of(name) {
                        let fix = (!*is_mut).then(|| FixIt {
                            span: Span {
                                length: 0,
                                ..pattern.span
                            },
                            replacement: "mut ".to_string(),
                        });
                        self.mut_fn_lets.push(((i, j), from, fix));
                    }
                }
                let wrote = self.closure_writes.get(&value.span.offset).cloned();
                if let (Some(n), PatternKind::Binding(name)) = (wrote, &pattern.kind) {
                    if matches!(value.kind, ExprKind::Closure { .. }) {
                        if let Root::Local(i, j) = self.root_of(name) {
                            self.mut_closure_locals.push(((i, j), n));
                            if !*is_mut {
                                self.immutable_mut_closure_locals.push((
                                    (i, j),
                                    FixIt {
                                        span: Span {
                                            length: 0,
                                            ..pattern.span
                                        },
                                        replacement: "mut ".to_string(),
                                    },
                                ));
                            }
                        }
                    }
                }
                self.note_mut_fn_move(pattern, value);
                if let Some(t) = ty {
                    self.check_slot_kinds(value, t);
                }
            }
            StmtKind::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                self.expr(value);
                self.check_mut_ref_bindings(pattern, value);
                self.block(else_block);
                self.bind(pattern, Origin::Owned, None);
            }
            StmtKind::LetUninit { name, .. } => {
                if let Some(scope) = self.scopes.last_mut() {
                    scope.push((name.clone(), Origin::Owned, None));
                    self.index_binding(name);
                }
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => self.block(body),
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                self.expr(value);
                // `x = v` does not read `x`: a `mut ref` borrow through a
                // reference local `x` does not stop its reassignment (§5.3,
                // B-2026-11-27-49); the write check below is the one that
                // applies.
                if matches!(s.kind, StmtKind::Assign { .. })
                    && matches!(target.kind, ExprKind::Identifier(_))
                {
                    self.place_seen.insert(target as *const Expr as usize);
                }
                self.expr(target);
                self.check_assign(target);
                if matches!(s.kind, StmtKind::CompoundAssign { .. }) {
                    self.check_shared_field_write(target, target.span);
                }
                let after = value.span.offset + value.span.length;
                self.check_borrowed_write_after(target, target.span, after, "assign");
                self.note_capture_write(target);
                // A rebound root names another value from here on.
                if let ExprKind::Identifier(n) = &target.kind {
                    if let Some(root) = self.binding_root(n) {
                        self.borrowed.retain(|b| b.root != root);
                    }
                }
            }
            StmtKind::MultiAssign { targets, values } => {
                for e in values.iter().chain(targets) {
                    self.expr(e);
                }
                for t in targets {
                    self.check_assign(t);
                    self.check_borrowed_write(t, t.span, "assign");
                    self.note_capture_write(t);
                }
            }
            StmtKind::Expr(e) => self.expr(e),
        }
    }

    /// `let g = f` with `f` a local bound to a closure that writes a capture:
    /// a `MutFn` is never `Copy` (§1.1), so `f` moves into `g`, and `g` is a
    /// `MutFn` too. Only a `let` in `f`'s own scope is counted, outside any
    /// closure, so a move on one branch never reports a use on another.
    fn note_mut_fn_move(&mut self, pattern: &Pattern, value: &Expr) {
        let (ExprKind::Identifier(x), PatternKind::Binding(name)) = (&value.kind, &pattern.kind)
        else {
            return;
        };
        if !self.closures.is_empty() || name == x {
            return;
        }
        let Root::Local(i, j) = self.root_of(x) else {
            return;
        };
        let Some(n) = self
            .mut_closure_locals
            .iter()
            .find(|(r, _)| *r == (i, j))
            .map(|(_, n)| n.clone())
        else {
            return;
        };
        // The new binding is the last one in the innermost scope; `f` must
        // live in that scope too.
        let depth = self.scopes.len() - 1;
        if i != depth {
            return;
        }
        self.moved_mut_fns.push((
            (i, j),
            format!("binding it to `{name}` moved it. Call it through `{name}` from here on"),
        ));
        if let Root::Local(gi, gj) = self.root_of(name) {
            self.mut_closure_locals.push(((gi, gj), n));
        }
    }

    /// `take(f)` with `f` a `MutFn` local and `take`'s parameter owned
    /// (`own MutFn()`, or `escaping`, which is owned): the call moves `f`,
    /// so a later use is a use after move (B-2026-11-05-2). Counted only
    /// for a call in `f`'s own scope, outside any closure, as a `let` move
    /// is, so a move on one branch never reports a use on another.
    fn note_mut_fn_moved_into_param(&mut self, callee: &str, param: &Param, arg: &Expr) {
        let owned = param.is_own
            || self
                .tc
                .program
                .escaping_fn_types
                .contains(&SpanKey::from_span(&param.ty.span));
        let ExprKind::Identifier(x) = &arg.kind else {
            return;
        };
        if !owned || !self.closures.is_empty() {
            return;
        }
        let Root::Local(i, j) = self.root_of(x) else {
            return;
        };
        if i != self.scopes.len() - 1 || self.scopes[i][j].0 != *x {
            return;
        }
        if !self
            .mut_closure_locals
            .iter()
            .any(|(r, n)| *r == (i, j) && !n.is_empty())
        {
            return;
        }
        let pname = param.pattern.binding_names().join(", ");
        self.moved_mut_fns.push((
            (i, j),
            format!("passing it to `{callee}`'s owned parameter `{pname}` moved it"),
        ));
    }

    /// A use of a `MutFn` local after a `let` moved it (B-2026-10-19-36).
    fn check_moved_mut_fn_use(&mut self, e: &Expr) {
        let ExprKind::Identifier(x) = &e.kind else {
            return;
        };
        let Root::Local(i, j) = self.root_of(x) else {
            return;
        };
        if self.scopes[i][j].0 != *x {
            return;
        }
        if let Some(k) = self.moved_mut_fns.iter().position(|(r, _)| *r == (i, j)) {
            let (_, how) = self.moved_mut_fns.remove(k);
            self.moved_fn_uses.push((
                e.span,
                format!(
                    "use of moved value `{x}`: it writes a captured binding, so it is a \
                     MutFn, and a MutFn is never Copy (core-semantics §1.1), so {how}"
                ),
                None,
            ));
        }
    }

    fn expr(&mut self, e: &Expr) {
        self.check_moved_mut_fn_use(e);
        if matches!(
            e.kind,
            ExprKind::Identifier(_)
                | ExprKind::SelfValue
                | ExprKind::FieldAccess { .. }
                | ExprKind::TupleIndex { .. }
                | ExprKind::Index { .. }
        ) {
            self.check_borrowed_read(e);
        }
        match &e.kind {
            // Nothing after a `return` runs once its value is computed.
            ExprKind::Return(Some(v)) if self.closures.is_empty() => {
                self.dead_after.push(e.span.offset + e.span.length);
                self.expr(v);
                self.dead_after.pop();
                return;
            }
            ExprKind::MethodCall { object, method, .. }
                if matches!(&object.kind, ExprKind::Identifier(ty)
                    if self.check_library_call(e, ty, method)) => {}
            ExprKind::Call { callee, .. }
                if matches!(&callee.kind, ExprKind::Path { segments, .. }
                    if segments.len() == 2 && self.check_library_call(e, &segments[0], &segments[1])) =>
                {}
            ExprKind::MethodCall { object, method, .. }
                if self.method_writes_receiver(e, object, method) =>
            {
                let known = self.receiver_mode_known(e, object, method).is_some();
                self.receiver_write_calls
                    .insert(SpanKey::from_span(&e.span), known);
                self.check_shared_field_write(object, object.span);
                let action = match (&object.kind, place_root(object)) {
                    (ExprKind::Identifier(_) | ExprKind::SelfValue, Some(r)) => {
                        format!("`{r}.{method}` (a method that writes its receiver)")
                    }
                    (_, Some(r)) => format!(
                        "`.{method}` (a method that writes its receiver) on a place inside `{r}`"
                    ),
                    _ => format!("`.{method}` (a method that writes its receiver)"),
                };
                self.check_through(object, e.span, &action);
                let verb = format!("call `.{method}` (a method that writes its receiver) on");
                let after = match &e.kind {
                    ExprKind::MethodCall {
                        args_close_span, ..
                    } if args_close_span.offset > e.span.offset => args_close_span.offset,
                    _ => e.span.offset + 1,
                };
                self.check_borrowed_write_after(object, e.span, after, &verb);
                self.note_capture_write(object);
            }
            ExprKind::Call { callee, args } => {
                // An argument refused for its collapsed slot is reported
                // once, there (B-2026-11-20-6).
                let collapsed = |a: &&CallArg| {
                    self.tc
                        .collapsed_mut_ref_args
                        .contains(&SpanKey::from_span(&a.value.span))
                };
                for a in args.iter().filter(|a| a.mut_marker && !collapsed(a)) {
                    self.check_through(&a.value, a.value.span, "a `mut` argument");
                    self.check_borrowed_write(&a.value, a.value.span, "pass `mut`");
                    self.note_capture_write(&a.value);
                }
                self.children(e);
                self.check_fn_kinds(callee, args);
                self.check_fn_ref_args(args);
                self.check_shared_mut_fn_call(callee);
                self.check_mut_fn_place_call(callee, e.span);
                return;
            }
            ExprKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.expr(iterable);
                let (origin, fix) = if self.for_binds_read_only(iterable) {
                    (Origin::ForElem, self.iter_mut_fix(iterable))
                } else {
                    (Origin::Owned, None)
                };
                let before = self.borrowed.len();
                let borrowed = self.iterated_place(iterable);
                self.borrowed.extend(borrowed);
                if let Some(mut b) = self.iterated_through_ref_let(iterable) {
                    // A conflict here is fixed by iterating a copy.
                    b.fix = Some(FixIt {
                        span: Span {
                            offset: iterable.span.offset + iterable.span.length,
                            length: 0,
                            ..iterable.span
                        },
                        replacement: ".clone()".to_string(),
                    });
                    self.borrowed.push(b);
                }
                self.push_scope();
                self.for_item_scopes.push(self.scopes.len() - 1);
                let walks = self.owned_walks.len();
                if matches!(origin, Origin::ForElem) {
                    if let ExprKind::ArrayLiteral(_) = &iterable.kind {
                        let list = self
                            .node_types
                            .get(&iterable.id)
                            .is_some_and(|(t, _)| TypeChecker::for_iterable_is_core_collection(t));
                        if list {
                            let at = Span {
                                offset: iterable.span.offset + iterable.span.length,
                                length: 0,
                                ..iterable.span
                            };
                            self.owned_walks
                                .push((self.scopes.len() - 1, None, e.span, at));
                        }
                    }
                    if let ExprKind::Identifier(root) = &iterable.kind {
                        let owned_type = self.node_types.get(&iterable.id).is_some_and(|(t, _)| {
                            !matches!(t, Type::Ref(_) | Type::MutRef(_))
                                && TypeChecker::for_iterable_is_core_collection(t)
                        });
                        if owned_type
                            && self.lookup(root).is_some()
                            && matches!(
                                self.origin_of(root),
                                Origin::Owned | Origin::OwnedPattern(_)
                            )
                        {
                            let at = Span {
                                offset: iterable.span.offset + iterable.span.length,
                                length: 0,
                                ..iterable.span
                            };
                            self.owned_walks.push((
                                self.scopes.len() - 1,
                                Some(root.clone()),
                                e.span,
                                at,
                            ));
                        }
                    }
                }
                match &pattern.kind {
                    PatternKind::Tuple(kv) if kv.len() == 2 && self.map_iter_mut(iterable) => {
                        self.bind(&kv[0], Origin::MapKey, None);
                        self.bind(&kv[1], origin, fix);
                    }
                    _ => self.bind(pattern, origin, fix),
                }
                self.block(body);
                self.owned_walks.truncate(walks);
                self.for_item_scopes.pop();
                self.pop_scope();
                self.borrowed.truncate(before);
                return;
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for (i, arm) in arms.iter().enumerate() {
                    self.check_mut_ref_bindings(&arm.pattern, scrutinee);
                    let held = self.ref_binding_borrows(
                        &arm.pattern,
                        scrutinee,
                        &[arm.guard.as_ref(), Some(&arm.body)]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>(),
                        &[],
                    );
                    let keys = self.hold(held);
                    self.note_pattern_read_only(&arm.pattern, scrutinee);
                    self.push_scope();
                    self.bind(&arm.pattern, Origin::Owned, None);
                    self.note_pattern_mut_fns(&arm.pattern, scrutinee, &arm.body);
                    self.branches.push((e.span.offset, i + 1));
                    if let Some(g) = &arm.guard {
                        self.expr(g);
                    }
                    self.expr(&arm.body);
                    self.branches.pop();
                    self.pop_scope();
                    self.release(&keys);
                }
                return;
            }
            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.expr(condition);
                self.branches.push((e.span.offset, 1));
                self.block(then_block);
                self.branches.pop();
                if let Some(x) = else_branch {
                    self.branches.push((e.span.offset, 2));
                    self.expr(x);
                    self.branches.pop();
                }
                return;
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_branch,
            } => {
                self.expr(value);
                self.check_mut_ref_bindings(pattern, value);
                let held = self.ref_binding_borrows(pattern, value, &[], &[then_block]);
                let keys = self.hold(held);
                self.note_pattern_read_only(pattern, value);
                self.push_scope();
                self.bind(pattern, Origin::Owned, None);
                self.note_pattern_mut_fns_in_block(pattern, value, then_block);
                self.branches.push((e.span.offset, 1));
                self.block(then_block);
                self.branches.pop();
                self.pop_scope();
                self.release(&keys);
                if let Some(x) = else_branch {
                    self.branches.push((e.span.offset, 2));
                    self.expr(x);
                    self.branches.pop();
                }
                return;
            }
            ExprKind::WhileLet {
                pattern,
                value,
                body,
                ..
            } => {
                self.expr(value);
                self.check_mut_ref_bindings(pattern, value);
                let held = self.ref_binding_borrows(pattern, value, &[], &[body]);
                let keys = self.hold(held);
                self.note_pattern_read_only(pattern, value);
                self.push_scope();
                self.bind(pattern, Origin::Owned, None);
                self.note_pattern_mut_fns_in_block(pattern, value, body);
                self.block(body);
                self.pop_scope();
                self.release(&keys);
                return;
            }
            ExprKind::Closure {
                params,
                body,
                prefix_span,
                ..
            } => {
                if let Some(sp) = prefix_span {
                    // Delete the prefix and the space after it; `karac fix`
                    // drops the edit if what is left does not parse.
                    let fix = FixIt {
                        span: Span {
                            length: sp.length + 1,
                            ..*sp
                        },
                        replacement: String::new(),
                    };
                    self.prefix_errors.push((
                        *sp,
                        "closure capture prefixes are removed; a closure's captures are \
                         inferred from its body (§9.6). Clone a value before the closure \
                         to give the closure its own copy"
                            .to_string(),
                        fix,
                    ));
                }
                self.closures.push((self.scopes.len(), None));
                self.push_scope();
                for p in params {
                    let own_fix = match (&p.ty, &p.pattern.kind) {
                        // A tuple pattern borrows through its one type too
                        // (kata 2289, B-2026-11-18-87).
                        (Some(t), PatternKind::Binding(_) | PatternKind::Tuple(_))
                            if crate::d5_params::on() =>
                        {
                            match &t.kind {
                                // The D5 rewrite reuses the written type's span.
                                TypeKind::Ref(inner) if inner.span == t.span => Some(FixIt {
                                    span: Span {
                                        length: 0,
                                        ..t.span
                                    },
                                    replacement: "own ".to_string(),
                                }),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    match own_fix {
                        Some(fix) => self.bind(&p.pattern, Origin::ClosureParam, Some(fix)),
                        None => self.bind(&p.pattern, Origin::Owned, None),
                    }
                }
                self.expr(body);
                self.pop_scope();
                // A closure that also moves a capture out is an `OnceFn`
                // (§9.6), called once through any binding: its writes do not
                // make it a `MutFn` (B-2026-11-19-85).
                let once = self
                    .tc
                    .closure_once_reasons
                    .contains_key(&SpanKey::from_span(&e.span));
                if let Some((_, Some(name))) = self.closures.pop() {
                    if !once {
                        self.closure_writes.insert(e.span.offset, name);
                    }
                }
                return;
            }
            // `mut ref place` writes through the place (§5.9) and conflicts
            // with any borrow of it still in use (§5.6).
            ExprKind::Unary {
                op: UnaryOp::MutRef,
                operand,
            } => {
                self.check_through(operand, e.span, "a `mut ref` borrow through it");
                self.check_borrowed_write(operand, e.span, "borrow `mut ref`");
                self.note_capture_write(operand);
            }
            _ => {}
        }
        self.children(e);
        if let ExprKind::MethodCall { args, .. } = &e.kind {
            self.check_method_kinds(e, args);
            self.check_fn_ref_args(args);
        }
        if let ExprKind::StructLiteral { path, fields, .. } = &e.kind {
            let tc = self.tc;
            let def = path.last().and_then(|name| {
                tc.program.items.iter().find_map(|it| match it {
                    Item::StructDef(s) if &s.name == name => Some(s),
                    _ => None,
                })
            });
            if let Some(def) = def {
                for fi in fields {
                    if let Some(fl) = def.fields.iter().find(|fl| fl.name == fi.name) {
                        self.check_slot_kinds(&fi.value, &fl.ty);
                    }
                }
            }
        }
    }

    /// §9.6 in a stored slot: a closure literal that writes a capture is a
    /// `MutFn`, and an `Fn` slot (a struct field, a tuple element, a `Vec`
    /// or array element, a generic field instantiated at `Fn`) does not
    /// take one, as an `Fn` parameter does not: a call through shared
    /// access could re-enter it (B-2026-11-19-74).
    fn check_slot_kinds(&mut self, value: &Expr, ty: &TypeExpr) {
        let mut ty = ty;
        while let TypeKind::Ref(inner) | TypeKind::MutRef(inner) = &ty.kind {
            ty = inner;
        }
        match (&value.kind, &ty.kind) {
            (ExprKind::Closure { .. }, TypeKind::FnType { is_once: false, .. })
                if !self.is_mut_fn(ty) =>
            {
                if let Some(n) = self.closure_writes.get(&value.span.offset) {
                    let message = format!(
                        "the closure mutates {n}, so it is a MutFn, but it is stored where `Fn` is \
                         expected (§9.6): declare the slot `MutFn(..)`"
                    );
                    // The slot's `Fn` becomes `MutFn`; the text is checked
                    // where the source is at hand (`source_fixes`,
                    // B-2026-11-21-74).
                    let fix = FixIt {
                        span: Span {
                            length: 0,
                            ..ty.span
                        },
                        replacement: "Mut".to_string(),
                    };
                    self.kind_errors.push((value.span, message, Some(fix)));
                }
            }
            (ExprKind::Tuple(es), TypeKind::Tuple(ts)) => {
                for (e, t) in es.iter().zip(ts) {
                    self.check_slot_kinds(e, t);
                }
            }
            (ExprKind::ArrayLiteral(es), TypeKind::Array { element, .. }) => {
                for e in es {
                    self.check_slot_kinds(e, element);
                }
            }
            (ExprKind::ArrayLiteral(es), TypeKind::Path(p)) if matches!(p.segments.as_slice(), [n] if n == "Vec") =>
            {
                let element = p.generic_args.iter().flatten().find_map(|a| match a {
                    GenericArg::Type(t) => Some(t),
                    _ => None,
                });
                if let Some(element) = element {
                    for e in es {
                        self.check_slot_kinds(e, element);
                    }
                }
            }
            // A generic field of a struct literal (`G { f: .. }` for a
            // `G[Fn() -> i64]`); a field of a declared type is checked at
            // the literal.
            (ExprKind::StructLiteral { path, fields, .. }, TypeKind::Path(_)) => {
                let tc = self.tc;
                let def = path.last().and_then(|name| {
                    tc.program.items.iter().find_map(|it| match it {
                        Item::StructDef(s) if &s.name == name => Some(s),
                        _ => None,
                    })
                });
                let Some(def) = def else {
                    return;
                };
                for fi in fields {
                    let Some(fl) = def.fields.iter().find(|fl| fl.name == fi.name) else {
                        continue;
                    };
                    if let Some(arg) = struct_param_arg(def, &fl.ty, || Some(ty.clone())) {
                        self.check_slot_kinds(&fi.value, &arg);
                    }
                }
            }
            _ => {}
        }
    }

    fn children(&mut self, e: &Expr) {
        let mut kids: Vec<Child<'_>> = Vec::new();
        for_each_child_public(e, &mut |c| kids.push(c));
        for c in kids {
            match c {
                Child::Expr(x) => self.expr(x),
                Child::Block(b) => self.block(b),
            }
        }
    }

    /// A call of a library entry point the check has more to say about: a
    /// `Server.serve*` handler's `Response` shape, and the removed
    /// namespaces. Returns false, so the walk goes on as for any other
    /// call.
    fn check_library_call(&mut self, call: &Expr, ty: &str, method: &str) -> bool {
        if ty == "Server" && method.starts_with("serve") && method != "serve_static" {
            self.check_handler_response(call, method);
        }
        // `VolatileCell` is deferred: the lexical check refuses each use
        // (library_imports::DEFERRED_LIBRARY_NAMES, B-2026-11-26-96).
        if !crate::prelude::REMOVED_LIBRARY_TYPES.contains(&ty) {
            return false;
        }
        if self.program_owns_type_name(ty) {
            return false;
        }
        self.check_removed_namespace(call, ty, method);
        false
    }

    /// A local of the name, or a program's own type of it, is not the
    /// library's.
    fn program_owns_type_name(&self, ty: &str) -> bool {
        // A local of that name, or a program's own type, is not the library's.
        self.lookup(ty).is_some()
            || self.tc.program.items.iter().any(|it| match it {
                Item::StructDef(s) => !s.stdlib_origin && s.name == *ty,
                Item::EnumDef(e) => !e.stdlib_origin && e.name == *ty,
                _ => false,
            })
    }

    /// B-2026-10-22-33: the legacy library's `Base64` / `Hex` / `Url`
    /// namespaces are `std.encoding`'s free functions on v2
    /// (docs/library/encoding.md), and `Stats` is the `kara-data` package's
    /// (docs/deferred.md § Numerical types), so a call of either is refused
    /// with the spelling that replaces it rather than reach the backend.
    /// The baked `Column`, `DataFrame`, `LazyExpr` and `Tensor` are the
    /// package's too (docs/library/data.md), and no backend lowers them, so
    /// their constructors are refused the same way: a value of the type
    /// cannot be made, and a program that checks clean runs (B-2026-10-28-26).
    fn check_removed_namespace(&mut self, call: &Expr, ty: &str, method: &str) {
        let instead = match (ty, method) {
            ("Base64", "encode") => "`base64_encode(bytes)`",
            ("Base64", "encode_url_safe") => "`base64url_encode(bytes)` (no padding)",
            ("Base64", "decode") => "`base64_decode(text)`",
            ("Hex", "encode") => "`hex_encode(bytes)`",
            ("Hex", "encode_upper") => "`hex_encode(bytes).to_uppercase()`",
            ("Hex", "decode") => "`hex_decode(text)`",
            ("Url", "encode") => "`percent_encode(text.bytes())`",
            ("Url", "decode") => "`percent_decode(text)` and then `String.from_utf8`",
            ("Stats", _) => {
                self.removed_calls.push((
                    call.span,
                    format!(
                        "`Stats.{method}` is not in the standard library: statistics come \
                         with the `kara-data` package, which is not in 0.8 (docs/deferred.md § \
                         Numerical types)"
                    ),
                ));
                return;
            }
            ("Column" | "DataFrame" | "LazyExpr" | "LazyFrame" | "LazyGroupBy" | "Tensor", _) => {
                let doc = if ty == "Tensor" {
                    "docs/deferred.md § Numerical types"
                } else {
                    "docs/library/data.md"
                };
                self.removed_calls.push((
                    call.span,
                    format!(
                        "`{ty}.{method}` is not in the standard library: `{ty}` comes \
                         with the `kara-data` package, which is not in 0.8 ({doc})"
                    ),
                ));
                return;
            }
            _ => "the free functions of `std.encoding`",
        };
        self.removed_calls.push((
            call.span,
            format!(
                "`{ty}.{method}` is removed: encodings are the free functions of \
                 `std.encoding` (docs/library/encoding.md), so write {instead} after \
                 `import std.encoding.{{...}}`"
            ),
        ));
    }

    /// A `Server.serve` handler returns a `Response`, and a program may declare
    /// its own (examples/shortener/README.md): `status: i64` and
    /// `body: String` or `body: Vec[u8]` (bytes sent as they are, B-2026-11-23-60),
    /// then optionally `headers: Vec[(String, String)]`. A
    /// struct of any other shape is refused here, where the legacy pipeline
    /// refused it in codegen (the misshaped-handler test in
    /// tests/http_client_codegen.rs).
    fn check_handler_response(&mut self, call: &Expr, method: &str) {
        let Some(own) = self.tc.program.items.iter().find_map(|it| match it {
            Item::StructDef(s) if !s.stdlib_origin && s.name == "Response" => Some(s),
            _ => None,
        }) else {
            return;
        };
        let fields: Vec<(String, String)> = own
            .fields
            .iter()
            .map(|f| (f.name.clone(), crate::formatter::render_type_expr(&f.ty)))
            .collect();
        let want = [
            ("status", "i64"),
            ("body", "String"),
            ("headers", "Vec[(String, String)]"),
        ];
        let fits_but_body = |body_ok: &dyn Fn(&str) -> bool| {
            (2..=3).contains(&fields.len())
                && fields
                    .iter()
                    .zip(want.iter())
                    .all(|((n, t), (wn, wt))| n == wn && (t == wt || (*wn == "body" && body_ok(t))))
        };
        if fits_but_body(&|t| t == "Vec[u8]") {
            return;
        }
        // The right fields with another body type: name the two it may be.
        if fits_but_body(&|_| true) {
            let body = &fields[1].1;
            self.handler_shapes.push((
                call.span,
                format!(
                    "a `Server.{method}` handler's `Response` declares `body: {body}`, but a \
                     response body is `String` (text) or `Vec[u8]` (bytes sent as they are); \
                     declare `body: Vec[u8]` and build it with `.to_vec()` for bytes"
                ),
            ));
            return;
        }
        let shape = fields
            .iter()
            .map(|(n, t)| format!("{n}: {t}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.handler_shapes.push((
            call.span,
            format!(
                "a `Server.{method}` handler must return a `Response` with `status: i64` and \
                 `body: String` or `body: Vec[u8]` (then, optionally, `headers: Vec[(String, \
                 String)]`), but this program's `struct Response` is {{ {shape} }}"
            ),
        ));
    }

    /// Whether `name` is bound by the pattern of an enclosing bare `for`
    /// over a collection.
    fn is_for_item(&self, name: &str) -> bool {
        matches!(self.origin_of(name), Origin::ForElem)
            && self
                .scope_index
                .get(name)
                .and_then(|v| v.last())
                .map(|&(i, _)| i)
                .is_some_and(|i| self.for_item_scopes.contains(&i))
    }

    /// §9.6: a `MutFn` is called only through a unique access: an owned
    /// binding, an `own` parameter or a `mut ref`. A bare parameter is a
    /// shared borrow (§4.1), as a `ref` one is, so calling either is an
    /// error. The fix declares a bare one `own` (B-2026-10-19-49).
    fn check_shared_mut_fn_call(&mut self, callee: &Expr) {
        let ExprKind::Identifier(name) = &callee.kind else {
            return;
        };
        // design.md §7: "Calling a local MutFn needs let mut"
        // (B-2026-11-04-69).
        if let Some(Root::Local(i, j)) = self.binding_root(name) {
            if self.mut_closure_locals.iter().any(|(r, _)| *r == (i, j)) {
                self.mut_fn_local_calls
                    .insert(SpanKey::from_span(&callee.span));
            }
            let found = self
                .immutable_mut_closure_locals
                .iter()
                .find(|(r, _)| *r == (i, j))
                .map(|(_, fix)| fix.clone());
            if let Some(fix) = found {
                let capture = self
                    .mut_closure_locals
                    .iter()
                    .find(|(r, _)| *r == (i, j))
                    .map(|(_, n)| n.clone())
                    .unwrap_or_default();
                self.shared_mut_fn_calls.push((
                    callee.span,
                    format!(
                        "`{name}` is a `MutFn` (it writes captured `{capture}`), so calling it \
                         needs `let mut {name}` (design.md §7 Function types and kinds)"
                    ),
                    Some(fix),
                ));
                return;
            }
            let found = self
                .mut_fn_lets
                .iter()
                .rev()
                .find(|(r, _, _)| *r == (i, j))
                .map(|(_, from, fix)| (from.clone(), fix.clone()));
            if let Some((from, fix)) = found {
                self.mut_fn_local_calls
                    .insert(SpanKey::from_span(&callee.span));
                let Some(fix) = fix else {
                    return;
                };
                let from = if from.is_empty() {
                    String::new()
                } else {
                    format!(" (it holds the `MutFn` from {from})")
                };
                self.shared_mut_fn_calls.push((
                    callee.span,
                    format!(
                        "`{name}` is a `MutFn`{from}, and calling a `MutFn` changes the \
                         binding's value, so it needs `let mut {name}` (design.md §7 \
                         Function types and kinds)"
                    ),
                    Some(fix),
                ));
                return;
            }
            let found = self
                .pattern_mut_fns
                .iter()
                .rev()
                .find(|(r, _, _)| *r == (i, j))
                .map(|(_, from, edits)| (from.clone(), edits.clone()));
            if let Some((from, edits)) = found {
                if matches!(
                    self.node_types.get(&callee.id),
                    Some((Type::Function { .. }, _))
                ) {
                    self.pattern_mut_fn_calls.push((
                        callee.span,
                        format!(
                            "`{name}` is a `MutFn` bound by a pattern (it holds the `MutFn` \
                             from {from}), and calling a `MutFn` changes the binding's value, \
                             so it needs a mutable binding: rebind it in the arm, \
                             `let mut {name} = {name};` (design.md §7 Function types and kinds)"
                        ),
                        edits,
                    ));
                }
                return;
            }
            if i == 0 {
                if let Some(fix) = self.own_mut_fn_params.get(name).cloned() {
                    self.shared_mut_fn_calls.push((
                        callee.span,
                        format!(
                            "`{name}` is an `own` `MutFn` parameter, and calling a `MutFn` \
                             changes the binding's value, so it needs a mutable binding: \
                             rebind it first, `let mut {name} = {name};` (design.md §7 \
                             Function types and kinds)"
                        ),
                        fix,
                    ));
                    return;
                }
            }
        }
        let (fix, kind) = match (
            self.shared_mut_fn_params.get(name),
            self.shared_once_fn_params.get(name),
        ) {
            (Some(fix), _) => (fix.clone(), "MutFn"),
            (None, Some(fix)) => (fix.clone(), "OnceFn"),
            (None, None) => return,
        };
        // A local of the same name shadows the parameter.
        let innermost = self
            .scope_index
            .get(name)
            .and_then(|v| v.last())
            .map(|&(i, _)| i);
        if innermost != Some(0) {
            return;
        }
        let generic = self.generic_fn_param_types.get(name).cloned();
        self.shared_mut_fn_calls.push((
            callee.span,
            if let Some(g) = generic {
                let why = if kind == "MutFn" {
                    "a `MutFn` is called only through a mutable binding: a `let mut` local, a \
                     `mut ref` parameter, or an `own` parameter rebound with `let mut`"
                } else {
                    "calling an `OnceFn` moves it, and a borrowed parameter cannot be moved"
                };
                let rebind = if kind == "MutFn" {
                    format!(", then rebind it before the call (`let mut {name} = {name};`)")
                } else {
                    String::new()
                };
                format!(
                    "`{name}` is a borrowed `{g}`, whose bound is `{kind}`, so it cannot be \
                     called (core-semantics.md §9.6): {why}. Declare the parameter \
                     `{name}: own {g}`{rebind}"
                )
            } else if kind == "MutFn" {
                format!(
                    "`{name}` is a borrowed `MutFn`, so it cannot be called \
                     (core-semantics.md §9.6): a `MutFn` is called only through a mutable \
                     binding: a `let mut` local, a `mut ref` parameter, or an `own` parameter \
                     rebound with `let mut`. Declare the parameter `{name}: own MutFn(...)`, \
                     then rebind it before the call (`let mut {name} = {name};`)"
                )
            } else {
                format!(
                    "`{name}` is a borrowed `OnceFn`, so it cannot be called \
                     (core-semantics.md §9.6): calling an `OnceFn` moves it, and a bare \
                     parameter is a borrow. Declare the parameter `{name}: own OnceFn(...)`"
                )
            },
            fix,
        ));
    }

    /// §9.6 through a place: a `MutFn` held in a field or a collection
    /// (`(h.f)()`, `(self.f)()`, `(fs[0])()`) is called only through a
    /// unique access, as a local one is, so the call writes its place. A
    /// borrowed `self` or a bare parameter on the way is refused with its
    /// `mut ref` fix here; the ownership pass asks a plain `let` root for
    /// `let mut` and counts the call as a use of it (B-2026-11-13-3).
    fn check_mut_fn_place_call(&mut self, callee: &Expr, at: Span) {
        let object = match &callee.kind {
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => object,
            _ => return,
        };
        if !self
            .place_type_expr(callee)
            .is_some_and(|t| self.is_mut_fn(&t))
        {
            return;
        }
        self.mut_fn_place_calls
            .insert(SpanKey::from_span(&callee.span));
        let text = place_text(callee).unwrap_or_else(|| "this place".to_string());
        let action = format!(
            "a call of the `MutFn` in `{text}` (core-semantics.md §9.6: a `MutFn` is \
             called only through a unique access)"
        );
        self.check_through(object, at, &action);
        self.note_capture_write(object);
    }

    /// Record the bindings of `pattern` over `scrutinee`, when the scrutinee
    /// is declared to hold a `MutFn`, with the edits that rebind each at the
    /// start of `body`: inside a block body before its first statement, and
    /// around any other body as a new block.
    fn note_pattern_mut_fns(&mut self, pattern: &Pattern, scrutinee: &Expr, body: &Expr) {
        if let ExprKind::Block(b) = &body.kind {
            self.note_pattern_mut_fns_in_block(pattern, scrutinee, b);
            return;
        }
        self.note_pattern_mut_fns_with(pattern, scrutinee, |rebind| {
            vec![
                crate::resolver::TextEdit {
                    offset: body.span.offset,
                    length: 0,
                    replacement: format!("{{ {rebind} "),
                },
                crate::resolver::TextEdit {
                    offset: body.span.offset + body.span.length,
                    length: 0,
                    replacement: " }".to_string(),
                },
            ]
        });
    }

    fn note_pattern_mut_fns_in_block(&mut self, pattern: &Pattern, scrutinee: &Expr, b: &Block) {
        let first = b
            .stmts
            .first()
            .map(|st| st.span)
            .or(b.final_expr.as_ref().map(|e| e.span));
        let Some(sp) = first else {
            return;
        };
        let sep = if sp.line > b.span.line {
            format!("\n{}", " ".repeat(sp.column.saturating_sub(1)))
        } else {
            " ".to_string()
        };
        self.note_pattern_mut_fns_with(pattern, scrutinee, |rebind| {
            vec![crate::resolver::TextEdit {
                offset: sp.offset,
                length: 0,
                replacement: format!("{rebind}{sep}"),
            }]
        });
    }

    fn note_pattern_mut_fns_with(
        &mut self,
        pattern: &Pattern,
        scrutinee: &Expr,
        edits: impl Fn(&str) -> Vec<crate::resolver::TextEdit>,
    ) {
        let Some(from) = self.mut_fn_container(scrutinee) else {
            return;
        };
        for (n, _) in pattern.binding_name_spans() {
            if let Root::Local(i, j) = self.root_of(&n) {
                let rebind = format!("let mut {n} = {n};");
                self.pattern_mut_fns
                    .push(((i, j), from.clone(), edits(&rebind)));
            }
        }
    }

    /// Where `value`, a `let`'s initializer of a function type, takes a
    /// `MutFn` from, or `None` when it is not known to be one: an `own`
    /// `MutFn` parameter or another `MutFn` binding (`f`), or an element or
    /// field whose declared type holds a `MutFn` (`fs.pop().unwrap()` over
    /// `fs: Vec[MutFn()]`, `s.cb`). The empty string names no source.
    fn mut_fn_source(&self, value: &Expr) -> Option<String> {
        if let ExprKind::Identifier(n) = &value.kind {
            if self.own_mut_fn_params.contains_key(n)
                && self
                    .binding_root(n)
                    .is_some_and(|r| matches!(r, Root::Local(0, _)))
            {
                return Some(format!("`{n}`"));
            }
            if let Some(Root::Local(i, j)) = self.binding_root(n) {
                if self.mut_fn_lets.iter().any(|(r, _, _)| *r == (i, j))
                    || self.pattern_mut_fns.iter().any(|(r, _, _)| *r == (i, j))
                    || self.mut_closure_locals.iter().any(|(r, _)| *r == (i, j))
                {
                    return Some(format!("`{n}`"));
                }
            }
        }
        if !matches!(
            self.node_types.get(&value.id),
            Some((Type::Function { .. }, _))
        ) {
            return None;
        }
        self.mut_fn_container(value)
    }

    /// Where `value` holds a `MutFn`, by its declared type: the place it is
    /// taken out of (down through `pop`, `unwrap`, `?` and the like) is
    /// declared with a type that holds one (`Vec[MutFn()]`,
    /// `Option[MutFn()]`, a field typed `MutFn`).
    fn mut_fn_container(&self, value: &Expr) -> Option<String> {
        // Down through the calls that take an element out (`pop`,
        // `unwrap`, `remove`, ...) and `?` to the place it comes from.
        let mut e = value;
        loop {
            match &e.kind {
                ExprKind::MethodCall { object, method, .. }
                    if matches!(
                        method.as_str(),
                        "pop"
                            | "pop_front"
                            | "pop_back"
                            | "remove"
                            | "swap_remove"
                            | "take"
                            | "unwrap"
                            | "expect"
                            | "unwrap_or"
                            | "unwrap_or_else"
                            | "first"
                            | "last"
                    ) =>
                {
                    e = object
                }
                ExprKind::Question(inner) => e = inner,
                _ => break,
            }
        }
        let declared = self.place_type_expr(e)?;
        let (lo, hi) = (
            declared.span.offset,
            declared.span.offset + declared.span.length,
        );
        let holds = self.is_mut_fn(&declared)
            || self
                .tc
                .program
                .mut_fn_types
                .iter()
                .any(|k| k.0 >= lo && k.0 + k.1 <= hi);
        holds.then(|| match place_text(e) {
            Some(t) => format!("`{t}`"),
            None => "a declared `MutFn`".to_string(),
        })
    }

    /// The type a declaration writes for `place`, under any `ref`: a
    /// parameter's or an annotated `let`'s, a struct field's, and a
    /// collection's element type (the last type argument: `Vec[T]`,
    /// `Map[K, V]`).
    fn place_type_expr(&self, place: &Expr) -> Option<TypeExpr> {
        fn strip(t: &TypeExpr) -> TypeExpr {
            match &t.kind {
                TypeKind::Ref(inner) | TypeKind::MutRef(inner) => strip(inner),
                _ => t.clone(),
            }
        }
        match &place.kind {
            ExprKind::Identifier(n) => {
                let Some(Root::Local(i, j)) = self.binding_root(n) else {
                    return None;
                };
                self.declared_types
                    .iter()
                    .rev()
                    .find(|(r, _)| *r == (i, j))
                    .map(|(_, t)| strip(t))
            }
            ExprKind::FieldAccess { object, field } => {
                let (ty, _) = self.node_types.get(&object.id)?;
                let ty = match ty {
                    Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                    t => t,
                };
                let Type::Named { name, .. } = ty else {
                    return None;
                };
                let def = self.tc.program.items.iter().find_map(|it| match it {
                    Item::StructDef(s) if &s.name == name => Some(s),
                    _ => None,
                })?;
                let declared = strip(&def.fields.iter().find(|fl| &fl.name == field)?.ty);
                // A field typed by the struct's own parameter (`struct G[F]
                // { f: F }`) has the type the object's declaration gives
                // it (`h: G[MutFn() -> i64]`, B-2026-11-19-75).
                match struct_param_arg(def, &declared, || self.place_type_expr(object)) {
                    Some(arg) => Some(arg),
                    None => Some(declared),
                }
            }
            // A tuple's element (`(h.0)()` with `h: (MutFn() -> i64, i64)`,
            // B-2026-11-19-75).
            ExprKind::TupleIndex { object, index } => {
                let outer = self.place_type_expr(object)?;
                let TypeKind::Tuple(ts) = &outer.kind else {
                    return None;
                };
                ts.get(usize::try_from(*index).ok()?).map(strip)
            }
            ExprKind::Index { object, .. } => {
                let outer = self.place_type_expr(object)?;
                let TypeKind::Path(p) = &outer.kind else {
                    return None;
                };
                p.generic_args.as_ref()?.iter().rev().find_map(|a| match a {
                    GenericArg::Type(t) => Some(strip(t)),
                    _ => None,
                })
            }
            _ => None,
        }
    }

    /// A `MutFn(...)` type, under any `ref`s.
    fn is_mut_fn(&self, ty: &TypeExpr) -> bool {
        matches!(ty.kind, TypeKind::FnType { is_once: false, .. })
            && self
                .tc
                .program
                .mut_fn_types
                .contains(&SpanKey::from_span(&ty.span))
    }

    /// A write to `place` from inside a closure that captures its root makes
    /// that closure (and each enclosing one that captures it) a `MutFn`.
    fn note_capture_write(&mut self, place: &Expr) {
        if self.closures.is_empty() {
            return;
        }
        let mut p = place;
        while let ExprKind::Unary {
            op: UnaryOp::Deref,
            operand,
        } = &p.kind
        {
            p = operand;
        }
        let Some(root) = place_root(p) else {
            return;
        };
        if self.writes_through_a_handle(p) {
            return;
        }
        let depth = if root == "self" {
            0
        } else {
            match self
                .scope_index
                .get(root)
                .and_then(|v| v.last())
                .map(|&(i, _)| i)
            {
                Some(i) => i,
                None => return,
            }
        };
        for frame in self.closures.iter_mut().filter(|f| f.0 > depth) {
            frame.1.get_or_insert_with(|| root.to_string());
        }
    }

    /// A write into the object behind a `shared` handle (`cache.stream = ..`,
    /// `cache.items.push(..)`) leaves every captured place as it was: the
    /// capture is the handle, and any handle may write a `mut` field
    /// (§6.2), as a borrowed-`self` method does. So it reads the capture,
    /// and the closure stays an `Fn` (B-2026-10-26-10).
    fn writes_through_a_handle(&self, place: &Expr) -> bool {
        let mut p = place;
        loop {
            match &p.kind {
                ExprKind::FieldAccess { object, .. } => {
                    let mut t = self.node_types.get(&object.id).map(|(t, _)| t);
                    while let Some(Type::Ref(i) | Type::MutRef(i)) = t {
                        t = Some(i);
                    }
                    if t.is_some_and(|t| self.tc.is_shared_handle(t)) {
                        return true;
                    }
                    p = object;
                }
                ExprKind::TupleIndex { object, .. } | ExprKind::Index { object, .. } => p = object,
                _ => return false,
            }
        }
    }

    /// §9.6 at a call: a plain `Fn` parameter of a user function, or of any
    /// associated function, takes neither a closure that writes a capture nor
    /// a `MutFn` parameter.
    fn check_fn_kinds(&mut self, callee: &Expr, args: &[CallArg]) {
        // `Type.f(..)`, an associated function (B-2026-10-25-49).
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if let [ty, f] = segments.as_slice() {
                let key = format!("{ty}.{f}");
                if let Some(f) = self.method_decls.get(key.as_str()).copied() {
                    if f.self_param.is_none() {
                        self.check_arg_kinds(&key, f, args);
                    }
                }
            }
            return;
        }
        // The callee of an `OnceFn` call, a binding or a field
        // (`(job.run)()`, B-2026-11-07-37).
        if let Some((Type::OnceFunction { .. }, _)) = self.node_types.get(&callee.id) {
            self.once_calls.insert(SpanKey::from_span(&callee.span));
        }
        let ExprKind::Identifier(name) = &callee.kind else {
            return;
        };
        if self.lookup(name).is_some() {
            return;
        }
        if matches!(name.as_str(), "collect_all" | "collect_all_vec")
            && !self.fn_decls.contains_key(name.as_str())
        {
            self.removed_calls.push((
                callee.span,
                format!(
                    "`{name}` is removed (§11.7); a `par {{ … }}` block whose branches \
                     produce `Result` values without `?` already returns every result, \
                     in source order"
                ),
            ));
            return;
        }
        if name == "spawn" && !self.fn_decls.contains_key("spawn") {
            self.removed_calls.push((
                callee.span,
                "free `spawn` is removed (§11.1); a task starts only in `par { … }`, \
                 `par for` or `TaskGroup.spawn`, so it cannot outlive its scope"
                    .to_string(),
            ));
            return;
        }
        let Some(f) = self.fn_decls.get(name.as_str()).copied() else {
            return;
        };
        self.check_arg_kinds(name, f, args);
    }

    /// §9.6 at a method call: the same check against a program's own
    /// method.
    fn check_method_kinds(&mut self, call: &Expr, args: &[CallArg]) {
        let Some(key) = self
            .tc
            .method_callee_types
            .get(&SpanKey::from_span(&call.span))
        else {
            return;
        };
        let Some(f) = self.method_decls.get(key.as_str()).copied() else {
            return;
        };
        let name = key.clone();
        self.check_arg_kinds(&name, f, args);
    }

    /// A `MutFn` parameter held by a shared borrow (a bare or `ref` one)
    /// handed to a function slot: the slot calls it, through a forwarder
    /// over the borrow, and a `MutFn` is called only through an owned
    /// binding, an `own` parameter or a `mut ref` (§9.6; B-2026-11-19-141).
    fn check_fn_ref_args(&mut self, args: &[CallArg]) {
        for a in args {
            let ExprKind::Identifier(x) = &a.value.kind else {
                continue;
            };
            let key = SpanKey::from_span(&a.value.span);
            if !(self.tc.fn_ref_slot_args.contains(&key)
                || self.tc.fn_owned_slot_args.contains(&key))
                || self
                    .kind_errors
                    .iter()
                    .any(|(s, _, _)| s.offset == a.value.span.offset)
            {
                continue;
            }
            let Root::Local(i, j) = self.root_of(x) else {
                continue;
            };
            if i != 0 {
                continue;
            }
            if !self.shared_mut_fn_params.contains_key(x) {
                continue;
            }
            let declared = self
                .declared_types
                .iter()
                .find(|(r, _)| *r == (i, j))
                .map(|(_, t)| t.clone());
            let insert = |t: &TypeExpr, text: &str| FixIt {
                span: Span {
                    length: 0,
                    ..t.span
                },
                replacement: text.to_string(),
            };
            let (message, fix) = match &declared {
                // `f: ref MutFn(..)`, written.
                Some(t) if matches!(&t.kind, TypeKind::Ref(inner) if inner.span != t.span) => (
                    format!(
                        "`{x}` is a `MutFn` held by a shared borrow, so it cannot be passed \
                         to a function parameter, which calls it (core-semantics.md §9.6): a \
                         `MutFn` is called only through a mutable binding: a `let mut` local, \
                         a `mut ref` parameter, or an `own` parameter rebound with `let mut`. \
                         Declare the parameter `{x}: mut ref ...`"
                    ),
                    Some(insert(t, "mut ")),
                ),
                // A bare `f: MutFn(..)` (or `f: F` under a `MutFn` bound),
                // which D5 borrows (B-2026-11-20-9).
                _ => {
                    let escaping = declared.as_ref().is_some_and(|t| {
                        self.tc
                            .program
                            .escaping_fn_types
                            .contains(&SpanKey::from_span(&t.span))
                    });
                    (
                        format!(
                            "`{x}` is a borrowed `MutFn`, so it cannot be passed to a function \
                             parameter, which calls it (core-semantics.md §9.6): a `MutFn` is \
                             called only through a mutable binding: a `let mut` local, a \
                             `mut ref` parameter, or an `own` parameter rebound with `let mut`. \
                             Declare the parameter `{x}: mut ref ...`, or \
                             `{x}: own ...` if the function keeps it"
                        ),
                        declared
                            .as_ref()
                            .filter(|_| !escaping)
                            .map(|t| insert(t, "mut ref ")),
                    )
                }
            };
            self.shared_mut_fn_calls.push((a.value.span, message, fix));
        }
    }

    /// A plain `Fn` parameter of `f` takes neither a closure that writes a
    /// capture nor a `MutFn` (§9.6).
    fn check_arg_kinds(&mut self, name: &str, f: &Function, args: &[CallArg]) {
        let mut position = 0;
        for a in args {
            let param = match &a.label {
                Some(l) => f
                    .params
                    .iter()
                    .find(|p| p.pattern.binding_names().iter().any(|n| n == l)),
                None => {
                    position += 1;
                    f.params.get(position - 1)
                }
            };
            let Some(param) = param else {
                continue;
            };
            self.note_mut_fn_moved_into_param(name, param, &a.value);
            let mut ty = &param.ty;
            while let TypeKind::Ref(inner) | TypeKind::MutRef(inner) = &ty.kind {
                ty = inner;
            }
            // `f: F` under `F: Fn(..)` takes what an `Fn` parameter takes
            // (B-2026-11-19-76).
            if let Some(bound) = generic_fn_bound(f, ty) {
                ty = bound;
            }
            if !matches!(ty.kind, TypeKind::FnType { .. }) {
                self.check_slot_kinds(&a.value, ty);
                continue;
            }
            if !matches!(ty.kind, TypeKind::FnType { is_once: false, .. }) || self.is_mut_fn(ty) {
                continue;
            }
            let message = match &a.value.kind {
                ExprKind::Closure { .. } => match self.closure_writes.get(&a.value.span.offset) {
                    Some(n) => format!(
                        "the closure mutates {n}, so it is a MutFn, but {name} expects Fn \
                         (§9.6)"
                    ),
                    None => continue,
                },
                ExprKind::Identifier(x) => {
                    match self.root_of(x) {
                        Root::Local(0, _)
                            if self.mut_fn_params.contains(x)
                                || self.reaches_mut_fn_params.contains(x) =>
                        {
                            format!("`{x}` is a MutFn, but {name} expects Fn (§9.6)")
                        }
                        Root::Local(i, j) => match self.mut_closure_locals.iter().find(|(r, n)| {
                            *r == (i, j) && self.scopes[i][j].0 == *x && !n.is_empty()
                        }) {
                            Some((_, n)) => format!(
                                "`{x}` mutates {n}, so it is a MutFn, but {name} expects Fn (§9.6)"
                            ),
                            None => continue,
                        },
                        Root::SelfValue => continue,
                    }
                }
                _ => continue,
            };
            self.kind_errors.push((a.value.span, message, None));
        }
    }

    /// `m.iter_mut()` over a `Map` or `SortedMap`, whose item is
    /// `(ref K, mut ref V)` (collections.md; B-2026-11-03-17).
    fn map_iter_mut(&self, iterable: &Expr) -> bool {
        let ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } = &iterable.kind
        else {
            return false;
        };
        if method != "iter_mut" || !args.is_empty() {
            return false;
        }
        let Some((t, _)) = self.node_types.get(&object.id) else {
            return false;
        };
        let mut t = t;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        matches!(t, Type::Named { name, .. } if matches!(name.as_str(), "Map" | "SortedMap"))
    }

    /// §4.6: a bare `for` over a standard collection, or over an iterator
    /// that yields shared references, binds its elements as `ref`.
    fn for_binds_read_only(&self, iterable: &Expr) -> bool {
        let mut e = iterable;
        while let ExprKind::MethodCall { object, method, .. } = &e.kind {
            match method.as_str() {
                "iter_mut" | "values_mut" => return false,
                "iter" | "keys" | "values" => return true,
                "enumerate" | "rev" | "skip" | "take" | "step_by" | "filter" | "peekable"
                | "skip_while" | "take_while" => e = object,
                _ => return false,
            }
        }
        self.node_types
            .get(&iterable.id)
            .is_some_and(|(t, _)| TypeChecker::for_iterable_is_core_collection(t))
    }

    /// The edit that makes a bare `for` over a `Vec` or array bind its
    /// elements as `mut ref`: append `.iter_mut()` to the iterated place.
    /// Other iterables (a map, a set, an iterator chain) have no one edit.
    fn iter_mut_fix(&self, iterable: &Expr) -> Option<FixIt> {
        // `for x in v.iter()` says the read-only walk outright: the call
        // becomes `.iter_mut()` (B-2026-11-21-74).
        if let ExprKind::MethodCall {
            object,
            method,
            args,
            args_close_span,
            ..
        } = &iterable.kind
        {
            let end = object.span.offset + object.span.length;
            let close = args_close_span.offset + args_close_span.length;
            return (method == "iter"
                && args.is_empty()
                && args_close_span.length == 1
                && close > end
                && self.iter_mut_fix(object).is_some())
            .then(|| FixIt {
                span: Span {
                    offset: end,
                    length: close - end,
                    ..object.span
                },
                replacement: ".iter_mut()".to_string(),
            });
        }
        place_root(iterable)?;
        let mut t = &self.node_types.get(&iterable.id)?.0;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        let vec_like = match t {
            Type::Array { .. } => true,
            Type::Named { name, .. } => name == "Vec",
            _ => false,
        };
        vec_like.then(|| FixIt {
            span: Span {
                offset: iterable.span.offset + iterable.span.length,
                length: 0,
                ..iterable.span
            },
            replacement: ".iter_mut()".to_string(),
        })
    }

    fn method_writes_receiver(&self, call: &Expr, object: &Expr, method: &str) -> bool {
        self.receiver_mode_known(call, object, method)
            .unwrap_or_else(|| {
                MUTATING_BUILTINS.contains(&method)
                    || crate::ast::is_mutating_collection_method(method)
            })
    }

    /// Whether the method's own signature, or a mode the language states for
    /// it, writes its receiver; `None` when only its name is known.
    fn receiver_mode_known(&self, call: &Expr, object: &Expr, method: &str) -> Option<bool> {
        let key = self
            .tc
            .method_callee_types
            .get(&SpanKey::from_span(&call.span));
        // A stdlib type's own method (`Arena.push` takes `ref self`) wins over
        // the builtin-name guess; find it by the receiver's type name.
        let by_type = || {
            let mut t = &self.node_types.get(&object.id)?.0;
            while let Type::Ref(inner) | Type::MutRef(inner) = t {
                t = inner;
            }
            // Text (`Type::Str`, a `ref String` parameter's node type)
            // has no in-place sort either (B-2026-12-30-7).
            if matches!(t, Type::Str) && matches!(method, "sort" | "sort_by") {
                return Some(false);
            }
            let name = match t {
                Type::Named { name, .. } | Type::Shared(name) => name,
                _ => return None,
            };
            if let Some(m) = self.self_modes.get(&format!("{name}.{method}")) {
                return Some(matches!(m, SelfParam::MutRef));
            }
            // Every `Atomic` method takes a borrowed `self`: an atomic is
            // written through a shared reference (concurrency.md § Atomics),
            // so `swap` is not the collection method of that name
            // (B-2026-10-21-75).
            if name == "Atomic" {
                return Some(false);
            }
            // A `TaskGroup` is a handle its tasks are spawned through: a
            // plain `let` group and a bare `group: TaskGroup` parameter
            // spawn (design.md's `serve`, core-semantics §9.5), though the
            // library declares the builtin `spawn` with `mut ref self`
            // (B-2026-11-20-32).
            if name == "TaskGroup" {
                return Some(false);
            }
            // core-types.md's `mut ref self` methods of `Option`. `take` and
            // `replace` are builtins with no Kāra body, so nothing above
            // finds their mode, and a bare parameter's `o.take()` emptied the
            // caller's value (B-2026-11-07-16).
            if name == "Option"
                && matches!(
                    method,
                    "take" | "replace" | "get_or_insert" | "get_or_insert_with"
                )
            {
                return Some(true);
            }
            // B-2026-12-30-7: text has no in-place `sort` / `sort_by`
            // (`sorted` / `sorted_by` return a new `String`), so the
            // unresolved call is not a write through a `ref String` and
            // must not draw the ownership error (or its `mut ref` fix
            // cascade) beside the no-method diagnostic.
            if name == "String" && matches!(method, "sort" | "sort_by") {
                return Some(false);
            }
            // A baked stdlib impl is in the env only, and its signature
            // leaves the receiver out: the first parameter it lists is the
            // first after `self` (`BufReader.read_line`'s `buf: mut ref
            // String`), so the receiver comes from the library's source
            // (B-2026-11-20-32).
            let baked = crate::prelude::library_method_self_param(name, method)
                .filter(|_| {
                    self.tc
                        .env
                        .impls
                        .iter()
                        .any(|imp| &imp.target_type == name && imp.methods.contains_key(method))
                })
                .map(|sp| matches!(sp, SelfParam::MutRef));
            // A growable collection whose methods are compiler builtins
            // (`VecDeque.push_back`) is the one the mutating names describe;
            // a value type's `reverse` (`Vector`) is not (B-2026-11-09-101).
            baked.or_else(|| {
                matches!(
                    name.as_str(),
                    "Vec"
                        | "VecDeque"
                        | "String"
                        | "Map"
                        | "Set"
                        | "SortedMap"
                        | "SortedSet"
                        | "PriorityQueue"
                )
                .then(|| {
                    MUTATING_BUILTINS.contains(&method)
                        || crate::ast::is_mutating_collection_method(method)
                })
            })
        };
        match key.and_then(|k| self.self_modes.get(k)) {
            Some(m) => Some(matches!(m, SelfParam::MutRef)),
            None => by_type(),
        }
    }

    /// An assignment writes the slot `target` names; the places it projects
    /// from are what it writes through. A bare name is a rebinding.
    fn check_assign(&mut self, target: &Expr) {
        match &target.kind {
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => {
                self.assigning = true;
                self.check_through(object, target.span, "an assignment through it");
                self.assigning = false;
            }
            ExprKind::Unary {
                op: UnaryOp::Deref,
                operand,
            } => self.check_through(operand, target.span, "an assignment through it"),
            // §5.9: the item of a bare `for` is a `ref` into the collection,
            // so assigning it is a write through that `ref`, also when it is
            // a `Copy` value that reads as one (§5.10). Accepted, it changed
            // nothing in the collection (B-2026-10-19-45). A local bound from
            // the item is its own binding, which an assignment rebinds.
            ExprKind::Identifier(n) if self.is_for_item(n) => {
                let message = self.read_only_message(target, "an assignment through it");
                let fix = self.lookup(n).and_then(|b| b.2.clone());
                self.errors.push((target.span, message, fix));
            }
            _ => {}
        }
    }

    /// Walk `place`'s projection chain from the outside in; the first step
    /// that is a reference or a handle decides.
    /// A write into `place` lands in the object of the nearest `shared` or
    /// `sync` value its projection chain passes through; the field it is
    /// reached by must be `mut` there (design.md § Shared types: "Assigning
    /// a non-`mut` field is an error", and "A method changes the object
    /// through its `mut` fields"). A plain assignment and a `mut` argument
    /// are the field gate's (`infer_field_access`); this covers a compound
    /// assignment and a method that writes its receiver (B-2026-12-02-228).
    fn check_shared_field_write(&mut self, place: &Expr, at: Span) {
        let mut cur = place;
        loop {
            cur = match &cur.kind {
                ExprKind::FieldAccess { object, field } => {
                    let mut ty = match self.node_types.get(&object.id) {
                        Some((t, _)) => t,
                        None => return,
                    };
                    while let Type::Ref(inner) | Type::MutRef(inner) = ty {
                        ty = inner;
                    }
                    let name = match ty {
                        Type::Named { name, .. } | Type::Shared(name) => name,
                        _ => {
                            cur = object;
                            continue;
                        }
                    };
                    let Some(info) = self.tc.env.structs.get(name) else {
                        cur = object;
                        continue;
                    };
                    if !(info.is_shared || info.is_par) {
                        cur = object;
                        continue;
                    }
                    if info.mut_fields.contains(field) {
                        return;
                    }
                    let message = if info.is_par {
                        format!(
                            "field '{name}.{field}' of the sync type '{name}' cannot be \
                             written: a sync value's plain fields are fixed at construction, \
                             and state that changes lives in an `Atomic[T]` or `Mutex[T]` field"
                        )
                    } else {
                        format!("shared struct field '{name}.{field}' is not declared mut")
                    };
                    let decl = (!info.is_par)
                        .then(|| self.tc.shared_field_decl_name_span(name, field))
                        .flatten();
                    let (message, fix) = match decl {
                        Some(name_span) => (
                            format!("{message}; declare it `mut {field}` in `{name}`"),
                            Some(FixIt {
                                span: Span {
                                    length: 0,
                                    ..name_span
                                },
                                replacement: "mut ".to_string(),
                            }),
                        ),
                        None => (message, None),
                    };
                    self.shared_field_writes.push((at, message, fix));
                    return;
                }
                ExprKind::TupleIndex { object, .. } | ExprKind::Index { object, .. } => object,
                _ => return,
            };
        }
    }

    fn check_through(&mut self, place: &Expr, at: Span, action: &str) {
        let mut cur = place;
        loop {
            if let ExprKind::Identifier(n) = &cur.kind {
                if let Origin::OwnedPattern(at) = self.origin_of(n) {
                    self.written_pattern_bindings.insert(at);
                }
            }
            match self.step(cur) {
                Step::ReadOnly => {
                    let message = self.read_only_message(cur, action);
                    let fix = match &cur.kind {
                        ExprKind::SelfValue => self.self_fix.clone(),
                        ExprKind::Identifier(n) if n == "self" => self.self_fix.clone(),
                        ExprKind::Identifier(n) => self.lookup(n).and_then(|b| b.2.clone()),
                        _ => None,
                    };
                    self.errors.push((at, message, fix));
                    return;
                }
                Step::Writable => return,
                Step::Continue => {}
            }
            cur = match &cur.kind {
                ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. }
                | ExprKind::Index { object, .. } => object,
                // `(*x).f = ..`, `(*x).push(..)`: the write goes through
                // what `x` refers to, so `x` decides (B-2026-11-20-14).
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } => operand,
                ExprKind::Identifier(n) => {
                    if let Some((ro, text)) = self.bound_from_read_only(cur) {
                        let through = format!("through `{n}` (bound from `{text}`)");
                        let action = if action.contains(&format!("`{n}.")) {
                            format!("{action}, with `{n}` bound from `{text}`,")
                        } else if action.contains("through it") {
                            action.replace("through it", &through)
                        } else {
                            format!("{action} {through}")
                        };
                        let message = self.read_only_message_as(&ro.at, &action, ro.origin);
                        self.errors.push((at, message, ro.fix));
                    }
                    return;
                }
                _ => return,
            };
        }
    }

    /// Where `place` is read-only, if it is: `check_through`'s walk without
    /// its effects.
    fn read_only_step(&self, place: &Expr) -> Option<ReadOnlyAt> {
        let mut cur = place;
        loop {
            match self.step(cur) {
                Step::ReadOnly => {
                    let (origin, fix) = match &cur.kind {
                        ExprKind::SelfValue => (Origin::Owned, self.self_fix.clone()),
                        ExprKind::Identifier(n) if n == "self" => {
                            (Origin::Owned, self.self_fix.clone())
                        }
                        ExprKind::Identifier(n) => {
                            (self.origin_of(n), self.lookup(n).and_then(|b| b.2.clone()))
                        }
                        _ => (Origin::Owned, None),
                    };
                    return Some(ReadOnlyAt {
                        at: cur.clone(),
                        origin,
                        fix,
                    });
                }
                Step::Writable => return None,
                Step::Continue => {}
            }
            cur = match &cur.kind {
                ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. }
                | ExprKind::Index { object, .. } => object,
                ExprKind::Identifier(_) => return self.bound_from_read_only(cur).map(|r| r.0),
                _ => return None,
            };
        }
    }

    /// The read-only place a non-`Copy` plain pattern binding `e` was bound
    /// from, and that place as written.
    fn bound_from_read_only(&self, e: &Expr) -> Option<(ReadOnlyAt, String)> {
        let ExprKind::Identifier(n) = &e.kind else {
            return None;
        };
        let Origin::OwnedPattern(at) = self.origin_of(n) else {
            return None;
        };
        if self.holds_a_copy(e) {
            return None;
        }
        self.pattern_read_only.get(&at).cloned()
    }

    /// Record, for each plain binding of `pattern`, the read-only place
    /// `scrutinee` is reached through, before the bindings are in scope.
    fn note_pattern_read_only(&mut self, pattern: &Pattern, scrutinee: &Expr) {
        let Some(text) = place_text(scrutinee) else {
            return;
        };
        let Some(ro) = self.read_only_step(scrutinee) else {
            return;
        };
        for (_, sp) in pattern.binding_name_spans() {
            self.pattern_read_only
                .insert(sp.offset, (ro.clone(), text.clone()));
        }
    }

    /// `.to_vec()` after `value`, when it is a read-only `Slice[T]`
    /// written as a postfix expression other than a range subscript.
    fn to_vec_fix(&self, value: &Expr) -> Option<FixIt> {
        let view = matches!(
            self.node_types.get(&value.id),
            Some((Type::Slice { mutable: false, .. }, _))
        );
        let postfix = match &value.kind {
            ExprKind::Index { index, .. } => !matches!(index.kind, ExprKind::Range { .. }),
            ExprKind::MethodCall { .. }
            | ExprKind::Call { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Identifier(_) => true,
            _ => false,
        };
        (view && postfix).then(|| FixIt {
            span: Span {
                offset: value.span.offset + value.span.length,
                length: 0,
                ..value.span
            },
            replacement: ".to_vec()".to_string(),
        })
    }

    /// The error for a write through `at`, the read-only step, worded by
    /// where the borrow came from so the fix can be named.
    fn read_only_message(&self, at: &Expr, action: &str) -> String {
        let origin = match &at.kind {
            ExprKind::Identifier(n) => self.origin_of(n),
            _ => Origin::Owned,
        };
        self.read_only_message_as(at, action, origin)
    }

    /// `read_only_message` for a binding whose origin is `origin`.
    fn read_only_message_as(&self, at: &Expr, action: &str, origin: Origin) -> String {
        let (name, origin) = match &at.kind {
            ExprKind::SelfValue => {
                let action = action.replace("through it", "through `self`");
                return format!(
                    "the receiver is `ref self`, so {action} cannot modify it \
                     (core-semantics.md §5.9). Declare the method `mut ref self`"
                );
            }
            ExprKind::Identifier(n) if n == "self" => {
                let action = action.replace("through it", "through `self`");
                return format!(
                    "the receiver is `ref self`, so {action} cannot modify it \
                     (core-semantics.md §5.9). Declare the method `mut ref self`"
                );
            }
            ExprKind::Identifier(n)
                if matches!(
                    self.node_types.get(&at.id),
                    Some((Type::Slice { mutable: false, .. }, _))
                ) =>
            {
                let ty = type_display(&self.node_types[&at.id].0);
                let action = action.replace("through it", &format!("through `{n}`"));
                return format!(
                    "`{n}` is a read-only `{ty}`, a view of another value's elements, \
                     so {action} cannot modify it \
                     (library/collections.md: changing a slice in place needs a \
                     `mut Slice[T]`). Write through the sequence itself, pass \
                     `mut v[a..b]` to a `mut Slice[T]` parameter, or copy the \
                     elements with `.to_vec()`"
                );
            }
            ExprKind::Identifier(n) => (n.as_str(), origin),
            _ => {
                return format!(
                    "this place is a shared `ref`, so {action} cannot modify it \
                     (core-semantics.md §5.9). Borrow it as `mut ref` to write through it"
                )
            }
        };
        let action = action.replace("through it", &format!("through `{name}`"));
        match origin {
            Origin::Param => {
                let param = self
                    .lookup(name)
                    .and_then(|b| b.2.as_ref())
                    .and_then(|fix| self.params_by_fix.get(&fix.span.offset));
                let (param, bare) = match param {
                    Some((p, bare)) => (p.as_str(), *bare),
                    None => (name, false),
                };
                let owns = self
                    .lookup(name)
                    .and_then(|b| b.2.as_ref())
                    .is_some_and(|f| f.replacement == "own ");
                if owns && param != name {
                    return format!(
                        "`{name}` is bound from the bare parameter `{param}`, which borrows \
                         (design.md § Parameter modes), so {action} cannot modify it \
                         (core-semantics.md §5.9). Rust's `let mut {name} = {param};` takes \
                         an owned argument to change: declare it `{param}: own ...`, or \
                         `{param}: mut ref ...` with its call sites marked `mut` to change \
                         the caller's value"
                    );
                }
                if owns && param == name {
                    return format!(
                        "`{name}` is bound from the bare parameter `{name}`, which borrows \
                         (design.md § Parameter modes), so {action} cannot modify it \
                         (core-semantics.md §5.9). Rust's `let mut {name} = {name};` changes \
                         an owned argument: declare it `{name}: own ...`, or `{name}: mut \
                         ref ...` with its call sites marked `mut` to change the caller's \
                         value"
                    );
                }
                let what = if bare {
                    "a bare parameter, which borrows (design.md § Parameter modes)"
                } else {
                    "a `ref` parameter"
                };
                let copy = if bare {
                    "; to change a copy of its own instead, take it `own` or `.clone()` it"
                } else {
                    ""
                };
                if param == name {
                    format!(
                        "`{name}` is {what}, so {action} cannot modify it \
                         (core-semantics.md §5.9). Declare it `{name}: mut ref ...` and mark \
                         its call sites `mut`{copy}"
                    )
                } else {
                    format!(
                        "`{name}` is bound from `{param}`, {what}, so {action} cannot modify \
                         it (core-semantics.md §5.9). Declare `{param}: mut ref ...` and mark \
                         its call sites `mut`{copy}"
                    )
                }
            }
            Origin::SelfCopy => format!(
                "`{name}` copies the receiver `ref self` (core-semantics.md §4.6), so \
                 {action} cannot modify it (§5.9). Declare the method `mut ref self`"
            ),
            Origin::ForElem => format!(
                "`{name}` is a `ref` to an element of the collection the `for` iterates \
                 (§4.6), so {action} cannot modify it (core-semantics.md §5.9). Iterate \
                 with `.iter_mut()`"
            ),
            Origin::ForElemCopy => format!(
                "`{name}` is bound from a `ref` to an element of the collection the `for` \
                 iterates (§4.6), so it is that `ref` too, and {action} cannot modify it \
                 (core-semantics.md §5.9). Write `.clone()` where it is bound to change a \
                 copy of its own"
            ),
            Origin::ForElemInto => format!(
                "`{name}` is bound from a `ref` to an element of the collection the `for` \
                 iterates (§4.6), so it is that `ref` too, and {action} cannot modify it \
                 (core-semantics.md §5.9). The collection is not used in or after the \
                 loop, so the fix iterates it with `.into_iter()`, which makes each \
                 element owned"
            ),
            Origin::MapKey => format!(
                "`{name}` is a `ref` to a key of the map the `for` iterates: `iter_mut()` \
                 lends only the values (collections.md), so {action} cannot modify it \
                 (core-semantics.md §5.9). Changing a key in place would break the map; \
                 `remove` the entry and `insert` it under the new key"
            ),
            Origin::RefPattern => format!(
                "`{name}` is bound by `ref`, so {action} cannot modify it \
                 (core-semantics.md §5.9). Bind it as `mut ref {name}` from a mutable \
                 owned scrutinee"
            ),
            Origin::ClosureParam => format!(
                "`{name}` is an annotated bare closure parameter, which borrows (design.md \
                 § Parameter modes), so {action} cannot modify it (core-semantics.md §5.9). \
                 Take it by value with `|{name}: own ...|`, or `.clone()` it into a binding \
                 of its own"
            ),
            Origin::Owned | Origin::OwnedPattern(_) | Origin::MutRefPattern => format!(
                "`{name}` is a shared `ref`, so {action} cannot modify it \
                 (core-semantics.md §5.9). Borrow it as `mut ref` to write through it"
            ),
        }
    }

    fn step(&self, e: &Expr) -> Step {
        // The item of a bare `for` is a `ref` into the collection (§4.6),
        // whatever type inference left on the binding: an element type still
        // open when the loop was checked (`let mut v = [1, 2]; for x in mut
        // ref v`) typed it `mut ref`, and `*x += 1` was accepted and changed
        // nothing (B-2026-11-20-14).
        let for_item = matches!(&e.kind, ExprKind::Identifier(n)
            if matches!(self.origin_of(n), Origin::ForElem | Origin::ForElemCopy | Origin::ForElemInto));
        let named_read_only = match &e.kind {
            ExprKind::SelfValue => self.self_read_only,
            ExprKind::Identifier(n) if n == "self" => self.self_read_only,
            ExprKind::Identifier(n) => match self.origin_of(n) {
                Origin::Owned | Origin::OwnedPattern(_) | Origin::ClosureParam => false,
                Origin::MutRefPattern => return Step::Writable,
                _ => true,
            },
            _ => false,
        };
        let Some((ty, _)) = self.node_types.get(&e.id) else {
            return if named_read_only {
                Step::ReadOnly
            } else {
                Step::Writable
            };
        };
        // §5.9's exception: a handle's `mut` fields are writable through any
        // handle, however it was reached (§6.2 checks them at run time).
        if self.is_handle(ty) {
            return Step::Writable;
        }
        // A `Slice[T]` is a read-only view; only a `mut Slice[T]` writes
        // (library/collections.md, "Changing in place"; B-2026-10-15-61).
        if let (true, Type::Slice { mutable, .. }) = (self.assigning, ty) {
            return if *mutable {
                Step::Writable
            } else {
                Step::ReadOnly
            };
        }
        match ty {
            Type::Ref(inner) if self.is_handle(inner) => Step::Writable,
            Type::Ref(_) => Step::ReadOnly,
            Type::MutRef(inner) if for_item && !self.is_handle(inner) => Step::ReadOnly,
            Type::MutRef(_) => Step::Writable,
            _ if named_read_only => Step::ReadOnly,
            _ => Step::Continue,
        }
    }

    fn is_handle(&self, ty: &Type) -> bool {
        match ty {
            Type::Shared(_) | Type::Rc(_) | Type::Arc(_) => true,
            Type::Named { name, .. } => {
                self.tc
                    .env
                    .structs
                    .get(name)
                    .is_some_and(|s| s.is_shared || s.is_par)
                    || self
                        .tc
                        .env
                        .enums
                        .get(name)
                        .is_some_and(|s| s.is_shared || s.is_par)
            }
            _ => false,
        }
    }
}

/// Every read of the identifier `name` in `e`, with the branches it sits in.
fn uses_in_expr(e: &Expr, name: &str, branch: &mut Vec<(usize, usize)>, out: &mut Vec<Use>) {
    let at = e.span.offset;
    match &e.kind {
        ExprKind::Identifier(n) if n == name => {
            out.push((at, branch.clone(), (e.span.line, e.span.column)))
        }
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            uses_in_expr(condition, name, branch, out);
            branch.push((at, 1));
            uses_in_block(then_block, name, branch, out);
            branch.pop();
            if let Some(x) = else_branch {
                branch.push((at, 2));
                uses_in_expr(x, name, branch, out);
                branch.pop();
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            uses_in_expr(value, name, branch, out);
            branch.push((at, 1));
            uses_in_block(then_block, name, branch, out);
            branch.pop();
            if let Some(x) = else_branch {
                branch.push((at, 2));
                uses_in_expr(x, name, branch, out);
                branch.pop();
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            uses_in_expr(scrutinee, name, branch, out);
            for (i, arm) in arms.iter().enumerate() {
                branch.push((at, i + 1));
                if let Some(g) = &arm.guard {
                    uses_in_expr(g, name, branch, out);
                }
                uses_in_expr(&arm.body, name, branch, out);
                branch.pop();
            }
        }
        _ => for_each_child_public(e, &mut |c| match c {
            Child::Expr(x) => uses_in_expr(x, name, branch, out),
            Child::Block(b) => uses_in_block(b, name, branch, out),
        }),
    }
}

/// The end of the `return` that ends `b`, when `b` holds no `break` or
/// `continue` that could leave it another way.
fn block_return_end(b: &Block) -> Option<usize> {
    let last = match (&b.final_expr, b.stmts.last()) {
        (Some(e), _) => e.as_ref(),
        (None, Some(s)) => match &s.kind {
            StmtKind::Expr(e) => e,
            _ => return None,
        },
        (None, None) => return None,
    };
    if !matches!(last.kind, ExprKind::Return(_)) {
        return None;
    }
    let mut jumps = false;
    crate::index_disjoint::for_each_block_child(b, &mut |c| jumps |= child_jumps(c));
    (!jumps).then_some(last.span.offset + last.span.length)
}

/// Whether a `break` or `continue` is anywhere inside, closures aside.
fn child_jumps(c: Child<'_>) -> bool {
    match c {
        Child::Expr(e) => match &e.kind {
            ExprKind::Break { .. } | ExprKind::Continue { .. } => true,
            ExprKind::Closure { .. } => false,
            _ => {
                let mut j = false;
                for_each_child_public(e, &mut |c| j |= child_jumps(c));
                j
            }
        },
        Child::Block(b) => {
            let mut j = false;
            crate::index_disjoint::for_each_block_child(b, &mut |c| j |= child_jumps(c));
            j
        }
    }
}

fn uses_in_block(b: &Block, name: &str, branch: &mut Vec<(usize, usize)>, out: &mut Vec<Use>) {
    crate::index_disjoint::for_each_block_child(b, &mut |c| match c {
        Child::Expr(x) => uses_in_expr(x, name, branch, out),
        Child::Block(b) => uses_in_block(b, name, branch, out),
    });
}

/// A place expression as written: `self.items`, `b.items[]`.
pub(super) fn place_text(e: &Expr) -> Option<String> {
    Some(match &e.kind {
        ExprKind::Identifier(n) => n.clone(),
        ExprKind::SelfValue => "self".to_string(),
        ExprKind::FieldAccess { object, field } => format!("{}.{field}", place_text(object)?),
        ExprKind::TupleIndex { object, index } => format!("{}.{index}", place_text(object)?),
        ExprKind::Index { object, .. } => format!("{}[..]", place_text(object)?),
        _ => return None,
    })
}

/// The binding a place expression is rooted at.
fn place_root(e: &Expr) -> Option<&str> {
    match &e.kind {
        ExprKind::Identifier(n) => Some(n),
        ExprKind::SelfValue => Some("self"),
        ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } => place_root(object),
        _ => None,
    }
}

/// An owned `Vec` / `VecDeque` / `Set` / `Map` / `String` whose type mentions
/// no reference, so no part of it can borrow from anything (B-2026-10-21-2).
fn owned_collection(t: &Type) -> bool {
    fn ref_free(t: &Type) -> bool {
        match t {
            Type::Ref(_) | Type::MutRef(_) => false,
            Type::Named { name, args } => name != "StringSlice" && args.iter().all(ref_free),
            Type::Tuple(ts) => ts.iter().all(ref_free),
            Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char | Type::Str => {
                true
            }
            _ => false,
        }
    }
    match t {
        Type::Str => true,
        Type::Named { name, args } => {
            matches!(
                name.as_str(),
                "Vec" | "VecDeque" | "Set" | "SortedSet" | "Map" | "SortedMap"
            ) && args.iter().all(ref_free)
        }
        _ => false,
    }
}

/// The function-trait bound of the generic parameter `ty` names in `f`
/// (`F: MutFn() -> i64`, in the brackets or a `where`), as the `FnType`
/// the bound parses to. A generic `F`'s calls and arguments follow its
/// bound's kind, not the instance's (core-semantics §9.6,
/// B-2026-11-19-76).
fn generic_fn_bound<'f>(f: &'f Function, ty: &TypeExpr) -> Option<&'f TypeExpr> {
    let TypeKind::Path(p) = &ty.kind else {
        return None;
    };
    let [name] = p.segments.as_slice() else {
        return None;
    };
    if p.generic_args.is_some() {
        return None;
    }
    let inline = f
        .generic_params
        .iter()
        .flat_map(|g| &g.params)
        .filter(|g| &g.name == name)
        .flat_map(|g| &g.bounds);
    let wheres = f
        .where_clause
        .iter()
        .flat_map(|w| &w.constraints)
        .filter_map(|c| match c {
            WhereConstraint::TypeBound {
                type_name, bounds, ..
            } if type_name == name => Some(bounds),
            _ => None,
        })
        .flatten();
    inline.chain(wheres).find_map(|b| b.fn_sig.as_deref())
}

/// When `declared`, a field's written type, is one of `def`'s own type
/// parameters (`struct G[F] { f: F }`), the argument `outer`, the
/// struct's instantiated type (`G[MutFn() -> i64]`), gives it.
fn struct_param_arg(
    def: &StructDef,
    declared: &TypeExpr,
    outer: impl FnOnce() -> Option<TypeExpr>,
) -> Option<TypeExpr> {
    let TypeKind::Path(p) = &declared.kind else {
        return None;
    };
    let [name] = p.segments.as_slice() else {
        return None;
    };
    if p.generic_args.is_some() {
        return None;
    }
    let i = def
        .generic_params
        .as_ref()?
        .params
        .iter()
        .position(|g| !g.is_const && &g.name == name)?;
    let outer = outer()?;
    let TypeKind::Path(op) = &outer.kind else {
        return None;
    };
    match op.generic_args.as_ref()?.get(i)? {
        GenericArg::Type(t) => Some(t.clone()),
        _ => None,
    }
}
