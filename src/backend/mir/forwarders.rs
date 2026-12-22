//! A narrow native AOT optimization: a private, untracked user body that
//! merely forwards an immutable reference and returns the callee's value
//! need not be emitted at every direct call site. Work from elaborated MIR,
//! after ownership and drop checks, not from names or source syntax.

use crate::mir::interp::Program;
use crate::mir::ty::TyKind;
use crate::mir::{Body, Const, ConstKind, Local, Operand, Place, TerminatorKind, TyInterner};
use std::collections::{HashMap, HashSet};

fn ordinary(program: &Program, body: &Body) -> bool {
    let name = &body.instance.name;
    if program.public.contains(name)
        || program.tracked.contains(name)
        || program.forwarder_barriers.contains(name)
        || program.is_transparent(name)
        || body.phase < crate::mir::MirPhase::DropsElaborated
        || body.suspends
        || !body.capture_names.is_empty()
    {
        return false;
    }
    // Like Cx::body_start: a generic body's own span is often a dummy.
    let first = body
        .blocks
        .iter()
        .flat_map(|b| {
            b.statements
                .iter()
                .map(|s| s.source_info.span)
                .chain(std::iter::once(b.terminator.source_info.span))
        })
        .filter(|span| span.line > 0)
        .min_by_key(|span| span.offset);
    program
        .user_source_len
        .is_some_and(|n| first.is_some_and(|span| span.offset < n))
}

fn next<'p>(
    program: &'p Program,
    tys: &TyInterner,
    body: &'p Body,
    user: &mut HashMap<&'p str, bool>,
) -> Option<&'p str> {
    if body.arg_count != 1
        || body.locals.len() != 2
        || !matches!(tys.kind(body.locals[1].ty), TyKind::Ref(_))
        || !body.drop_flags.is_empty()
        || !body.provided.is_empty()
        || !body.par_regions.is_empty()
        || !body.auto_par_candidates.is_empty()
    {
        return None;
    }
    let [entry, ret, unused] = body.blocks.as_slice() else {
        return None;
    };
    if !entry.statements.is_empty()
        || !ret.statements.is_empty()
        || !unused.statements.is_empty()
        || !matches!(ret.terminator.kind, TerminatorKind::Return)
        || !matches!(unused.terminator.kind, TerminatorKind::Unreachable)
    {
        return None;
    }
    let TerminatorKind::Call {
        func:
            Operand::Const(Const {
                kind: ConstKind::FnDef(target),
                ..
            }),
        args,
        destination,
        target: Some(return_block),
        unwind: crate::mir::UnwindAction::Abort,
    } = &entry.terminator.kind
    else {
        return None;
    };
    if return_block.index() != 1
        || destination != &Place::local(Local::RETURN_PLACE)
        || args.as_slice() != [Operand::Copy(Place::local(Local(1)))]
    {
        return None;
    }

    let callee = program.bodies.get(&target.name)?;
    if callee.arg_count != 1
        || callee.locals.get(1)?.ty != body.locals[1].ty
        || callee.return_ty() != body.return_ty()
    {
        return None;
    }
    // Source-location scans occur only for shape-compatible endpoints,
    // and at most once per body even when many wrappers call one leaf.
    let source = *user
        .entry(body.instance.name.as_str())
        .or_insert_with(|| ordinary(program, body));
    let target = *user
        .entry(callee.instance.name.as_str())
        .or_insert_with(|| ordinary(program, callee));
    (source && target).then_some(callee.instance.name.as_str())
}

/// Memoize terminal targets once, abandoning cycles and any chain into a
/// cycle. Callers retain the original body for address-taking and vtables.
pub(super) fn collect<'p>(
    program: &'p Program,
    tys: &TyInterner,
    depth: usize,
) -> HashMap<&'p str, &'p str> {
    if program.bodies.len() <= depth
        || !program.resources.is_empty()
        || program.suspending.as_ref().is_some_and(|s| !s.is_empty())
        || program.bodies.values().any(|b| b.suspends)
    {
        return HashMap::new();
    }
    let mut user = HashMap::new();
    let edges: HashMap<_, _> = program
        .bodies
        .values()
        .filter_map(|b| Some((b.instance.name.as_str(), next(program, tys, b, &mut user)?)))
        .collect();
    let mut resolved = HashMap::new();
    for &start in edges.keys() {
        if resolved.contains_key(start) {
            continue;
        }
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut current = start;
        let terminal = loop {
            if let Some(&out) = resolved.get(current) {
                break out;
            }
            let Some(&next) = edges.get(current) else {
                break Some((current, 0usize));
            };
            if !seen.insert(current) {
                break None;
            }
            path.push(current);
            current = next;
        };
        let mut terminal = terminal;
        for node in path.into_iter().rev() {
            terminal = terminal.map(|(target, n)| (target, n.saturating_add(1)));
            resolved.insert(node, terminal);
        }
    }
    // A short wrapper is cheap for LLVM to inline normally. Bypass a
    // deep chain only; if it is also reached by a shorter independent call,
    // that call and any taken function address still keep their own body.
    resolved
        .into_iter()
        .filter_map(|(key, result)| {
            let (target, n) = result?;
            (n >= depth).then_some((key, target))
        })
        .collect()
}
