//! v2 core §9.5 (`docs/core-semantics.md`): `TaskGroup` tasks borrow.
//!
//! The closure passed to `TaskGroup.spawn` is not escaping, so it captures
//! by `ref` / `mut ref` as §9.1 infers, and the group then borrows the
//! closure's origins until it drops (dropping a group joins its tasks). So,
//! while the group lives:
//!
//! - a captured place may not be written or moved;
//! - a place one task captures by `mut ref` may not be captured by another;
//! - a captured place that drops before the group (declared after it, or in
//!   a loop body) is taken by move instead (§9.1): a non-`Copy` place is
//!   reported by the ownership pass on its next use (E0500), a `Copy` place
//!   captured by `mut ref` may not be used again here.
//!
//! A source-order pass over each function body, run by the strict commands
//! only. The group lives from its `let` to the end of the enclosing block.

use super::*;
use crate::index_disjoint::{for_each_child_public, Child};

/// Builtin collection methods that write their receiver.
const MUTATING_BUILTINS: &[&str] = &[
    "push",
    "pop",
    "insert",
    "remove",
    "clear",
    "truncate",
    "sort",
    "sort_by",
    "sort_by_key",
    "reverse",
    "swap",
    "extend",
    "append",
    "retain",
    "drain",
    "dedup",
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

/// One binding in scope: its name and where it was declared, which tells
/// shadowed bindings apart.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Decl {
    offset: usize,
}

#[derive(Clone)]
struct Group {
    name: String,
    decl: Decl,
    /// The group's block ends here; the group drops there.
    end: usize,
    /// A parameter (`group: ref TaskGroup`): no local of the function can
    /// be declared before it, so the repair is to take the place as a
    /// parameter too (B-2026-10-15-72).
    param: bool,
    /// Not a group: a binding a closure literal is assigned to
    /// (`f = || ..`). It outlives the places declared after it, so the
    /// closure takes those by move exactly as a task does (§9.1,
    /// B-2026-11-27-47, -48); only that half of the group rules applies.
    holder: bool,
}

/// A spawn's capture of an outer place.
struct Capture {
    group: usize,
    name: String,
    decl: Decl,
    spawn: Span,
    mutable: bool,
    in_loop: bool,
    /// The closure passed to `spawn`.
    closure: Span,
    copy: bool,
    /// The places under the binding the task names, as field paths
    /// (`p.x` is `["x"]`, `p` and `p.v[i]` stop at the binding and at `v`):
    /// two tasks that name only disjoint fields do not overlap (§5.6, §9.1).
    paths: Vec<Vec<String>>,
    /// The paths the task writes: its `mut ref` is exclusive only over
    /// these, so a task that writes `p.a` and one that reads `p.b` do not
    /// overlap (B-2026-11-15-126).
    mut_paths: Vec<Vec<String>>,
}

/// A write or move of a place, for checking against the live borrows.
struct Write {
    name: String,
    decl: Decl,
    /// The field path written under the binding (empty for the whole).
    path: Vec<String>,
    span: Span,
    what: &'static str,
}

struct Walk<'t, 'a> {
    tc: &'t TypeChecker<'a>,
    node_types: &'t FxHashMap<crate::ids::NodeId, (Type, u32)>,
    self_modes: &'t FxHashMap<String, SelfParam>,
    scopes: Vec<Vec<(String, Decl)>>,
    scope_index: FxHashMap<String, Vec<(usize, usize)>>,
    /// Each declaration's span, by its offset.
    decl_spans: FxHashMap<usize, Span>,
    /// Each open group's index, with the scope depth it was declared at.
    open_groups: Vec<(usize, usize)>,
    groups: Vec<Group>,
    captures: Vec<Capture>,
    writes: Vec<Write>,
    /// Every use of an outer binding outside the spawned closures.
    uses: Vec<Write>,
    errors: Vec<(Span, String)>,
    /// Captures taken by move because the place drops before the group:
    /// the closure's span, the place and the group.
    moved: Vec<(Span, String, String, bool, bool)>,
    loop_depth: usize,
}

impl<'a> TypeChecker<'a> {
    /// Runs the pass. Returns the captures taken by move, and reports its
    /// errors when `emit` is set.
    pub(super) fn core_taskgroup_pass(
        &mut self,
        node_types: &FxHashMap<crate::ids::NodeId, (Type, u32)>,
        emit: bool,
    ) -> FxHashMap<SpanKey, Vec<(String, String, bool, bool)>> {
        let mut self_modes: FxHashMap<String, SelfParam> = FxHashMap::default();
        let mut fns: Vec<&Function> = Vec::new();
        for item in &self.program.items {
            match item {
                Item::Function(f) => fns.push(f),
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
                            fns.push(m.as_ref());
                        }
                    }
                }
                _ => {}
            }
        }
        let mut errors = Vec::new();
        let mut moved: FxHashMap<SpanKey, Vec<(String, String, bool, bool)>> = FxHashMap::default();
        for f in fns.into_iter().filter(|f| !f.stdlib_origin) {
            let mut w = Walk {
                tc: self,
                node_types,
                self_modes: &self_modes,
                scopes: vec![f
                    .params
                    .iter()
                    .flat_map(|p| p.pattern.binding_names())
                    .map(|n| (n, Decl { offset: 0 }))
                    .collect()],
                scope_index: FxHashMap::default(),
                decl_spans: FxHashMap::default(),
                open_groups: Vec::new(),
                groups: Vec::new(),
                captures: Vec::new(),
                writes: Vec::new(),
                uses: Vec::new(),
                errors: Vec::new(),
                moved: Vec::new(),
                loop_depth: 0,
            };
            w.rebuild_index();
            w.block(&f.body);
            w.finish();
            errors.extend(w.errors);
            for (closure, name, group, param, holder) in w.moved {
                moved
                    .entry(SpanKey::from_span(&closure))
                    .or_default()
                    .push((name, group, param, holder));
            }
        }
        if emit {
            for (span, message) in errors {
                self.type_error(message, span, TypeErrorKind::TypeMismatch);
            }
        }
        moved
    }
}

impl Walk<'_, '_> {
    fn rebuild_index(&mut self) {
        self.scope_index.clear();
        for (i, scope) in self.scopes.iter().enumerate() {
            for (j, (n, _)) in scope.iter().enumerate() {
                self.scope_index.entry(n.clone()).or_default().push((i, j));
            }
        }
    }

    fn push_scope(&mut self, scope: Vec<(String, Decl)>) {
        let i = self.scopes.len();
        for (j, (n, _)) in scope.iter().enumerate() {
            self.scope_index.entry(n.clone()).or_default().push((i, j));
        }
        self.scopes.push(scope);
    }

    fn pop_scope(&mut self) {
        if let Some(scope) = self.scopes.pop() {
            for (n, _) in scope.iter().rev() {
                if let Some(v) = self.scope_index.get_mut(n) {
                    v.pop();
                }
            }
        }
    }

    fn lookup(&self, name: &str) -> Option<Decl> {
        let &(i, j) = self.scope_index.get(name)?.last()?;
        self.scopes.get(i)?.get(j).map(|(_, d)| *d)
    }

    fn declare(&mut self, name: String, span: Span) {
        self.decl_spans.insert(span.offset, span);
        if !self.scopes.is_empty() {
            let i = self.scopes.len() - 1;
            let j = self.scopes[i].len();
            self.scope_index
                .entry(name.clone())
                .or_default()
                .push((i, j));
            self.scopes[i].push((
                name,
                Decl {
                    offset: span.offset,
                },
            ));
        }
    }

    /// Walk `inner` with `pattern`'s bindings declared in a scope of their
    /// own.
    fn bound(&mut self, pattern: &Pattern, inner: impl FnOnce(&mut Self)) {
        self.push_scope(Vec::new());
        for (n, at) in pattern.binding_name_spans() {
            self.declare(n, at);
        }
        inner(self);
        self.pop_scope();
    }

    fn block(&mut self, b: &Block) {
        self.push_scope(Vec::new());
        let depth = self.scopes.len();
        for s in &b.stmts {
            self.stmt(s);
        }
        if let Some(e) = &b.final_expr {
            self.expr(e);
        }
        // Groups declared in this block drop at its end.
        let end = b.span.offset + b.span.length;
        while let Some(&(g, d)) = self.open_groups.last() {
            if d < depth {
                break;
            }
            self.groups[g].end = end;
            self.open_groups.pop();
        }
        self.pop_scope();
    }

    /// `TaskGroup.new()`, or `TaskGroup.isolating()` (§11.12), whose group
    /// borrows the same way.
    fn is_taskgroup_new(e: &Expr) -> bool {
        let makes = |m: &str| matches!(m, "new" | "isolating");
        match &e.kind {
            ExprKind::MethodCall { object, method, .. } => {
                makes(method) && matches!(&object.kind, ExprKind::Identifier(n) if n == "TaskGroup")
            }
            ExprKind::Call { callee, .. } => matches!(
                &callee.kind,
                ExprKind::Path { segments, .. } if segments.len() == 2 && segments[0] == "TaskGroup" && makes(&segments[1])
            ),
            _ => false,
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let { pattern, value, .. } => {
                self.expr(value);
                if let ExprKind::Identifier(n) = &value.kind {
                    self.moved(n, value);
                }
                // Each binding is its own place: `let (tx, rx) = ..` must not
                // tie a use of `tx` to a task's capture of `rx`
                // (B-2026-10-25-28).
                for (n, at) in pattern.binding_name_spans() {
                    self.declare(n, at);
                }
                if let PatternKind::Binding(name) = &pattern.kind {
                    if Self::is_taskgroup_new(value) {
                        let g = self.groups.len();
                        self.groups.push(Group {
                            name: name.clone(),
                            decl: Decl {
                                offset: pattern.span.offset,
                            },
                            end: usize::MAX,
                            param: false,
                            holder: false,
                        });
                        self.open_groups.push((g, self.scopes.len()));
                    }
                }
            }
            StmtKind::LetUninit {
                name, name_span, ..
            } => self.declare(name.clone(), *name_span),
            StmtKind::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                self.expr(value);
                self.block(else_block);
                for (n, at) in pattern.binding_name_spans() {
                    self.declare(n, at);
                }
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => self.block(body),
            StmtKind::Assign { target, value } if self.holder_assign(target, value) => {}
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                self.expr(value);
                self.expr(target);
                if let Some(root) = place_root(target) {
                    self.write(root, path_of(target), target.span, "written");
                }
            }
            StmtKind::MultiAssign { targets, values } => {
                for e in values.iter().chain(targets) {
                    self.expr(e);
                }
            }
            StmtKind::Expr(e) => self.expr(e),
        }
    }

    /// `f = || ..`: a closure literal assigned to a binding declared
    /// earlier. The places it captures that are declared after `f` drop
    /// before it, so it takes them as a task of a group declared where `f`
    /// is would (§9.1). Walks the closure as a spawn into that holder.
    fn holder_assign(&mut self, target: &Expr, value: &Expr) -> bool {
        let (ExprKind::Identifier(name), ExprKind::Closure { params, body, .. }) =
            (&target.kind, &value.kind)
        else {
            return false;
        };
        let Some(decl) = self.lookup(name) else {
            return false;
        };
        if decl.offset == usize::MAX {
            return false;
        }
        let g = self.groups.len();
        self.groups.push(Group {
            name: name.clone(),
            decl,
            end: usize::MAX,
            param: decl.offset == 0,
            holder: true,
        });
        self.spawn(g, target.span, value.span, params, body);
        self.write(name, Vec::new(), target.span, "written");
        true
    }

    fn write(&mut self, name: &str, path: Vec<String>, span: Span, what: &'static str) {
        if let Some(decl) = self.lookup(name) {
            self.writes.push(Write {
                name: name.to_string(),
                decl,
                path,
                span,
                what,
            });
        }
    }

    /// `let x = name` moves `name` unless it is `Copy` or a handle.
    fn moved(&mut self, name: &str, e: &Expr) {
        let Some((ty, _)) = self.node_types.get(&e.id) else {
            return;
        };
        if self.tc.is_copy_type_during_check(ty) || self.tc.copy_is_only_an_rc_retain(ty) {
            return;
        }
        self.write(name, Vec::new(), e.span, "moved");
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                self.expr(object);
                let mut spawned = false;
                if method == "spawn" {
                    if let ExprKind::Identifier(g) = &object.kind {
                        let decl = self.lookup(g);
                        let mut group = self.open_groups.iter().map(|(i, _)| *i).find(|i| {
                            Some(self.groups[*i].decl) == decl && &self.groups[*i].name == g
                        });
                        if group.is_none() && decl == Some(Decl { offset: 0 }) {
                            group = self.parameter_group(g, object);
                        }
                        if let (Some(group), Some(arg)) = (group, args.first()) {
                            if let ExprKind::Closure { params, body, .. } = &arg.value.kind {
                                // The body's writes are the capture itself,
                                // not writes while the group borrows.
                                self.spawn(group, e.span, arg.value.span, params, body);
                                spawned = true;
                            }
                        }
                    }
                }
                for a in args.iter().skip(usize::from(spawned)) {
                    self.expr(&a.value);
                }
                if let Some(root) = place_root(object) {
                    if self.method_writes_receiver(e, method) {
                        self.write(root, path_of(object), object.span, "written");
                    }
                }
            }
            ExprKind::Call { callee, args } => {
                self.expr(callee);
                for a in args {
                    self.expr(&a.value);
                    if a.mut_marker {
                        if let Some(root) = place_root(&a.value) {
                            self.write(root, path_of(&a.value), a.value.span, "written");
                        }
                    }
                }
            }
            ExprKind::Closure { params, body, .. } => {
                self.push_scope(
                    params
                        .iter()
                        .flat_map(|p| p.pattern.binding_names())
                        .map(|n| (n, Decl { offset: usize::MAX }))
                        .collect(),
                );
                self.expr(body);
                self.pop_scope();
            }
            ExprKind::Block(b) => self.block(b),
            // A pattern's bindings are places of their own, declared where
            // the pattern is: a `for` binding or a match arm's drops before
            // a group declared ahead of the loop or the match, so a task
            // captures it by move (§9.5), as it does a `let` in the body.
            ExprKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.expr(iterable);
                self.loop_depth += 1;
                self.bound(pattern, |w| w.block(body));
                self.loop_depth -= 1;
            }
            ExprKind::WhileLet {
                pattern,
                value,
                body,
                ..
            } => {
                self.loop_depth += 1;
                self.expr(value);
                self.bound(pattern, |w| w.block(body));
                self.loop_depth -= 1;
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_branch,
            } => {
                self.expr(value);
                self.bound(pattern, |w| w.block(then_block));
                if let Some(e) = else_branch {
                    self.expr(e);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for arm in arms {
                    self.bound(&arm.pattern, |w| {
                        if let Some(g) = &arm.guard {
                            w.expr(g);
                        }
                        w.expr(&arm.body);
                    });
                }
            }
            ExprKind::Identifier(n) => {
                if let Some(decl) = self.lookup(n) {
                    self.uses.push(Write {
                        name: n.clone(),
                        decl,
                        path: Vec::new(),
                        span: e.span,
                        what: "used",
                    });
                }
            }
            ExprKind::While {
                condition, body, ..
            } => {
                self.expr(condition);
                self.loop_depth += 1;
                self.block(body);
                self.loop_depth -= 1;
            }
            _ => {
                let looping = matches!(
                    e.kind,
                    ExprKind::For { .. } | ExprKind::Loop { .. } | ExprKind::WhileLet { .. }
                );
                self.loop_depth += usize::from(looping);
                let mut kids: Vec<Child<'_>> = Vec::new();
                for_each_child_public(e, &mut |c| kids.push(c));
                for c in kids {
                    match c {
                        Child::Expr(x) => self.expr(x),
                        Child::Block(b) => self.block(b),
                    }
                }
                self.loop_depth -= usize::from(looping);
            }
        }
    }

    /// A group passed in as a parameter (`group: ref TaskGroup`) outlives
    /// the call, so every local of the function drops before it and a task
    /// spawned into it takes them by move (§9.5, B-2026-10-15-11). It is
    /// tracked as a group declared before them all, open to the end.
    fn parameter_group(&mut self, name: &str, object: &Expr) -> Option<usize> {
        let (ty, _) = self.node_types.get(&object.id)?;
        let is_group = |t: &Type| matches!(t, Type::Named { name, .. } if name == "TaskGroup" || name == "IsolatingGroup");
        let held = match ty {
            Type::Ref(inner) | Type::MutRef(inner) => is_group(inner),
            t => is_group(t),
        };
        if !held {
            return None;
        }
        let g = self.groups.len();
        self.groups.push(Group {
            name: name.to_string(),
            decl: Decl { offset: 0 },
            end: usize::MAX,
            param: true,
            holder: false,
        });
        self.open_groups.push((g, 1));
        Some(g)
    }

    fn method_writes_receiver(&self, call: &Expr, method: &str) -> bool {
        let key = self
            .tc
            .method_callee_types
            .get(&SpanKey::from_span(&call.span));
        match key.and_then(|k| self.self_modes.get(k)) {
            Some(SelfParam::MutRef) => true,
            Some(_) => false,
            None => {
                MUTATING_BUILTINS.contains(&method)
                    || crate::ast::is_mutating_collection_method(method)
            }
        }
    }

    /// Record what `g.spawn(|| body)` captures: each outer binding the body
    /// names, `mut` when the body writes it.
    fn spawn(
        &mut self,
        group: usize,
        span: Span,
        closure: Span,
        params: &[ClosureParam],
        body: &Expr,
    ) {
        let mut inner = Walk {
            tc: self.tc,
            node_types: self.node_types,
            self_modes: self.self_modes,
            scopes: {
                let mut sc = self.scopes.clone();
                sc.push(
                    params
                        .iter()
                        .flat_map(|p| p.pattern.binding_names())
                        .map(|n| (n, Decl { offset: usize::MAX }))
                        .collect(),
                );
                sc
            },
            scope_index: FxHashMap::default(),
            decl_spans: FxHashMap::default(),
            // The groups open here stay open for the whole task body, so a
            // task spawned from inside this one into the same group is
            // checked against them: the outer task's own locals drop before
            // the group and are moved in (§9.5, B-2026-11-27-46). Depth 0
            // keeps the body's blocks from closing them.
            open_groups: self.open_groups.iter().map(|&(g, _)| (g, 0)).collect(),
            groups: self.groups.clone(),
            captures: Vec::new(),
            writes: Vec::new(),
            uses: Vec::new(),
            errors: Vec::new(),
            moved: Vec::new(),
            loop_depth: 0,
        };
        inner.rebuild_index();
        inner.expr(body);
        inner.finish();
        self.errors.append(&mut inner.errors);
        self.moved.append(&mut inner.moved);
        let mut written: FxHashMap<String, Vec<Vec<String>>> = FxHashMap::default();
        for w in inner.writes.iter().filter(|w| w.decl.offset != usize::MAX) {
            written
                .entry(w.name.clone())
                .or_default()
                .push(w.path.clone());
        }
        let mut names: Vec<(String, Expr)> = Vec::new();
        free_identifiers(body, &mut names);
        let mut paths: FxHashMap<String, Vec<Vec<String>>> = FxHashMap::default();
        capture_paths(body, &mut paths);
        // A capture the body moves is captured by move (§9.1), not borrowed.
        let mut moved: FxHashSet<String> = FxHashSet::default();
        self.moved_in(body, true, &mut moved);
        let mut seen = FxHashSet::default();
        for (name, ident) in names {
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(decl) = self.lookup(&name) else {
                continue;
            };
            let copy = self
                .node_types
                .get(&ident.id)
                .is_some_and(|(ty, _)| self.tc.is_copy_type_during_check(ty));
            // A `Copy` place the body writes is captured by `mut ref` even
            // when the body also copies it out.
            if moved.contains(&name) && !(copy && written.contains_key(&name)) {
                continue;
            }
            self.captures.push(Capture {
                group,
                mutable: written.contains_key(&name),
                mut_paths: written.get(&name).cloned().unwrap_or_default(),
                paths: paths
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| vec![Vec::new()]),
                name,
                decl,
                spawn: span,
                in_loop: self.loop_depth > 0,
                closure,
                copy,
            });
        }
    }

    /// Names `e` moves by value: passed to an owned parameter of a known
    /// function, stored into a collection, bound by `let`, or (`tail`) left
    /// as the closure's result.
    fn moved_in(&self, e: &Expr, tail: bool, out: &mut FxHashSet<String>) {
        let ident = |x: &Expr| match &x.kind {
            ExprKind::Identifier(n) => Some(n.clone()),
            _ => None,
        };
        match &e.kind {
            ExprKind::Identifier(n) if tail => {
                out.insert(n.clone());
            }
            ExprKind::Call { callee, args } => {
                if let ExprKind::Identifier(f) = &callee.kind {
                    if let Some(sig) = self.tc.env.functions.get(f) {
                        // D5: only an `own` parameter takes its argument.
                        let own = self.tc.d5_own_params(f);
                        for (i, (a, p)) in args.iter().zip(&sig.params).enumerate() {
                            let borrowed = own.as_ref().is_some_and(|o| o.get(i) == Some(&false));
                            if !borrowed && !matches!(p, Type::Ref(_) | Type::MutRef(_)) {
                                if let Some(n) = ident(&a.value) {
                                    out.insert(n);
                                }
                            }
                        }
                    }
                }
            }
            ExprKind::MethodCall { method, args, .. }
                if matches!(
                    method.as_str(),
                    "push" | "push_back" | "push_front" | "insert"
                ) =>
            {
                for a in args {
                    if let Some(n) = ident(&a.value) {
                        out.insert(n);
                    }
                }
            }
            ExprKind::Block(b) => {
                for s in &b.stmts {
                    match &s.kind {
                        StmtKind::Let { value, .. } => {
                            if let Some(n) = ident(value) {
                                out.insert(n);
                            }
                            self.moved_in(value, false, out);
                        }
                        StmtKind::Expr(x) => self.moved_in(x, false, out),
                        _ => {}
                    }
                }
                if let Some(t) = &b.final_expr {
                    self.moved_in(t, tail, out);
                }
                return;
            }
            _ => {}
        }
        let mut kids: Vec<Child<'_>> = Vec::new();
        for_each_child_public(e, &mut |c| kids.push(c));
        for c in kids {
            match c {
                Child::Expr(x) => self.moved_in(x, false, out),
                Child::Block(b) => {
                    for s in &b.stmts {
                        match &s.kind {
                            StmtKind::Let { value, .. } | StmtKind::Expr(value) => {
                                self.moved_in(value, false, out)
                            }
                            _ => {}
                        }
                    }
                    if let Some(t) = &b.final_expr {
                        self.moved_in(t, false, out);
                    }
                }
            }
        }
    }

    fn finish(&mut self) {
        let mut seen: FxHashSet<(usize, usize)> = FxHashSet::default();
        for c in &self.captures {
            let g = &self.groups[c.group];
            // §9.1: a place that drops before the group is moved into the
            // task. A non-`Copy` place's next use is the ownership pass's
            // E0500; a `Copy` place (captured by `mut ref`, or it would not
            // be here) keeps the borrow, so no use of it may follow.
            if c.decl.offset > g.decl.offset && c.decl.offset != usize::MAX {
                // A read-only capture of a `Copy` place that drops first is
                // a copy that still counts as a `ref` borrow until the place
                // dies (§9.1): reads may follow, a write may not
                // (B-2026-11-01-32).
                if c.copy && !c.mutable {
                    if seen.insert((c.decl.offset, c.group)) {
                        if let Some(w) = self
                            .writes
                            .iter()
                            .find(|w| w.decl == c.decl && w.span.offset > c.spawn.offset)
                        {
                            let message = if g.holder {
                                format!(
                                    "`{}` is {} while the closure assigned to `{}` borrows it \
                                     (at line {}; the closure reads `{}`, and the borrow lasts \
                                     until `{}` drops, core-semantics.md §9.1)",
                                    w.name, w.what, g.name, c.spawn.line, w.name, c.name
                                )
                            } else {
                                format!(
                                    "`{}` is {} while a task of `{}` borrows it (spawned at \
                                     line {}; the task reads `{}`, and the borrow lasts until \
                                     `{}` drops, core-semantics.md §9.1, §9.5)",
                                    w.name, w.what, g.name, c.spawn.line, w.name, c.name
                                )
                            };
                            self.errors.push((w.span, message));
                        }
                    }
                    continue;
                }
                if !c.copy {
                    self.moved
                        .push((c.closure, c.name.clone(), g.name.clone(), g.param, g.holder));
                    continue;
                }
                if seen.insert((c.decl.offset, c.group)) {
                    if let Some(u) = self
                        .uses
                        .iter()
                        .find(|u| u.decl == c.decl && u.span.offset > c.spawn.offset)
                    {
                        let repair = if g.holder {
                            format!("Declare `{}` before `{}`", c.name, g.name)
                        } else if g.param {
                            format!(
                                "`{}` is a parameter, so every local drops before it; take \
                                 `{}` as a parameter too",
                                g.name, c.name
                            )
                        } else {
                            format!("Declare `{}` before `{}`", c.name, g.name)
                        };
                        let (holder, it) = if g.holder {
                            (
                                format!("the closure assigned to `{}`", g.name),
                                "the closure",
                            )
                        } else {
                            (format!("a task of `{}`", g.name), "the task")
                        };
                        self.errors.push((
                            u.span,
                            format!(
                                "`{}` is used after {holder} captured it by `mut ref` (at line \
                                 {}). It drops before `{}`, so {it} holds a copy whose writes \
                                 this use would not see. {repair} to let {it} borrow it \
                                 (core-semantics.md §9.1)",
                                c.name, c.spawn.line, g.name
                            ),
                        ));
                    }
                }
                continue;
            }
            // A closure held by a binding borrows a place that outlives it
            // as any closure does; liveness is the ref-write pass's.
            if g.holder {
                continue;
            }
            for w in &self.writes {
                if w.decl == c.decl && w.span.offset > c.spawn.offset && w.span.offset < g.end {
                    self.errors.push((
                        w.span,
                        format!(
                            "`{}` is {} while a task of `{}` borrows it (spawned at line {}; \
                             the borrow lasts until `{}` drops, core-semantics.md §9.5)",
                            w.name, w.what, g.name, c.spawn.line, g.name
                        ),
                    ));
                }
            }
        }
        // A `mut ref` capture is exclusive: no other task of the group may
        // capture the same place, and a spawn in a loop makes many tasks.
        for (i, c) in self.captures.iter().enumerate() {
            if !c.mutable || self.groups[c.group].holder {
                continue;
            }
            let other = self.captures.iter().enumerate().any(|(j, d)| {
                j != i
                    && d.group == c.group
                    && d.decl == c.decl
                    && c.mut_paths
                        .iter()
                        .any(|a| d.paths.iter().any(|b| overlap(a, b)))
            });
            if other || c.in_loop {
                self.errors.push((
                    c.spawn,
                    format!(
                        "a task of `{}` captures `{}` by `mut ref`, which no other task of the \
                         group may capture{} (core-semantics.md §9.5)",
                        self.groups[c.group].name,
                        c.name,
                        if c.in_loop && !other {
                            ": this spawn runs in a loop"
                        } else {
                            ""
                        }
                    ),
                ));
            }
        }
        self.errors.sort_by_key(|(s, _)| s.offset);
        self.errors
            .dedup_by(|a, b| a.0.offset == b.0.offset && a.1 == b.1);
    }
}

/// Whether two field paths under one binding overlap: one is a prefix of
/// the other (§5.6: distinct fields do not overlap).
fn overlap(a: &[String], b: &[String]) -> bool {
    a.iter().zip(b).all(|(x, y)| x == y)
}

/// A place expression's binding and field path, when it is one. An index
/// projection ends the path at the indexed collection, which any index
/// overlaps (§5.6); the index expressions are pushed to `rest`.
fn field_path<'e>(e: &'e Expr, rest: &mut Vec<&'e Expr>) -> Option<(String, Vec<String>, bool)> {
    match &e.kind {
        ExprKind::Identifier(n) => Some((n.clone(), Vec::new(), false)),
        ExprKind::FieldAccess { object, field } => {
            let (n, mut path, closed) = field_path(object, rest)?;
            if !closed {
                path.push(field.clone());
            }
            Some((n, path, closed))
        }
        ExprKind::TupleIndex { object, index } => {
            let (n, mut path, closed) = field_path(object, rest)?;
            if !closed {
                path.push(index.to_string());
            }
            Some((n, path, closed))
        }
        ExprKind::Index { object, index } => {
            rest.push(index);
            let (n, path, _) = field_path(object, rest)?;
            Some((n, path, true))
        }
        _ => None,
    }
}

/// Every place path the expression names, by binding.
fn capture_paths(e: &Expr, out: &mut FxHashMap<String, Vec<Vec<String>>>) {
    let mut rest = Vec::new();
    if let Some((n, path, _)) = field_path(e, &mut rest) {
        out.entry(n).or_default().push(path);
        for r in rest {
            capture_paths(r, out);
        }
        return;
    }
    let mut kids: Vec<Child<'_>> = Vec::new();
    for_each_child_public(e, &mut |c| kids.push(c));
    for c in kids {
        match c {
            Child::Expr(x) => capture_paths(x, out),
            Child::Block(b) => {
                for s in &b.stmts {
                    match &s.kind {
                        StmtKind::Let { value, .. } | StmtKind::Expr(value) => {
                            capture_paths(value, out)
                        }
                        StmtKind::Assign { target, value }
                        | StmtKind::CompoundAssign { target, value, .. } => {
                            capture_paths(target, out);
                            capture_paths(value, out);
                        }
                        _ => {}
                    }
                }
                if let Some(t) = &b.final_expr {
                    capture_paths(t, out);
                }
            }
        }
    }
}

/// The field path of a place expression under its binding, as
/// [`field_path`] gives it; empty when it is not a place.
fn path_of(e: &Expr) -> Vec<String> {
    let mut rest = Vec::new();
    field_path(e, &mut rest)
        .map(|(_, p, _)| p)
        .unwrap_or_default()
}

/// The binding a place expression is rooted at.
fn place_root(e: &Expr) -> Option<&str> {
    match &e.kind {
        ExprKind::Identifier(n) => Some(n),
        ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } => place_root(object),
        _ => None,
    }
}

/// Every identifier the expression names, with its node, in source order.
fn free_identifiers(e: &Expr, out: &mut Vec<(String, Expr)>) {
    if let ExprKind::Identifier(n) = &e.kind {
        out.push((n.clone(), e.clone()));
        return;
    }
    let mut kids: Vec<Child<'_>> = Vec::new();
    for_each_child_public(e, &mut |c| kids.push(c));
    for c in kids {
        match c {
            Child::Expr(x) => free_identifiers(x, out),
            Child::Block(b) => {
                for s in &b.stmts {
                    match &s.kind {
                        StmtKind::Let { value, .. } | StmtKind::Expr(value) => {
                            free_identifiers(value, out)
                        }
                        StmtKind::Assign { target, value }
                        | StmtKind::CompoundAssign { target, value, .. } => {
                            free_identifiers(target, out);
                            free_identifiers(value, out);
                        }
                        _ => {}
                    }
                }
                if let Some(t) = &b.final_expr {
                    free_identifiers(t, out);
                }
            }
        }
    }
}
