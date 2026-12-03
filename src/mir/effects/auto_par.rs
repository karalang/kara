//! Auto-par verdicts (M4 item 13): whether a loop or a run of statements
//! the builder recorded as a candidate ([`Body::auto_par_candidates`]) may
//! run in parallel, for the builder to lower as a `par for` or a statement
//! `par {}` (item 14).
//!
//! A candidate has the shape of a [`ParRegion`], so it gets the check a
//! written `par` gets (core §11.2): no two branches, or two iterations of
//! a loop, with effects or uses of one place that must keep their order.
//! Then the D6 rule: every effect must be known, so a branch with an
//! unknown callee (a call through a value, an `extern` fn, a native the
//! table lacks) is never moved; drops are charged where they happen, as
//! everywhere in this pass. Four more rules are the candidate's own:
//!
//! - **A loop may carry reductions.** An accumulator a loop writes as
//!   `acc = acc op e`, with `op` one of `+`, `*`, `&`, `|`, `^` and `acc`
//!   used nowhere else in the body (or a chain of one such `op` with `acc`
//!   a leaf of it, `acc = a op acc op b`, which regroups as exactly as
//!   one does), conflicts between iterations only
//!   through that statement. The verdict names it, and the builder makes
//!   each task fold its run of iterations from `op`'s identity and folds
//!   the results in iteration order. That regrouping is exact for `&`,
//!   `|`, `^` and wrapping `+` and `*`, but not for an operation checked
//!   for overflow: a run's partial result can overflow where the in-order
//!   one never does (B-2026-10-24-20). A checked `*` is therefore never a
//!   reduction (an earlier 0 keeps the in-order product at 0 while a later
//!   run's overflows, unsigned or not); a checked `+` is, and the builder
//!   makes a signed one's join exact by checking each run's smallest and
//!   largest prefix against the type's range in order (an `i128` sum, with
//!   no wider type to keep the prefixes in, it keeps in order). An
//!   unsigned sum's prefixes only grow, so a run overflows only where the
//!   in-order sum does. An accumulator may be written at several sites
//!   (`acc = acc + a` in one arm, `acc += b` in another), all of one `op`
//!   and each its only other use; the verdict names every site. The join
//!   then knows a run would overflow but not at which site, so it runs
//!   that run again in order, where the overflow names its site; a body
//!   that can panic does nothing others see, so the second run is not
//!   observable.
//! - **A loop may collect.** A `Vec` local whose only use in the body is
//!   one `v.push(e)` (under an `if` too) is a push reduction: each task
//!   pushes onto a `Vec` of its own, and the join appends them in
//!   iteration order, so `v` ends as the sequential loop leaves it, with
//!   no `#[par_order_free]` needed.
//! - **A statement reads what an earlier one binds.** A `let` in one
//!   statement is visible to the next, where a written `par {}` refuses it
//!   at resolution; here the binding is a local the first statement has to
//!   itself, so the place check does not see the write, and the verdict
//!   checks the dependence directly.
//! - **Nothing may run that a stop would have prevented.** A loop body
//!   that can leave early (a `break`, a `return`, a `?`) stays in order.
//!   A loop body that can panic stays in order when it does something
//!   others see (writes, sends, receives), since in order the iterations
//!   after the panic never do it. A statement that can panic keeps its
//!   order against one that does something others see, and one that can
//!   return early against one that also writes what the caller sees
//!   (through a reference, or a parameter).
//! - **A candidate must pay for its tasks** (the review thread's ruling
//!   for item 13, with katas 165, 222 and 2 as pins: none may run slower
//!   with auto-par on). The measure is static, in two halves. How often:
//!   nothing runs as tasks in a function that is recursive or reached
//!   from a loop, since its tasks would be spawned again and again
//!   (legacy ran kata 165 318x slower and kata 222 152x, and kata 52's
//!   recursive search 160x), and no statement group inside a loop of its
//!   own function. How much, by how deep a body's work nests (its weight:
//!   0 straight-line, 1 a loop of straight-line iterations, 2 a loop with
//!   a loop or a looping call in it, or recursion, or a loop of at least a
//!   million known trips, by literal or `const` bounds of its own or by
//!   the count a call gives a callee's loop bounded by a parameter;
//!   B-2026-11-17-72): a loop runs as tasks
//!   only when its body has weight 1 or more, and a group only when at
//!   least two of its statements have weight 2. A loop of straight-line
//!   iterations (a fill, a copy) is too little work for its tasks, and
//!   the first spawn has a lasting price: one idle thread alone made kata
//!   2's sequential list loop 1.36x slower (glibc's allocator works
//!   atomically once a second thread exists, inferred), so building its
//!   two 100-element inputs as tasks cost more than it saved. A loop
//!   inside another one is refused too when it makes a literal count of
//!   trips no greater than the builder's tasks: thumb_render spawned its
//!   three colour channels as tasks for every pixel, 76x slower on four
//!   workers. `KARAC_AUTO_PAR_SIZE=0` turns the second half down to the
//!   gate it replaced: a loop needs no work, a group two statements that
//!   loop at all.
//!   Otherwise the builder sizes a loop's tasks.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::token::Span;

/// What a candidate is, and for a run of statements which of them run
/// together.
#[derive(Debug, Clone, PartialEq)]
pub enum VerdictKind {
    /// A sequential `for`: its iterations may run as tasks.
    Loop,
    /// A run of statements. Each group is a run of consecutive statements
    /// (indices into the candidate's branches) that lowers as one
    /// statement `par {}`; the statements in no group stay in order.
    /// Empty when the verdict is a refusal. `tasks` has, for each group,
    /// the statements that start one of its tasks ([`task_starts`]).
    Statements {
        groups: Vec<Vec<usize>>,
        tasks: Vec<Vec<usize>>,
    },
}

/// The most tasks a statement group runs as. Each task is a coroutine
/// state of its function and a closure body of its own, so a group of
/// every statement as a task made `mini_inflect`'s `new_tab` 25 tasks
/// and 51,722 instructions of resume function, its build's long pole
/// (B-2026-10-28-10); a few tasks keep the work apart on a small pool.
pub(crate) const STMT_TASKS: usize = 4;

/// The longest body, in MIR statements and terminators, that a statement
/// group may make a coroutine (B-2026-10-28-10). The group's join
/// suspends, so the whole body becomes one state machine whose frame holds
/// every local, and optimizing that costs with the body, not the group:
/// `mini_inflect`'s `new_tab` (28,271) was its build's long pole, 10.9 s
/// against 6.1 s with its groups in order. The limit sits above every body
/// whose group wins at run time in the corpus: measured 2026-10-31 over
/// the 4,189 programs with a long function, the frozen speed set and the
/// apps, the next largest are `blood_bank`'s `run` (20,852, no win) and
/// `grain_intake`'s (15,060, 5% faster as tasks), and at 8,000 four
/// pipeline apps lost 5 to 9%. A loop's tasks are not held to it.
/// `KARAC_AUTO_PAR_BODY_MAX=<n>` sets it, `0` for no limit.
const STMT_BODY_MAX: usize = 25_000;

fn stmt_body_max() -> Option<usize> {
    match std::env::var("KARAC_AUTO_PAR_BODY_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(0) => None,
        Some(n) => Some(n),
        None => Some(STMT_BODY_MAX),
    }
}

/// A body's size as [`STMT_BODY_MAX`] counts it.
fn body_size(body: &Body) -> usize {
    body.blocks.iter().map(|b| b.statements.len() + 1).sum()
}

/// Where the tasks of group `g` start: the statements, of `g`, that begin
/// each run of consecutive statements one task runs in order. `heavy`
/// says which statements of `g` passed the cost gate's weight; they are
/// shared out between at most `cap` tasks as evenly as their order lets,
/// and the light ones ride in the task before them (the first ones in
/// the first task).
pub(crate) fn task_starts(g: &[usize], heavy: &[bool], cap: usize) -> Vec<usize> {
    let n = heavy.iter().filter(|&&h| h).count();
    if n == 0 || heavy.len() != g.len() {
        return g.to_vec();
    }
    let k = n.min(cap.max(1));
    let quota = |t: usize| n / k + usize::from(t < n % k);
    let mut starts = vec![g[0]];
    let (mut task, mut held) = (0, 0);
    for (i, &h) in heavy.iter().enumerate() {
        if !h {
            continue;
        }
        if held == quota(task) {
            task += 1;
            held = 0;
            starts.push(g[i]);
        }
        held += 1;
    }
    starts
}

/// `local = local op e` in a loop body, or `local.push(e)` on a `Vec`
/// local: the iterations may run apart and fold their `e` into `local` in
/// iteration order. A local written at several sites (`acc = acc + a` in
/// one arm, `acc = acc + b` in another) has a reduction for each, all of
/// one operator.
#[derive(Debug, Clone, PartialEq)]
pub struct Reduction {
    pub local: Local,
    pub op: ReduceOp,
    /// The statement that writes `local` (for a push, the call's block and
    /// the index past its statements): its block and index, and its source
    /// span.
    pub at: (BasicBlock, usize),
    pub span: Span,
}

/// How a reduction folds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReduceOp {
    /// `acc = acc op e`.
    Op(BinOp),
    /// `acc.push(e)`: each run's elements, appended in iteration order.
    Push,
}

/// Why a candidate stays sequential.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// A branch has an unknown effect (D6); the reason names it.
    Unknown(String),
    /// A branch uses a value that may not enter a task (core §11.3): the
    /// reason names it and what it reaches.
    Crossing(String),
    /// Two branches, or two iterations, must keep their order.
    Conflict(Box<ParConflict>),
    /// Statement `second` uses `local`, which statement `first` binds.
    Dependence {
        first: usize,
        second: usize,
        local: String,
    },
    /// Branch `stops` may panic or return, and branch `visible` does
    /// something others can see (`effect`): in order, a stop before it
    /// would keep it from happening at all. Both are 0 for a loop (two
    /// iterations).
    Stops {
        stops: usize,
        visible: usize,
        effect: String,
    },
    /// A loop body that can leave the loop early (a `break`, a `return`,
    /// a `?`): the iterations after it must not run.
    Exit,
    /// Safe, but not worth a spawn; the reason says which rule.
    Cost(String),
}

impl Refusal {
    /// The refusal as a sentence, for `karac query concurrency`.
    pub fn text(&self) -> String {
        match self {
            Refusal::Unknown(why) => format!("an effect the analysis cannot see: {why}"),
            Refusal::Crossing(why) | Refusal::Cost(why) => why.clone(),
            Refusal::Conflict(c) => {
                format!("`{}` and `{}` must keep their order", c.first.1, c.second.1)
            }
            Refusal::Dependence {
                first,
                second,
                local,
            } => format!(
                "statement {} uses `{local}`, which statement {} binds",
                second + 1,
                first + 1
            ),
            Refusal::Stops {
                stops,
                visible,
                effect,
            } => format!(
                "statement {} may stop before statement {} does `{effect}`",
                stops + 1,
                visible + 1
            ),
            Refusal::Exit => "the body can leave the loop early".to_string(),
        }
    }
}

/// The verdict on one candidate, keyed by its instance and span.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoParVerdict {
    pub instance: String,
    pub span: Span,
    pub kind: VerdictKind,
    /// The reductions a loop carries (none for a run of statements), or
    /// why the candidate stays sequential.
    pub verdict: Result<Vec<Reduction>, Refusal>,
}

/// What the cost gate knows about the program's bodies.
pub(super) struct Cost {
    /// The natural loops of each body, one per header.
    loops: BTreeMap<String, Vec<NatLoop>>,
    /// The bodies each block of a body can run.
    calls: BTreeMap<String, Vec<Vec<String>>>,
    /// How deep each body's work nests, up to 2: 0 for straight-line code,
    /// 1 for a loop whose iterations are straight-line (a fill, a copy, a
    /// scan), 2 for a loop with a loop in it, or a call to a body that
    /// loops, and for recursion.
    weight: BTreeMap<String, u8>,
    /// Bodies that can run many times: recursive, called from a loop, or
    /// called from a body that is.
    hot: BTreeSet<String>,
    /// Whether the size half of the gate is on (see [`size_gate`]).
    size: bool,
    /// The headers of each body's loops that make at least [`BIG_TRIPS`]
    /// trips by literal or `const` bounds: weight 2 however plain their
    /// iterations (B-2026-11-17-72).
    big_loops: BTreeMap<String, BTreeSet<BasicBlock>>,
    /// The blocks of each body whose call gives a callee's loop, bounded by
    /// one of its parameters, a known count of at least [`BIG_TRIPS`]
    /// trips (`record(WORK)` with `while i < value`): weight 2.
    big_calls: BTreeMap<String, BTreeSet<BasicBlock>>,
}

/// Whether the size half of the cost gate is on. `KARAC_AUTO_PAR_SIZE=0`
/// turns it down to the gate it replaced (a loop needs no work of its own,
/// and a group two statements that loop at all), which tests of the
/// builder's parallel forms use on small loops.
pub(super) fn size_gate() -> bool {
    std::env::var("KARAC_AUTO_PAR_SIZE").map_or(true, |v| v != "0")
}

/// The builder's most tasks for one loop (`AUTO_PAR_TASKS` in `lower.rs`):
/// a loop inside a loop with no more trips than this is refused.
const FEW_TRIPS: u128 = 16;

/// The trips of the loop headed by `header` when its bounds are literals:
/// the header tests `i < bound` (or `i <= bound`), `bound` a literal or a
/// local written once with one, and `i` written once with a literal (and
/// otherwise only stepped).
fn constant_trips(body: &Body, header: BasicBlock) -> Option<u128> {
    loop_trips(body, header, None)
}

/// At most how many trips all the iterations of a loop that makes few in
/// all take together: a top-level loop whose iterations each run inner
/// loops of known trips (`for i in 0..200 { for j in 0..=i { .. } }`)
/// below this does too little work for its tasks to pay (kata 120's
/// one-off 200-row triangle, about 20,000 pushes, B-2026-11-01-23). A
/// task's spawn and join cost little, but the loop's results then come
/// back through the join, where the code after it no longer knows what
/// it built (a `Vec`'s length, so its bounds checks stay).
const SMALL_WORK: u128 = 100_000;

/// At least how many trips a loop of plain iterations makes, by literal or
/// `const` bounds, to weigh as much as a loop with a loop in it: ten times
/// [`SMALL_WORK`], milliseconds of work against a task's microseconds of
/// spawn and join. parallax_lite's three provider writes each run a
/// 50,000,000-trip loop behind a `const WORK` and stayed in order, though a
/// written `par` of them ran 2.7x faster (B-2026-11-17-72).
const BIG_TRIPS: u128 = 1_000_000;

/// The literal an operand holds: a literal, or a local whose only write is
/// one (no call writes it). A negative literal is not a count.
fn known_count(body: &Body, o: &Operand) -> Option<u128> {
    let v = match o {
        Operand::Const(Const {
            kind: ConstKind::Scalar(v),
            ..
        }) => *v,
        Operand::Copy(p) if p.projection.is_empty() => {
            let mut lit = None;
            for bb in &body.blocks {
                for st in &bb.statements {
                    if let StatementKind::Assign(q, rv) = &st.kind {
                        if q.local == p.local {
                            match (rv, lit) {
                                (
                                    Rvalue::Use(Operand::Const(Const {
                                        kind: ConstKind::Scalar(v),
                                        ..
                                    })),
                                    None,
                                ) => lit = Some(*v),
                                _ => return None,
                            }
                        }
                    }
                }
                if let TerminatorKind::Call { destination, .. } = &bb.terminator.kind {
                    if destination.local == p.local {
                        return None;
                    }
                }
            }
            lit?
        }
        _ => return None,
    };
    (v < 1 << 62).then_some(v)
}

/// A loop of `body` bounded by one of its parameters, not nested in or
/// holding another loop: the parameter's index among the arguments, the
/// counter's literal start, and whether the test is `<=`. The parameter
/// must not be written in the body.
fn param_bounded_loop(body: &Body, l: &NatLoop) -> Option<(usize, u128, bool)> {
    let (op, i, bound) = header_test(body, l.header)?;
    let Operand::Copy(b) = bound else {
        return None;
    };
    let arg = b.local.index();
    if !b.projection.is_empty() || arg == 0 || arg > body.arg_count {
        return None;
    }
    let written = body.blocks.iter().any(|bb| {
        bb.statements
            .iter()
            .any(|st| matches!(&st.kind, StatementKind::Assign(q, _) if q.local == b.local))
            || matches!(&bb.terminator.kind, TerminatorKind::Call { destination, .. } if destination.local == b.local)
    });
    if written {
        return None;
    }
    // The counter's start: the literal before the loop (`let mut i = 0`),
    // as `loop_trips` takes it.
    let Operand::Copy(c) = i else {
        return None;
    };
    let starts: Vec<u128> = body
        .blocks
        .iter()
        .flat_map(|bb| &bb.statements)
        .filter_map(|st| match &st.kind {
            StatementKind::Assign(
                q,
                Rvalue::Use(Operand::Const(Const {
                    kind: ConstKind::Scalar(v),
                    ..
                })),
            ) if q.local == c.local && c.projection.is_empty() => Some(*v),
            _ => None,
        })
        .collect();
    let start = *starts.first()?;
    if starts.iter().any(|&v| v != start) {
        return None;
    }
    Some((arg - 1, start, op == BinOp::Le))
}

/// [`constant_trips`], or, with `outer` the header of a loop that holds
/// this one and makes constant trips, also for a bound that is `outer`'s
/// counter: at most as many trips as that counter's last value allows.
fn loop_trips(body: &Body, header: BasicBlock, outer: Option<BasicBlock>) -> Option<u128> {
    let (op, i, bound) = header_test(body, header)?;
    // The literals `l` is written with, and how many other writes it has
    // (`None` when a call writes it).
    let writes = |l: Local| -> Option<(Vec<u128>, usize)> {
        let (mut lits, mut others) = (Vec::new(), 0);
        for bb in &body.blocks {
            for s in &bb.statements {
                match &s.kind {
                    StatementKind::Assign(p, rv) if p.local == l => match rv {
                        Rvalue::Use(Operand::Const(Const {
                            kind: ConstKind::Scalar(v),
                            ..
                        })) => lits.push(*v),
                        _ => others += 1,
                    },
                    _ => {}
                }
            }
            if let TerminatorKind::Call { destination, .. } = &bb.terminator.kind {
                if destination.local == l {
                    return None;
                }
            }
        }
        Some((lits, others))
    };
    // A literal, or a local written once with one (`stepped`: and maybe
    // also otherwise, as a counter is). A counter may be reset with the
    // same literal for each loop it runs (`i = 0;` before a second `while
    // i < rows`, kata 73): this only sizes a loop for the cost gate, so
    // that literal is taken as its start.
    let value = |o: &Operand, stepped: bool| -> Option<u128> {
        match o {
            Operand::Const(Const {
                kind: ConstKind::Scalar(v),
                ..
            }) => Some(*v),
            Operand::Copy(p) if p.projection.is_empty() => match writes(p.local)? {
                (lits, others) if lits.len() == 1 && (stepped || others == 0) => Some(lits[0]),
                (lits, _) if stepped && !lits.is_empty() && lits.iter().all(|&v| v == lits[0]) => {
                    Some(lits[0])
                }
                _ => None,
            },
            _ => None,
        }
    };
    let start = value(i, true)?;
    let end = match value(bound, false) {
        Some(end) => end,
        None => {
            // `j < i` (or `j <= i`) with `i` the counter of `outer`, which
            // makes literal trips from a literal start: at most its last
            // value.
            let Operand::Copy(b) = bound else {
                return None;
            };
            let (_, oi, _) = header_test(body, outer?)?;
            let Operand::Copy(oc) = oi else {
                return None;
            };
            if !b.projection.is_empty() || !oc.projection.is_empty() {
                return None;
            }
            // The bound may be a copy of a copy of the counter (a `for`
            // binding, then the range's end): follow locals written once
            // with a plain copy.
            let mut l = b.local;
            for _ in 0..4 {
                if l == oc.local {
                    break;
                }
                l = copied_from(body, l)?;
            }
            if l != oc.local {
                return None;
            }
            loop_trips(body, outer?, None)?
                .checked_add(value(oi, true)?)?
                .checked_sub(1)?
        }
    };
    let trips = end.checked_sub(start)?;
    // A negative literal reads as a huge one: `<=` it overflows.
    if op == BinOp::Le {
        trips.checked_add(1)
    } else {
        Some(trips)
    }
}

/// The local `l` is a copy of, when its only write is `l = copy m`.
fn copied_from(body: &Body, l: Local) -> Option<Local> {
    let mut from = None;
    for bb in &body.blocks {
        for s in &bb.statements {
            if let StatementKind::Assign(p, rv) = &s.kind {
                if p.local == l {
                    match (rv, from) {
                        (Rvalue::Use(Operand::Copy(m)), None) if m.projection.is_empty() => {
                            from = Some(m.local)
                        }
                        _ => return None,
                    }
                }
            }
        }
        if let TerminatorKind::Call { destination, .. } = &bb.terminator.kind {
            if destination.local == l {
                return None;
            }
        }
    }
    from
}

/// The test the loop header `header` ends with: `i < bound` or
/// `i <= bound`, as `(op, i, bound)`.
fn header_test(body: &Body, header: BasicBlock) -> Option<(BinOp, &Operand, &Operand)> {
    let data = &body.blocks[header.index()];
    let TerminatorKind::SwitchInt {
        discr: Operand::Copy(d),
        ..
    } = &data.terminator.kind
    else {
        return None;
    };
    data.statements.iter().rev().find_map(|s| match &s.kind {
        StatementKind::Assign(p, Rvalue::BinaryOp(op @ (BinOp::Lt | BinOp::Le), i, b))
            if p == d =>
        {
            Some((*op, i, b))
        }
        _ => None,
    })
}

/// A natural loop: its header and every block on a cycle back to it.
struct NatLoop {
    header: BasicBlock,
    blocks: BTreeSet<BasicBlock>,
}

impl Cost {
    pub(super) fn of(a: &Analysis, size: bool) -> Cost {
        use crate::mir::counters::{dominators, natural_loops, predecessors};
        let names: Vec<&String> = a.program.bodies.keys().collect();
        let index: BTreeMap<&str, usize> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), i))
            .collect();
        let mut loops = BTreeMap::new();
        let mut calls = BTreeMap::new();
        for n in &names {
            let body = &a.program.bodies[*n];
            let preds = predecessors(body);
            let idom = dominators(body, &preds);
            let nat: Vec<NatLoop> = natural_loops(body, &preds, &idom)
                .into_iter()
                .map(|l| NatLoop {
                    header: BasicBlock(l.header as u32),
                    blocks: (0..l.blocks.len())
                        .filter(|&b| l.blocks[b])
                        .map(|b| BasicBlock(b as u32))
                        .collect(),
                })
                .collect();
            loops.insert((*n).clone(), nat);
            let per: Vec<Vec<String>> = body
                .blocks
                .iter()
                .map(|bb| a.block_callees(body, bb))
                .collect();
            calls.insert((*n).clone(), per);
        }
        let edges: Vec<Vec<usize>> = names
            .iter()
            .map(|n| {
                let mut out: Vec<usize> = calls[*n]
                    .iter()
                    .flatten()
                    .filter_map(|c| index.get(c.as_str()).copied())
                    .collect();
                out.sort_unstable();
                out.dedup();
                out
            })
            .collect();
        // Loops of many known trips, and calls that give a parameter-bounded
        // loop many (B-2026-11-17-72). Neither depends on weight.
        let mut big_loops: BTreeMap<String, BTreeSet<BasicBlock>> = BTreeMap::new();
        let mut param_loops: BTreeMap<&str, Vec<(usize, u128, bool)>> = BTreeMap::new();
        for n in &names {
            let body = &a.program.bodies[*n];
            let ls: &Vec<NatLoop> = &loops[*n];
            let mut big = BTreeSet::new();
            for l in ls {
                // A count of 2^62 or more is a negative literal's bits.
                if constant_trips(body, l.header).is_some_and(|t| (BIG_TRIPS..1 << 62).contains(&t))
                {
                    big.insert(l.header);
                }
                let alone = !ls.iter().any(|m| {
                    m.header != l.header
                        && (l.blocks.contains(&m.header) || m.blocks.contains(&l.header))
                });
                if alone {
                    if let Some(pl) = param_bounded_loop(body, l) {
                        param_loops.entry(n.as_str()).or_default().push(pl);
                    }
                }
            }
            big_loops.insert((*n).clone(), big);
        }
        let mut big_calls: BTreeMap<String, BTreeSet<BasicBlock>> = BTreeMap::new();
        for n in &names {
            let body = &a.program.bodies[*n];
            let mut big = BTreeSet::new();
            for (b, bb) in body.blocks.iter().enumerate() {
                let TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(inst),
                            ..
                        }),
                    args,
                    ..
                } = &bb.terminator.kind
                else {
                    continue;
                };
                let heavy = param_loops.get(inst.name.as_str()).is_some_and(|pls| {
                    pls.iter().any(|&(arg, start, le)| {
                        args.get(arg)
                            .and_then(|o| known_count(body, o))
                            .and_then(|end| end.checked_sub(start))
                            .is_some_and(|t| t + u128::from(le) >= BIG_TRIPS)
                    })
                });
                if heavy {
                    big.insert(BasicBlock(b as u32));
                }
            }
            big_calls.insert((*n).clone(), big);
        }
        let mut cost = Cost {
            loops,
            calls,
            weight: BTreeMap::new(),
            hot: BTreeSet::new(),
            size,
            big_loops,
            big_calls,
        };
        // Callee components come first, so a caller sees its callees' weight.
        for scc in tarjan(&edges) {
            let recursive = scc.len() > 1 || edges[scc[0]].contains(&scc[0]);
            for &i in &scc {
                let n = names[i];
                let w = if recursive {
                    2
                } else {
                    let all: BTreeSet<BasicBlock> = (0..cost.calls[n].len())
                        .map(|b| BasicBlock(b as u32))
                        .collect();
                    cost.weight_of(n, &all)
                };
                cost.weight.insert(n.clone(), w);
            }
            if recursive {
                cost.hot.extend(scc.iter().map(|&i| names[i].clone()));
            }
        }
        for n in &names {
            let looping: BTreeSet<BasicBlock> = cost.loops[*n]
                .iter()
                .flat_map(|l| l.blocks.iter().copied())
                .collect();
            let mut reached = Vec::new();
            for (b, cs) in cost.calls[*n].iter().enumerate() {
                if looping.contains(&BasicBlock(b as u32)) {
                    reached.extend(
                        cs.iter()
                            .filter(|c| index.contains_key(c.as_str()))
                            .cloned(),
                    );
                }
            }
            cost.hot.extend(reached);
        }
        let mut work: Vec<String> = cost.hot.iter().cloned().collect();
        while let Some(n) = work.pop() {
            for &j in &edges[index[n.as_str()]] {
                if cost.hot.insert(names[j].clone()) {
                    work.push(names[j].clone());
                }
            }
        }
        cost
    }

    /// How deep the work of blocks `set` of body `name` nests, up to 2:
    /// a loop headed in `set` counts 1, and 2 when another loop or a call
    /// to a body of weight 1 or more lies in it, or when it makes at least
    /// [`BIG_TRIPS`] known trips; a call counts its body's weight, and 2
    /// when it gives a loop of the callee's that many.
    fn weight_of(&self, name: &str, set: &BTreeSet<BasicBlock>) -> u8 {
        let loops: Vec<&NatLoop> = self.loops[name]
            .iter()
            .filter(|l| set.contains(&l.header))
            .collect();
        let mut w = 0;
        for l in &loops {
            let nested = loops
                .iter()
                .any(|m| m.header != l.header && l.blocks.contains(&m.header));
            let big = self
                .big_loops
                .get(name)
                .is_some_and(|b| b.contains(&l.header));
            w = w.max(if nested || big { 2 } else { 1 });
        }
        if self
            .big_calls
            .get(name)
            .is_some_and(|b| b.iter().any(|b| set.contains(b)))
        {
            return 2;
        }
        for &b in set {
            let in_loop = loops.iter().any(|l| l.blocks.contains(&b));
            for c in self.calls[name].get(b.index()).into_iter().flatten() {
                let cw = self.weight.get(c).copied().unwrap_or(0);
                w = w.max((cw + u8::from(in_loop && cw > 0)).min(2));
            }
        }
        w
    }

    /// Why loop candidate `blocks` of `name` (entry first) does not pay
    /// for its tasks: a body that neither loops nor calls a body that does
    /// is too little work for a task, and a loop inside another one with
    /// no more trips than the builder makes tasks spawns a handful of tiny
    /// ones on every trip of the loop around it.
    fn loop_refusal(&self, name: &str, body: &Body, blocks: &[BasicBlock]) -> Option<String> {
        if self.hot.contains(name) {
            return Some(format!("{name} is recursive or reached from a loop"));
        }
        if !self.size {
            return None;
        }
        let set: BTreeSet<BasicBlock> = blocks.iter().copied().collect();
        if self.weight_of(name, &set) == 0 {
            return Some("its body neither loops nor calls a body that does".to_string());
        }
        let loops = &self.loops[name];
        // The candidate's own loop: the innermost headed outside its body
        // that holds its entry.
        let own = blocks.first().and_then(|e| {
            loops
                .iter()
                .filter(|l| !set.contains(&l.header) && l.blocks.contains(e))
                .min_by_key(|l| l.blocks.len())
        })?;
        let nested = loops
            .iter()
            .any(|m| m.header != own.header && m.blocks.contains(&own.header));
        let trips = constant_trips(body, own.header)?;
        if nested && trips <= FEW_TRIPS {
            return Some(format!("it is inside a loop and makes {trips} trips"));
        }
        // A loop whose iterations only run inner loops of known trips (no
        // call that loops): all its work, in trips. Inside another loop
        // that is the work of each time it runs, so each spawn and join
        // pays for that much: kata 73's 20-row build of a 20x20 matrix
        // (400 pushes) ran as tasks 100,000 times, 10 s on four workers
        // against 0.48 s in order (B-2026-11-05-10).
        if self.weight_of(name, &set) != 1
            || set.iter().any(|&b| {
                self.calls[name]
                    .get(b.index())
                    .into_iter()
                    .flatten()
                    .any(|c| self.weight.get(c).copied().unwrap_or(0) > 0)
            })
        {
            return None;
        }
        let mut inner = 0u128;
        for l in loops.iter().filter(|l| set.contains(&l.header)) {
            inner = inner.checked_add(loop_trips(body, l.header, Some(own.header))?)?;
        }
        let work = trips.checked_mul(inner.max(1))?;
        (work < SMALL_WORK).then(|| {
            let each = if nested {
                " each time, inside a loop,"
            } else {
                " in all,"
            };
            format!("its {trips} trips run about {work} inner trips{each} too few to pay")
        })
    }

    /// Why a statement group in `name` covering `blocks` may run many
    /// times: in a hot body, or inside a loop of its own body.
    fn hot_reason(&self, name: &str, blocks: &BTreeSet<BasicBlock>) -> Option<String> {
        if self.hot.contains(name) {
            return Some(format!("{name} is recursive or reached from a loop"));
        }
        self.loops[name]
            .iter()
            .any(|l| !blocks.contains(&l.header) && !l.blocks.is_disjoint(blocks))
            .then(|| "it is inside a loop".to_string())
    }
}

/// The verdict on candidate `r` of `body`, given the body's sites.
pub(super) fn verdict(
    name: &str,
    body: &Body,
    r: &ParRegion,
    sites: &[Site],
    origins: &Origins,
    cost: &Cost,
    tys: &TyInterner,
) -> AutoParVerdict {
    let at: BTreeMap<BasicBlock, &EffectSet> =
        sites.iter().map(|s| (s.block, &s.effects)).collect();
    let sets: Vec<BTreeSet<BasicBlock>> = r
        .branches
        .iter()
        .map(|br| br.iter().copied().collect())
        .collect();
    // D6: a branch with an unknown effect is never moved.
    let unknown: Vec<Option<String>> = sets
        .iter()
        .map(|set| {
            set.iter()
                .filter_map(|b| at.get(b))
                .find(|e| {
                    e.unknown || !e.calls.is_empty() || !e.stored.is_empty() || !e.slots.is_empty()
                })
                .map(|e| match e.why.iter().next() {
                    Some(why) => why.clone(),
                    None if e.calls.is_empty() && e.stored.is_empty() => {
                        "a call through a `dyn` value a parameter holds".to_string()
                    }
                    None if e.calls.is_empty() => {
                        "a call through a function value a parameter holds".to_string()
                    }
                    None => "a call through a parameter".to_string(),
                })
        })
        .collect();
    // What a branch does that a stop before it would have prevented, and
    // whether it can stop: panic, return (a `?`), or for a loop body leave
    // by any way but its one way back to the header (a `break`).
    let visible: Vec<Option<String>> = sets
        .iter()
        .map(|set| {
            set.iter()
                .filter_map(|b| at.get(b))
                .flat_map(|e| e.effects.iter())
                .find(|e| matches!(e.verb, Verb::Writes | Verb::Sends | Verb::Receives))
                .map(Effect::display)
        })
        .collect();
    // Logging alone is no reason to stay in order: an auto-par task's
    // records wait until every task before it has finished, and so reach
    // the backend in statement order (docs/library/log.md;
    // B-2026-10-27-22). Waiting, they would pass what the console shows
    // meanwhile, and a backend or level `init` sets meanwhile, so a branch
    // that logs keeps its order against one that writes standard output or
    // standard error or sets logging up, and a branch that does both stays
    // where it was written. A record is not a line others see to the
    // rule for stops below: that would keep nearly every statement that
    // logs in order, since most can panic, and a log line must not change
    // what runs in parallel (design.md §12).
    let first_block = |k: usize, pick: &dyn Fn(&EffectSet) -> bool| -> Option<BasicBlock> {
        sets[k]
            .iter()
            .copied()
            .find(|b| at.get(b).is_some_and(|e| pick(e)))
    };
    let logs: Vec<Option<BasicBlock>> = (0..sets.len())
        .map(|k| first_block(k, &|e| e.logs))
        .collect();
    let console: Vec<Option<BasicBlock>> = (0..sets.len())
        .map(|k| {
            first_block(k, &|e| {
                e.log_setup
                    || e.effects.iter().any(|x| {
                        x.verb == Verb::Writes && matches!(x.class.as_str(), "Stdout" | "Stderr")
                    })
            })
        })
        .collect();
    let in_order = |i: usize, j: usize| -> Option<ParConflict> {
        let (a, b) = match (logs[i], console[j]) {
            (Some(a), Some(b)) => (a, b),
            _ => (console[i]?, logs[j]?),
        };
        let (fa, fb) = if logs[i] == Some(a) {
            ("logs", "writes the console")
        } else {
            ("writes the console", "logs")
        };
        Some(ParConflict {
            region: 0,
            line: r.span.line,
            branches: (i, j),
            first: (a, fa.to_string()),
            second: (b, fb.to_string()),
            via: None,
            definite: false,
            said: (Said::Other(fa.to_string()), Said::Other(fb.to_string())),
            branch_count: 2,
        })
    };
    let panic: Vec<Option<String>> = sets
        .iter()
        .map(|set| {
            set.iter()
                .filter_map(|b| at.get(b))
                .flat_map(|e| e.effects.iter())
                .find(|x| x.verb == Verb::Panics)
                .map(Effect::display)
        })
        .collect();
    let panics: Vec<bool> = panic.iter().map(Option::is_some).collect();
    // A branch on its way out of the function (a `?`, a `return`) writes
    // the return place, which nothing else in a branch does.
    let returns: Vec<bool> = sets
        .iter()
        .map(|set| {
            set.iter().any(|b| {
                let bb = &body.blocks[b.index()];
                let ret = |p: &Place| p.local == Local::RETURN_PLACE;
                bb.statements
                    .iter()
                    .any(|st| matches!(&st.kind, StatementKind::Assign(dst, _) if ret(dst)))
                    || match &bb.terminator.kind {
                        TerminatorKind::Call { destination, .. } => ret(destination),
                        TerminatorKind::Return => true,
                        _ => false,
                    }
            })
        })
        .collect();
    // A loop body that can go anywhere but back to its header, other than
    // into a panic: a `break`.
    let breaks = {
        let diverges = |b: &BasicBlock| {
            matches!(
                body.blocks[b.index()].terminator.kind,
                TerminatorKind::Abort { .. } | TerminatorKind::Unreachable
            )
        };
        let outside: BTreeSet<BasicBlock> = sets[0]
            .iter()
            .flat_map(|b| body.blocks[b.index()].terminator.kind.successors())
            .filter(|s| !sets[0].contains(s) && !diverges(s))
            .collect();
        outside.len() > 1
    };
    let sides: Vec<Vec<(BasicBlock, EffectSet)>> = sets
        .iter()
        .map(|set| {
            set.iter()
                .filter_map(|b| at.get(b).map(|s| (*b, origins.privatize(s, set))))
                .collect()
        })
        .collect();
    let touched: Vec<Vec<PlaceAccess>> = r
        .branches
        .iter()
        .map(|br| place_accesses(body, r, br, origins))
        .collect();
    // A write the caller sees: through a reference, or to a parameter.
    let escapes: Vec<Option<String>> = touched
        .iter()
        .map(|t| {
            t.iter()
                .find(|a| {
                    a.how != Use::Read
                        && (a.place.projection.contains(&ProjElem::Deref)
                            || (1..=body.arg_count as u32).contains(&a.place.local.0))
                })
                .map(|a| format!("{} of {}", a.how.noun(), place_name(body, &a.place)))
        })
        .collect();
    // Branch `i` stopping first would have kept something branch `j` does
    // from being seen: a panic ends the program, so only an effect counts;
    // a return ends the function, so a write the caller sees counts too,
    // and so does a panic, which would end a run the return lets go on
    // (B-2026-10-24-35).
    let stopped = |i: usize, j: usize| -> Option<Refusal> {
        let seen = if returns[i] {
            visible[j]
                .clone()
                .or_else(|| escapes[j].clone())
                .or_else(|| panic[j].clone())
        } else if panics[i] {
            visible[j].clone()
        } else {
            None
        };
        seen.map(|effect| Refusal::Stops {
            stops: i,
            visible: j,
            effect,
        })
    };
    // A value a branch takes from outside it that may not enter a task:
    // a written `par` refuses it at check (E_NOT_CROSS_TASK), so the
    // compiler never moves one into a task on its own.
    let crossing: Vec<Option<String>> = touched
        .iter()
        .map(|t| {
            t.iter().find_map(|a| {
                let d = body.locals.get(a.place.local.index())?;
                let why = tys.tcx().task_blocker(d.ty)?;
                Some(format!(
                    "{} reaches {why}",
                    place_name(body, &Place::local(a.place.local))
                ))
            })
        })
        .collect();
    let alias = |a: &Key, b: &Key| origins.may_alias(a, b);
    let conflict = |touched: &[Vec<PlaceAccess>], i: usize, j: usize| {
        effect_conflict(&sides, i, j, &alias)
            .or_else(|| place_conflict(body, touched, i, j, origins))
            .map(|(first, second)| ParConflict {
                region: 0,
                line: r.span.line,
                branches: (i, j),
                said: (Said::Other(first.1.clone()), Said::Other(second.1.clone())),
                first,
                second,
                via: None,
                definite: false,
                branch_count: 2,
            })
    };
    match r.kind {
        ParKind::For { .. } => {
            let verdict = if let Some(why) = &unknown[0] {
                Err(Refusal::Unknown(why.clone()))
            } else if let Some(why) = &crossing[0] {
                Err(Refusal::Crossing(why.clone()))
            } else if breaks || returns[0] {
                Err(Refusal::Exit)
            } else {
                let reductions = reductions(body, &sets[0], &touched[0]);
                let carried: BTreeSet<u32> = reductions.iter().map(|x| x.local.0).collect();
                let rest: Vec<Vec<PlaceAccess>> = vec![touched[0]
                    .iter()
                    .filter(|a| !carried.contains(&a.place.local.0))
                    .cloned()
                    .collect()];
                match conflict(&rest, 0, 0).or_else(|| in_order(0, 0)) {
                    Some(c) => Err(Refusal::Conflict(Box::new(c))),
                    None => match stopped(0, 0) {
                        Some(why) => Err(why),
                        None => match cost.loop_refusal(name, body, &r.branches[0]) {
                            Some(why) => Err(Refusal::Cost(why)),
                            None => Ok(reductions),
                        },
                    },
                }
            };
            AutoParVerdict {
                instance: name.to_string(),
                span: r.span,
                kind: VerdictKind::Loop,
                verdict,
            }
        }
        ParKind::Block => {
            let own: Vec<BTreeSet<u32>> = r
                .branches
                .iter()
                .zip(&sets)
                .map(|(br, set)| own_locals(body, r, br, set, origins))
                .collect();
            let mentions: Vec<BTreeSet<u32>> = sets
                .iter()
                .map(|set| {
                    branch_uses(body, set, &[])
                        .iter()
                        .flat_map(|(_, _, p)| {
                            std::iter::once(p.local.0).chain(p.projection.iter().filter_map(|e| {
                                match e {
                                    ProjElem::Index(l) => Some(l.0),
                                    _ => None,
                                }
                            }))
                        })
                        .collect()
                })
                .collect();
            // Why statements `i` and `j` cannot run together.
            let apart = |i: usize, j: usize| -> Option<Refusal> {
                if let Some(why) = unknown[i].as_ref().or(unknown[j].as_ref()) {
                    return Some(Refusal::Unknown(why.clone()));
                }
                let (first, second) = (i.min(j), i.max(j));
                if let Some(&l) = own[first].intersection(&mentions[second]).next() {
                    return Some(Refusal::Dependence {
                        first,
                        second,
                        local: place_name(body, &Place::local(Local(l))),
                    });
                }
                conflict(&touched, i, j)
                    .or_else(|| in_order(first, second))
                    .map(|c| Refusal::Conflict(Box::new(c)))
                    .or_else(|| stopped(i, j))
                    .or_else(|| stopped(j, i))
            };
            // Runs of consecutive statements no two of which are apart.
            let mut safe: Vec<Vec<usize>> = Vec::new();
            let mut first_refusal = None;
            let mut cur: Vec<usize> = Vec::new();
            for (k, u) in unknown.iter().enumerate() {
                let why = cur.iter().find_map(|&m| apart(m, k));
                if let Some(why) = why {
                    first_refusal.get_or_insert(why);
                    if cur.len() > 1 {
                        safe.push(std::mem::take(&mut cur));
                    }
                    cur.clear();
                }
                if let Some(u) = u {
                    first_refusal.get_or_insert(Refusal::Unknown(u.clone()));
                } else if let Some(c) = &crossing[k] {
                    first_refusal.get_or_insert(Refusal::Crossing(c.clone()));
                } else if let Some(c) = in_order(k, k) {
                    // Its records would pass its own console lines.
                    first_refusal.get_or_insert(Refusal::Conflict(Box::new(c)));
                } else {
                    cur.push(k);
                }
            }
            if cur.len() > 1 {
                safe.push(cur);
            }
            // The cost gate.
            let size = body_size(body);
            let mut groups = Vec::new();
            let mut tasks = Vec::new();
            for g in safe {
                let blocks: BTreeSet<BasicBlock> =
                    g.iter().flat_map(|&k| sets[k].iter().copied()).collect();
                let mut heavy = Vec::new();
                let refused = match cost.hot_reason(name, &blocks) {
                    Some(why) => Some(why),
                    None if cost.size && stmt_body_max().is_some_and(|max| size > max) => {
                        Some(format!(
                            "{name} is {size} MIR statements, more than a statement group may make a coroutine of ({})",
                            stmt_body_max().unwrap_or_default()
                        ))
                    }
                    None => {
                        // Off, the size half asks only that the work loop.
                        let (need, what) = if cost.size {
                            (2, "nest loops")
                        } else {
                            (1, "loop")
                        };
                        let weighty: Vec<bool> = g
                            .iter()
                            .map(|&k| {
                                let set: BTreeSet<BasicBlock> =
                                    r.branches[k].iter().copied().collect();
                                cost.weight_of(name, &set) >= need
                            })
                            .collect();
                        heavy = weighty;
                        let n = heavy.iter().filter(|&&h| h).count();
                        (n < 2)
                            .then(|| format!("{n} of its {} statements {what} or recurse", g.len()))
                    }
                };
                match refused {
                    Some(why) => {
                        first_refusal = Some(Refusal::Cost(why));
                    }
                    None => {
                        tasks.push(task_starts(&g, &heavy, STMT_TASKS));
                        groups.push(g);
                    }
                }
            }
            let verdict = if groups.is_empty() {
                Err(first_refusal.unwrap_or_else(|| Refusal::Cost("one statement".to_string())))
            } else {
                Ok(Vec::new())
            };
            AutoParVerdict {
                instance: name.to_string(),
                span: r.span,
                kind: VerdictKind::Statements { groups, tasks },
                verdict,
            }
        }
    }
}

/// The accumulators loop body `set` carries as `acc = acc op e`, given its
/// uses of shared places: each written there and used nowhere else. The
/// operation may be a chain of one operator with `acc` a leaf of it, as in
/// `acc = acc + a + b` or `acc = a + acc + b`, which regroups as exactly as
/// one `op` does.
fn reductions(body: &Body, set: &BTreeSet<BasicBlock>, touched: &[PlaceAccess]) -> Vec<Reduction> {
    // How often the body reads each local, leaving out a checked
    // operation's overflow flag (field 1), which only its assert reads.
    let mut reads: BTreeMap<Local, usize> = BTreeMap::new();
    for (_, how, p) in branch_uses(body, set, &[]) {
        let flag = matches!(p.projection.first(), Some(ProjElem::Field(f, _)) if f.0 == 1);
        if matches!(how, Use::Read | Use::Move) && !flag {
            *reads.entry(p.local).or_default() += 1;
        }
    }
    let chain = Chain {
        body,
        set,
        reads: &reads,
    };
    // Every `acc = acc op e` the body has, by accumulator.
    let mut sites: BTreeMap<Local, Vec<Reduction>> = BTreeMap::new();
    let mut reserves: BTreeMap<Local, usize> = BTreeMap::new();
    for b in set {
        if let Some(v) = chain.reserve(*b) {
            *reserves.entry(v).or_default() += 1;
        }
        for (k, st) in body.blocks[b.index()].statements.iter().enumerate() {
            let StatementKind::Assign(dst, rv) = &st.kind else {
                continue;
            };
            if !dst.projection.is_empty() || dst.local == Local::RETURN_PLACE {
                continue;
            }
            let acc = dst.local;
            let Some(op) = chain.op(rv, acc) else {
                continue;
            };
            sites.entry(acc).or_default().push(Reduction {
                local: acc,
                op: ReduceOp::Op(op),
                at: (*b, k),
                span: st.source_info.span,
            });
        }
        if let Some(r) = chain.push(*b) {
            sites.entry(r.local).or_default().push(r);
        }
    }
    let mut out = Vec::new();
    for (acc, rs) in sites {
        // Used nowhere else: for `acc op e`, one read (the one in the
        // operation) and one write at each site, all of one operator; for
        // a push, its one mutable borrow, at one site (and a reserve's).
        let uses: Vec<&PlaceAccess> = touched.iter().filter(|a| a.place.local == acc).collect();
        let count = |how: Use| uses.iter().filter(|a| a.how == how).count();
        let plain = uses.iter().all(|a| a.place.projection.is_empty());
        let one_op = rs.iter().all(|r| r.op == rs[0].op);
        let n = rs.len();
        let alone = match rs[0].op {
            ReduceOp::Op(_) => {
                uses.len() == 2 * n && count(Use::Read) == n && count(Use::Write) == n
            }
            ReduceOp::Push => {
                let held = 1 + reserves.get(&acc).copied().unwrap_or(0);
                n == 1 && uses.len() == held && count(Use::MutBorrow) == held
            }
        };
        if plain && one_op && alone {
            out.extend(rs);
        }
    }
    out
}

/// A loop body's operations, read back from their temporaries.
struct Chain<'a> {
    body: &'a Body,
    set: &'a BTreeSet<BasicBlock>,
    reads: &'a BTreeMap<Local, usize>,
}

/// How far [`Chain`] follows temporaries, so a long chain is refused
/// rather than walked without end.
const CHAIN_HOPS: usize = 64;

impl Chain<'_> {
    /// The one statement in the body assigning local `t`.
    fn assignment(&self, t: Local) -> Option<&Rvalue> {
        let mut found = None;
        for b in self.set {
            for st in &self.body.blocks[b.index()].statements {
                if let StatementKind::Assign(dst, rv) = &st.kind {
                    if dst.local == t {
                        if found.is_some() || !dst.projection.is_empty() {
                            return None;
                        }
                        found = Some(rv);
                    }
                }
            }
        }
        found
    }

    /// The operation `rv` stands for: itself, or through copies of
    /// temporaries the body assigns once and reads once, the operation
    /// assigned to the first, with whether its value is field 0 of a
    /// checked operation's result.
    fn resolve<'r>(&'r self, mut rv: &'r Rvalue, hops: &mut usize) -> Option<(&'r Rvalue, bool)> {
        loop {
            *hops += 1;
            if *hops > CHAIN_HOPS {
                return None;
            }
            let Rvalue::Use(Operand::Copy(p) | Operand::Move(p)) = rv else {
                return Some((rv, false));
            };
            if self.reads.get(&p.local) != Some(&1) {
                return None;
            }
            match p.projection.as_slice() {
                [] => rv = self.assignment(p.local)?,
                [ProjElem::Field(f, _)] if f.0 == 0 => {
                    return Some((self.assignment(p.local)?, true));
                }
                _ => return None,
            }
        }
    }

    /// The `Vec` that `mir::presize` reserves room in at the end of block
    /// `b`, through a temporary of its own: a reserve changes no element,
    /// so its borrow does not stop that `Vec` being a push's reduction.
    fn reserve(&self, b: BasicBlock) -> Option<Local> {
        let TerminatorKind::Call {
            func:
                Operand::Const(Const {
                    kind: ConstKind::FnDef(f),
                    ..
                }),
            args,
            ..
        } = &self.body.blocks[b.index()].terminator.kind
        else {
            return None;
        };
        if !(f.name.starts_with("Vec[") && f.name.ends_with("].presize")) {
            return None;
        }
        let Some(Operand::Move(r)) = args.first() else {
            return None;
        };
        if !r.projection.is_empty() || self.reads.get(&r.local) != Some(&1) {
            return None;
        }
        match self.assignment(r.local)? {
            Rvalue::Ref(BorrowKind::Mut, v) if v.projection.is_empty() => Some(v.local),
            _ => None,
        }
    }

    /// `v.push(e)` at the end of block `b`, with `v` a local `Vec` the
    /// call borrows mutably through a temporary of its own.
    fn push(&self, b: BasicBlock) -> Option<Reduction> {
        let t = &self.body.blocks[b.index()].terminator;
        let TerminatorKind::Call { func, args, .. } = &t.kind else {
            return None;
        };
        let Operand::Const(Const {
            kind: ConstKind::FnDef(f),
            ..
        }) = func
        else {
            return None;
        };
        // `__push_within` is a push in a fill `mir::presize` reserved for;
        // the loop's tasks are lowered afresh, each pushing its own `Vec`.
        let within = f.name.ends_with("].__push_within") || f.name.ends_with("].__push_exact");
        if !(f.name.starts_with("Vec[") && (f.name.ends_with("].push") || within)) {
            return None;
        }
        let (Some(Operand::Move(r)), 2 | 3) = (args.first(), args.len()) else {
            return None;
        };
        if args.len() == 3 && !within {
            return None;
        }
        if !r.projection.is_empty() || self.reads.get(&r.local) != Some(&1) {
            return None;
        }
        let Rvalue::Ref(BorrowKind::Mut, v) = self.assignment(r.local)? else {
            return None;
        };
        if !v.projection.is_empty() || v.local == Local::RETURN_PLACE {
            return None;
        }
        Some(Reduction {
            local: v.local,
            op: ReduceOp::Push,
            at: (b, self.body.blocks[b.index()].statements.len()),
            span: t.source_info.span,
        })
    }

    /// `op` when `rv`, the value assigned to `acc`, is a chain of `op`
    /// with `acc` one of its leaves: one reducible operator throughout,
    /// all checked for overflow or none, and not a checked `*`, whose
    /// partial products can overflow where the in-order product never
    /// does (B-2026-10-24-20).
    fn op(&self, rv: &Rvalue, acc: Local) -> Option<BinOp> {
        let mut hops = 0;
        let (rv, field) = self.resolve(rv, &mut hops)?;
        let (op, checked) = match rv {
            Rvalue::BinaryOp(op, ..) if !field => (*op, false),
            Rvalue::CheckedBinaryOp(op, ..) if field && *op != BinOp::Mul => (*op, true),
            _ => return None,
        };
        let reducible = matches!(
            op,
            BinOp::Add | BinOp::Mul | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor
        );
        (reducible && self.holds(rv, acc, op, checked, &mut hops)).then_some(op)
    }

    /// Whether `acc` is a leaf of link `rv` of an `op` chain: an operand
    /// itself, or below exactly one operand through more links.
    fn holds(&self, rv: &Rvalue, acc: Local, op: BinOp, checked: bool, hops: &mut usize) -> bool {
        let (x, y) = match rv {
            Rvalue::BinaryOp(o, x, y) if *o == op && !checked => (x, y),
            Rvalue::CheckedBinaryOp(o, x, y) if *o == op && checked => (x, y),
            _ => return false,
        };
        let below = |o: &Operand, hops: &mut usize| -> bool {
            match o {
                Operand::Copy(p) if *p == Place::local(acc) => true,
                Operand::Copy(p) | Operand::Move(p) if p.local != acc => {
                    let link = Rvalue::Use(o.clone());
                    match self.resolve(&link, hops) {
                        Some((next, field)) if field == checked => {
                            self.holds(next, acc, op, checked, hops)
                        }
                        _ => false,
                    }
                }
                _ => false,
            }
        };
        below(x, hops) != below(y, hops)
    }
}

#[cfg(test)]
// Each branch is a range of source lines, and a one-branch loop body is
// written as a one-range slice on purpose.
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use std::ops::RangeInclusive;

    /// The verdicts on `src` with every written `par` region also a
    /// candidate, which is the shape the builder records for a sequential
    /// `for` and a run of statements. A written `par for` runs its
    /// iterations as tasks (M4 item 14), so it stands for the plain loop
    /// in its place, whose candidate the builder records.
    ///
    /// The size half of the cost gate is turned down, so that a small loop
    /// shows its reductions and conflicts; [`written_sized`] has it on.
    fn written(src: &str) -> Vec<AutoParVerdict> {
        written_with(src, false)
    }

    /// [`written`] with the size half of the cost gate on, as a build has
    /// it by default.
    fn written_sized(src: &str) -> Vec<AutoParVerdict> {
        written_with(src, true)
    }

    fn written_with(src: &str, size: bool) -> Vec<AutoParVerdict> {
        let plain = src.replace("par for ", "    for ");
        let loops: BTreeSet<usize> = src.match_indices("par for ").map(|(i, _)| i + 4).collect();
        let mut l =
            crate::mir::lower::build_source_recording(&plain).unwrap_or_else(|e| panic!("{e}"));
        for b in l.program.bodies.values_mut() {
            b.auto_par_candidates
                .retain(|c| loops.contains(&c.span.offset));
            let blocks = b.par_regions.clone();
            b.auto_par_candidates.extend(blocks);
        }
        analyze_with(&l.program, &l.tys, size).auto_par
    }

    /// The verdicts on `src` with one candidate in `name` made by source
    /// line: each branch the blocks with a statement or terminator on its
    /// lines, a block on two branches' lines going to the first.
    fn by_lines(
        src: &str,
        name: &str,
        kind: ParKind,
        branches: &[RangeInclusive<usize>],
    ) -> AutoParVerdict {
        let mut l =
            crate::mir::lower::build_sequential_source(src).unwrap_or_else(|e| panic!("{e}"));
        let body = l.program.bodies.get_mut(name).expect("no such body");
        let mut taken = BTreeSet::new();
        let mut out = Vec::new();
        for lines in branches {
            let mut br = Vec::new();
            for (i, bb) in body.blocks.iter().enumerate() {
                let on = bb
                    .statements
                    .iter()
                    .map(|s| s.source_info.span.line)
                    .chain([bb.terminator.source_info.span.line])
                    .any(|n| lines.contains(&n));
                if on && taken.insert(i) {
                    br.push(BasicBlock(i as u32));
                }
            }
            out.push(br);
        }
        body.auto_par_candidates = vec![ParRegion {
            kind,
            span: body.span,
            branches: out,
            narrowed: Vec::new(),
        }];
        let mut v = analyze_with(&l.program, &l.tys, false).auto_par;
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    fn only<'a>(v: &'a [AutoParVerdict], name: &str) -> &'a AutoParVerdict {
        let mine: Vec<&AutoParVerdict> = v.iter().filter(|x| x.instance == name).collect();
        assert_eq!(mine.len(), 1, "{name}: {v:#?}");
        mine[0]
    }

    fn groups(v: &AutoParVerdict) -> Vec<Vec<usize>> {
        match &v.kind {
            VerdictKind::Statements { groups, .. } => groups.clone(),
            VerdictKind::Loop => panic!("a loop: {v:#?}"),
        }
    }

    fn cost_reason(v: &AutoParVerdict) -> String {
        match &v.verdict {
            Err(Refusal::Cost(why)) => why.clone(),
            other => panic!("not a cost refusal: {other:?}"),
        }
    }

    const WORK: &str = "fn work(v: ref Vec[i64]) -> i64 {
    let mut s = 0;
    for x in v.iter() {
        s = s + *x;
    }
    s
}
";

    /// A loop that sums into one accumulator, by `+=` or spelled out, is a
    /// reduction; reading the accumulator anywhere else in the body, or
    /// printing, orders the iterations.
    #[test]
    fn auto_par_loop_reductions_and_conflicts() {
        let v = written(
            "fn squares() -> i64 {
    let mut sum = 0;
    par for i in 0..10 {
        sum += i * i;
    }
    sum
}

fn bits() -> i64 {
    let mut acc = 0;
    par for i in 0..10 {
        acc = acc ^ (i * 7);
    }
    acc
}

fn peeks() -> i64 {
    let mut sum = 0;
    let mut seen = 0;
    par for i in 0..10 {
        sum += i;
        seen = sum;
    }
    seen
}

fn prints() {
    par for i in 0..3 {
        println(i);
    }
}

fn main() {
    println(squares());
    println(bits());
    println(peeks());
    prints();
}
",
        );
        let sq = only(&v, "squares");
        assert_eq!(sq.kind, VerdictKind::Loop);
        let r = sq.verdict.as_ref().unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].op, ReduceOp::Op(BinOp::Add));
        assert_eq!(r[0].span.line, 4);
        let bits = only(&v, "bits")
            .verdict
            .as_ref()
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            bits.iter().map(|x| x.op).collect::<Vec<_>>(),
            [ReduceOp::Op(BinOp::BitXor)]
        );
        match &only(&v, "peeks").verdict {
            Err(Refusal::Conflict(c)) => assert_eq!(c.branches, (0, 0)),
            other => panic!("{other:?}"),
        }
        match &only(&v, "prints").verdict {
            Err(Refusal::Conflict(c)) => assert_eq!(c.first.1, "writes(Stdout)"),
            other => panic!("{other:?}"),
        }
    }

    /// B-2026-10-24-20: a product checked for overflow is not a reduction,
    /// since a run's partial product can overflow where the in-order one
    /// never does (after a 0, say), so its loop keeps its order; a checked
    /// sum still is.
    #[test]
    fn auto_par_checked_product_is_not_a_reduction() {
        let v = written(
            "fn factorial() -> u64 {
    let mut p: u64 = 1;
    par for i in 0..15 {
        p *= i as u64;
    }
    p
}

fn triangle() -> u64 {
    let mut t: u64 = 0;
    par for i in 0..15 {
        t += i as u64;
    }
    t
}

fn main() {
    println(factorial());
    println(triangle());
}
",
        );
        match &only(&v, "factorial").verdict {
            Err(Refusal::Conflict(c)) => assert_eq!(c.branches, (0, 0)),
            other => panic!("{other:?}"),
        }
        let t = only(&v, "triangle")
            .verdict
            .as_ref()
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            t.iter().map(|x| x.op).collect::<Vec<_>>(),
            [ReduceOp::Op(BinOp::Add)]
        );
    }

    /// A chain of one operator with the accumulator a leaf of it is a
    /// reduction wherever the leaf sits; a chain mixing operators is not,
    /// nor one whose partial result the body also reads.
    #[test]
    fn auto_par_operator_chain_is_a_reduction() {
        let v = written(
            "fn front() -> i64 {
    let mut s = 0;
    par for i in 0..10 {
        s = s + i + 1;
    }
    s
}

fn middle() -> i64 {
    let mut s = 0;
    par for i in 0..10 {
        s = i + s + 1 + i * 2;
    }
    s
}

fn masks() -> i64 {
    let mut m = 0;
    par for i in 0..10 {
        m = m | i | (i * 4);
    }
    m
}

fn mixed() -> i64 {
    let mut s = 0;
    par for i in 0..10 {
        s = (s ^ i) + 1;
    }
    s
}

fn seen() -> i64 {
    let mut s = 0;
    let mut last = 0;
    par for i in 0..10 {
        let t = s + i;
        s = t + 1;
        last ^= t;
    }
    s + last
}

fn main() {
    println(front());
    println(middle());
    println(masks());
    println(mixed());
    println(seen());
}
",
        );
        for (name, op) in [
            ("front", BinOp::Add),
            ("middle", BinOp::Add),
            ("masks", BinOp::BitOr),
        ] {
            let r = only(&v, name)
                .verdict
                .as_ref()
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(
                r.iter().map(|x| x.op).collect::<Vec<_>>(),
                [ReduceOp::Op(op)],
                "{name}"
            );
        }
        for name in ["mixed", "seen"] {
            match &only(&v, name).verdict {
                Err(Refusal::Conflict(c)) => assert_eq!(c.branches, (0, 0), "{name}"),
                other => panic!("{name}: {other:?}"),
            }
        }
    }

    /// D6: a call into C has unknown effects, so the loop stays in order
    /// even though nothing else conflicts.
    #[test]
    fn auto_par_unknown_callee_refuses() {
        let v = written(
            "unsafe extern \"C\" {
    fn labs(x: i64) -> i64;
}

fn main() {
    let mut sum = 0;
    par for i in 0..4 {
        sum += labs(i - 2);
    }
    println(sum);
}
",
        );
        assert!(
            matches!(only(&v, "main").verdict, Err(Refusal::Unknown(_))),
            "{v:#?}"
        );
    }

    /// A loop that reads a plain `shared` handle from outside, directly or
    /// through a struct holding one, stays in order, as a written `par`
    /// refuses it (E_NOT_CROSS_TASK); a `sync` handle may cross.
    #[test]
    fn auto_par_shared_handle_stays_in_order() {
        let crossing = |src: &str| match &only(&written(src), "main").verdict {
            Err(Refusal::Crossing(why)) => Some(why.clone()),
            Ok(_) => None,
            other => panic!("{other:?}"),
        };
        let shared = crossing(
            "shared struct Counter { mut n: i64 }
fn main() {
    let c = Counter { n: 3 };
    let mut s = 0;
    par for i in 0..10 { s = s + i * c.n; }
    println(s);
}
",
        );
        assert_eq!(
            shared.as_deref(),
            Some("c reaches the `shared` type `Counter`")
        );
        let held = crossing(
            "shared struct Counter { mut n: i64 }
struct Holder { c: Counter, k: i64 }
fn main() {
    let h = Holder { c: Counter { n: 2 }, k: 1 };
    let mut s = 0;
    par for i in 0..10 { s = s + i * h.k; }
    println(s);
}
",
        );
        assert_eq!(
            held.as_deref(),
            Some("h reaches the `shared` type `Counter`")
        );
        let sync = crossing(
            "sync struct Total { n: i64 }
fn main() {
    let c = Total { n: 3 };
    let mut s = 0;
    par for i in 0..10 { s = s + i * c.n; }
    println(s);
}
",
        );
        assert_eq!(sync, None);
    }

    /// A loop that can `break` stays in order, reduction or not: the
    /// iterations after the break must not run. One that can panic stays
    /// in order when an iteration does something others see, here a send
    /// on a channel of its own, which no other iteration conflicts with.
    #[test]
    fn auto_par_loops_that_stop_early_stay_in_order() {
        let brk = by_lines(
            "fn main() {
    let mut sum = 0;
    for i in 0..10 {
        if i == 5 {
            break;
        }
        sum += i;
    }
    println(sum);
}
",
            "main",
            ParKind::For { limit: None },
            &[4..=7],
        );
        assert_eq!(brk.verdict, Err(Refusal::Exit), "{brk:#?}");
        let v = written(
            "fn sends() {
    par for i in 0..10 {
        let (tx, rx): (Sender[i64], Receiver[i64]) = Channel.new();
        tx.send(i * i);
    }
}

fn main() {
    sends();
}
",
        );
        match &only(&v, "sends").verdict {
            Err(Refusal::Stops {
                stops: 0,
                visible: 0,
                effect,
            }) => assert!(effect.starts_with("sends(Channel"), "{effect}"),
            other => panic!("{other:?}"),
        }
    }

    /// A statement that can return early (a `?`) keeps the next one from
    /// writing what the caller sees; one that can panic keeps it from
    /// printing. (A written `par {}` runs every branch before it returns
    /// a branch's error, core §11.7, so the `?` case is a sequential run.)
    #[test]
    fn auto_par_statements_that_stop_early_keep_their_order() {
        let fill = by_lines(
            &format!(
                "{WORK}
fn first(v: ref Vec[i64]) -> Result[i64, String] {{
    if v.len() == 0 {{
        return Err(\"empty\");
    }}
    Ok(work(v))
}}

fn fill(out: mut ref Vec[i64], v: ref Vec[i64]) -> Result[i64, String] {{
    let a = first(v)?;
    out.push(work(v));
    Ok(a)
}}

fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    let mut out: Vec[i64] = Vec.new();
    match fill(mut out, v) {{
        Ok(a) => println(a),
        Err(e) => println(e),
    }}
}}
"
            ),
            "fill",
            ParKind::Block,
            &[17..=17, 18..=18],
        );
        match &fill.verdict {
            Err(Refusal::Stops {
                stops: 0,
                visible: 1,
                effect,
            }) => assert_eq!(effect, "mutable borrow of out"),
            other => panic!("{other:?}"),
        }
        let v = written(&format!(
            "{WORK}
fn shout(v: ref Vec[i64]) -> i64 {{
    let mut a = 0;
    par {{
        a = work(v);
        println(\"done\");
    }}
    a
}}

fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    println(shout(v));
}}
"
        ));
        match &only(&v, "shout").verdict {
            Err(Refusal::Stops {
                stops: 0,
                visible: 1,
                effect,
            }) => assert_eq!(effect, "writes(Stdout)"),
            other => panic!("{other:?}"),
        }
    }

    /// The statement-run verdicts on `src` for the candidates the builder
    /// records itself, one per function named.
    fn recorded_runs(src: &str) -> Vec<AutoParVerdict> {
        let l = crate::mir::lower::build_source_recording(src).unwrap_or_else(|e| panic!("{e}"));
        analyze_with(&l.program, &l.tys, false)
            .auto_par
            .into_iter()
            .filter(|v| matches!(v.kind, VerdictKind::Statements { .. }))
            .collect()
    }

    /// A group's heavy statements are shared between at most four tasks
    /// in order, the light ones riding in the task before them
    /// (B-2026-10-28-10).
    #[test]
    fn auto_par_statement_group_tasks_share_its_heavy_statements() {
        let h = |s: &str| s.chars().map(|c| c == 'H').collect::<Vec<bool>>();
        let g = |n: usize| (10..10 + n).collect::<Vec<usize>>();
        // Two heavy statements: two tasks, the light one in the first.
        assert_eq!(task_starts(&g(3), &h("HLH"), 4), vec![10, 12]);
        // Leading light statements go to the first task.
        assert_eq!(task_starts(&g(4), &h("LLHH"), 4), vec![10, 13]);
        // Seven heavy among nine: 2, 2, 2 and 1 of them.
        assert_eq!(task_starts(&g(9), &h("HLHHLHHHH"), 4), vec![10, 13, 16, 18]);
        // As many tasks as heavy statements when that is fewer than four.
        assert_eq!(task_starts(&g(3), &h("HHH"), 4), vec![10, 11, 12]);
        // No weights: every statement its own task, as before.
        assert_eq!(task_starts(&g(3), &[], 4), vec![10, 11, 12]);
    }

    /// A statement whose whole arm ends in `return` still does its work
    /// before leaving: here it reads `v`, which the statement before it
    /// fills, and a binding the statement before it makes, so neither
    /// pair may run together (B-2026-10-24-34).
    #[test]
    fn auto_par_statement_that_returns_still_uses_what_it_reads() {
        let v = recorded_runs(
            "fn fill(v: mut ref Vec[i64], n: i64) {
    for i in 0..n {
        v.push(i);
    }
}

fn sum(v: ref Vec[i64]) -> i64 {
    let mut t = 0;
    for x in v.iter() {
        t = t + *x;
    }
    t
}

fn go(c: bool) -> i64 {
    let mut v: Vec[i64] = Vec.new();
    fill(mut v, 100);
    if c { let mut t = 0; for x in v.iter() { t = t + *x; }; return t; }
    0
}

fn near(c: bool) -> i64 {
    let w: Vec[i64] = vec![1, 2, 3];
    let p = sum(w);
    if c { let mut t = 0; for x in w.iter() { t = t + *x * p; }; return t; }
    0
}

fn main() {
    println(go(true));
    println(near(true));
}
",
        );
        for name in ["go", "near"] {
            let grouped: Vec<&AutoParVerdict> = v
                .iter()
                .filter(|r| r.instance == name && !groups(r).is_empty())
                .collect();
            assert!(grouped.is_empty(), "{grouped:#?}");
        }
    }

    /// A statement that may panic stays after one that returns: run in
    /// order, the return would have kept the panic from ending the run
    /// (B-2026-10-24-35).
    #[test]
    fn auto_par_statement_that_may_panic_stays_after_a_return() {
        let v = recorded_runs(
            "fn grow(n: i64) -> i64 {
    let mut s = 1;
    for i in 0..n {
        s = s * 3 + i;
    }
    s
}

fn second(lines: ref Vec[i64]) -> i64 {
    if grow(lines.len()) < 10 {
        return -1;
    }
    let g = grow(lines[1]);
    g
}

fn main() {
    let lines: Vec[i64] = vec![5];
    println(second(lines));
}
",
        );
        let mine: Vec<&AutoParVerdict> = v.iter().filter(|r| r.instance == "second").collect();
        assert!(mine.iter().all(|r| groups(r).is_empty()), "{mine:#?}");
        assert!(
            mine.iter().any(|r| matches!(
                &r.verdict,
                Err(Refusal::Stops { visible: 1, effect, .. }) if effect == "panics"
            )),
            "{mine:#?}"
        );
    }

    /// A sequential `for`, recorded by its body's lines as the builder
    /// records it, gets the verdict its `par for` twin gets.
    #[test]
    fn auto_par_sequential_for_is_a_reduction() {
        let v = by_lines(
            "fn main() {
    let mut sum = 0;
    for i in 0..10 {
        sum = sum + i * 3;
    }
    println(sum);
}
",
            "main",
            ParKind::For { limit: None },
            &[4..=4],
        );
        let r = v.verdict.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].op, ReduceOp::Op(BinOp::Add));
    }

    /// One pass of plain steps weighs as much as nested work when it makes
    /// at least [`BIG_TRIPS`] trips by literal or `const` bounds, in the
    /// statement's own loop or in a callee's loop bounded by a parameter
    /// the call gives a known count: parallax_lite's three provider writes
    /// of a 50,000,000-trip loop each (B-2026-11-17-72). Below that count,
    /// or with a count the call does not know, they stay in order.
    #[test]
    fn auto_par_statements_of_many_known_trips_run_together() {
        let v = written_sized(
            "const BIG: i64 = 2000000;

fn spin(n: i64) -> i64 {
    let mut s = 0;
    let mut i = 0;
    while i < n {
        s = s + i;
        i = i + 1;
    }
    s
}

fn fixed() -> i64 {
    let mut s = 0;
    for i in 0..1500000 {
        s = s + i;
    }
    s
}

fn big_calls() -> i64 {
    let mut a = 0;
    let mut b = 0;
    par {
        a = spin(BIG);
        b = spin(3000000);
    }
    a + b
}

fn big_loops() -> i64 {
    let mut a = 0;
    let mut b = 0;
    par {
        a = fixed();
        b = fixed();
    }
    a + b
}

fn small_calls() -> i64 {
    let mut a = 0;
    let mut b = 0;
    par {
        a = spin(999999);
        b = spin(1000);
    }
    a + b
}

fn unknown_calls(n: i64) -> i64 {
    let mut a = 0;
    let mut b = 0;
    par {
        a = spin(n);
        b = spin(n);
    }
    a + b
}

fn main() {
    println(big_calls());
    println(big_loops());
    println(small_calls());
    println(unknown_calls(5));
}
",
        );
        for f in ["big_calls", "big_loops"] {
            let x = only(&v, f);
            assert_eq!(x.verdict, Ok(Vec::new()), "{f}: {x:#?}");
            assert_eq!(groups(x), [vec![0, 1]], "{f}");
        }
        for f in ["small_calls", "unknown_calls"] {
            assert_eq!(
                cost_reason(only(&v, f)),
                "0 of its 2 statements nest loops or recurse",
                "{f}"
            );
        }
    }

    /// Two statements whose work nests (a loop calling a loop) run
    /// together; two that only do arithmetic stay in order, safe or not,
    /// because a spawn would cost more than they do, and so do two that
    /// each make one pass of straight-line steps (kata 2's two
    /// 100-element inputs).
    #[test]
    fn auto_par_statements_need_work_on_two_sides() {
        let v = written_sized(&format!(
            "{WORK}
fn rows(v: ref Vec[i64], n: i64) -> i64 {{
    let mut s = 0;
    for i in 0..n {{
        s = s + work(v) + i;
    }}
    s
}}

fn heavy(v: ref Vec[i64]) -> i64 {{
    let mut a = 0;
    let mut b = 0;
    par {{
        a = rows(v, 5);
        b = rows(v, 7);
    }}
    a + b
}}

fn light() -> i64 {{
    let mut a = 0;
    let mut b = 0;
    par {{
        a = 1 + 2;
        b = 3 * 4;
    }}
    a + b
}}

fn one_side(v: ref Vec[i64]) -> i64 {{
    let mut a = 0;
    let mut b = 0;
    par {{
        a = rows(v, 5);
        b = 3 * 4;
    }}
    a + b
}}

fn one_pass(v: ref Vec[i64]) -> i64 {{
    let mut a = 0;
    let mut b = 0;
    par {{
        a = work(v);
        b = work(v);
    }}
    a + b
}}

fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    println(heavy(v));
    println(light());
    println(one_side(v));
    println(one_pass(v));
}}
"
        ));
        let h = only(&v, "heavy");
        assert_eq!(h.verdict, Ok(Vec::new()), "{h:#?}");
        assert_eq!(groups(h), [vec![0, 1]]);
        let l = only(&v, "light");
        assert_eq!(groups(l), Vec::<Vec<usize>>::new());
        assert_eq!(
            cost_reason(l),
            "0 of its 2 statements nest loops or recurse"
        );
        assert_eq!(
            cost_reason(only(&v, "one_side")),
            "1 of its 2 statements nest loops or recurse"
        );
        assert_eq!(
            cost_reason(only(&v, "one_pass")),
            "0 of its 2 statements nest loops or recurse"
        );
        // With the size half turned down, two statements that each loop
        // run together.
        let v = written(&format!(
            "{WORK}
fn one_pass(v: ref Vec[i64]) -> i64 {{
    let mut a = 0;
    let mut b = 0;
    par {{
        a = work(v);
        b = work(v);
    }}
    a + b
}}

fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    println(one_pass(v));
}}
"
        ));
        assert_eq!(groups(only(&v, "one_pass")), [vec![0, 1]]);
    }

    /// A loop runs as tasks when its iterations do work of their own (a
    /// loop, or a call that loops), even inside another loop (kata 141's
    /// shape: a sweep over 1000 lists, once per pass). A loop of
    /// straight-line iterations stays in order (kata 312's table filled
    /// with zeros), and so does a loop inside another that makes a literal
    /// handful of trips (thumb_render's three colour channels per pixel).
    #[test]
    fn auto_par_loops_need_work_in_each_trip() {
        let src = format!(
            "{WORK}
fn sweep(v: ref Vec[i64], passes: i64, lists: i64) -> i64 {{
    let mut sink = 0;
    for p in 0..passes {{
        let mut s = 0;
        par for k in 0..lists {{
            s += work(v) + k;
        }}
        sink = sink + s * p;
    }}
    sink
}}

fn fill(n: i64) -> i64 {{
    let mut dp: Vec[i64] = Vec.new();
    par for i in 0..n {{
        dp.push(0);
    }}
    dp.len() as i64
}}

fn channels(v: ref Vec[i64], w: i64) -> i64 {{
    let mut out: Vec[i64] = Vec.new();
    for x in 0..w {{
        par for c in 0..3 {{
            let mut s = 0;
            for d in 0..3 {{
                s = s + v[d] * (x + c);
            }}
            out.push(s);
        }}
    }}
    out.len() as i64
}}

fn top(v: ref Vec[i64]) -> i64 {{
    let mut s = 0;
    par for c in 0..3 {{
        s += work(v) * c;
    }}
    s
}}

fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    println(sweep(v, 3, 1000));
    println(fill(100));
    println(channels(v, 4));
    println(top(v));
}}
"
        );
        let v = written_sized(&src);
        assert!(only(&v, "sweep").verdict.is_ok(), "{v:#?}");
        assert_eq!(
            cost_reason(only(&v, "fill")),
            "its body neither loops nor calls a body that does"
        );
        assert_eq!(
            cost_reason(only(&v, "channels")),
            "it is inside a loop and makes 3 trips"
        );
        assert!(only(&v, "top").verdict.is_ok(), "{v:#?}");
        // With the size half turned down, the small loops run as tasks.
        let v = written(&src);
        assert!(only(&v, "fill").verdict.is_ok(), "{v:#?}");
        assert!(only(&v, "channels").verdict.is_ok(), "{v:#?}");
    }

    /// A top-level loop whose iterations only run inner loops of known
    /// trips stays in order when all of them make fewer than
    /// [`SMALL_WORK`] trips: kata 120's one-off triangle build (an inner
    /// loop bounded by the outer counter), and a literal 100 by 100 grid.
    /// A bigger grid, or an inner loop of unknown trips, still runs as
    /// tasks (B-2026-11-01-23).
    #[test]
    fn auto_par_top_level_loop_of_little_work_stays_in_order() {
        let src = "
fn grid(side: i64) -> i64 {
    let mut out: Vec[i64] = Vec.new();
    par for a in 0..100 {
        for b in 0..100 {
            out.push(a * b);
        }
    }
    out.len() as i64 + side
}

fn big() -> i64 {
    let mut out: Vec[i64] = Vec.new();
    par for a in 0..1000 {
        for b in 0..1000 {
            out.push(a * b);
        }
    }
    out.len() as i64
}

fn unknown(n: i64) -> i64 {
    let mut out: Vec[i64] = Vec.new();
    par for a in 0..10 {
        for b in 0..n {
            out.push(a * b);
        }
    }
    out.len() as i64
}

fn main() {
    println(grid(1));
    println(big());
    println(unknown(5));
}
";
        let v = written_sized(src);
        assert_eq!(
            cost_reason(only(&v, "grid")),
            "its 100 trips run about 10000 inner trips in all, too few to pay"
        );
        assert!(only(&v, "big").verdict.is_ok(), "{v:#?}");
        assert!(only(&v, "unknown").verdict.is_ok(), "{v:#?}");
        // Kata 120's shape, as the builder records it: an inner loop
        // bounded by the outer loop's counter.
        let src = "
fn triangle() -> i64 {
    let mut tri: Vec[Vec[i64]] = Vec.new();
    let mut i = 0;
    while i < 200 {
        let mut row: Vec[i64] = Vec.new();
        let mut j = 0;
        while j <= i {
            row.push((i * 31 + j * 17) % 100);
            j = j + 1;
        }
        tri.push(row);
        i = i + 1;
    }
    tri.len() as i64
}

fn main() {
    println(triangle());
}
";
        let l = crate::mir::lower::build_source_recording(src).unwrap_or_else(|e| panic!("{e}"));
        let v = analyze_with(&l.program, &l.tys, true).auto_par;
        let outer: Vec<&AutoParVerdict> = v
            .iter()
            .filter(|x| x.instance == "triangle" && x.span.line == 5)
            .filter(|x| matches!(x.kind, VerdictKind::Loop))
            .collect();
        assert_eq!(outer.len(), 1, "{v:#?}");
        assert_eq!(
            cost_reason(outer[0]),
            "its 200 trips run about 40000 inner trips in all, too few to pay"
        );
    }

    /// A loop inside another one whose iterations only run inner loops of
    /// known trips stays in order when one run of it makes fewer than
    /// [`SMALL_WORK`] trips: it is spawned and joined on every trip of the
    /// outer loop. Kata 73's bench builds a 20 by 20 matrix 100,000 times,
    /// its counter reset for a second loop (B-2026-11-05-10). A big inner
    /// grid still runs as tasks.
    #[test]
    fn auto_par_nested_loop_of_little_work_stays_in_order() {
        let src = "
fn build(total: i64) -> i64 {
    let mut acc = 0;
    let mut k = 0;
    while k < total {
        let mut m: Vec[Vec[i64]] = Vec.new();
        let mut i = 0;
        while i < 20 {
            let mut row: Vec[i64] = Vec.new();
            let mut j = 0;
            while j < 20 {
                row.push(1 + (i * 31 + j * 17 + k) % 9);
                j = j + 1;
            }
            m.push(row);
            i = i + 1;
        }
        i = 0;
        while i < 20 {
            acc = acc + m[i].len() as i64;
            i = i + 1;
        }
        k = k + 1;
    }
    acc
}

fn big(total: i64) -> i64 {
    let mut acc = 0;
    let mut k = 0;
    while k < total {
        let mut m: Vec[Vec[i64]] = Vec.new();
        let mut i = 0;
        while i < 1000 {
            let mut row: Vec[i64] = Vec.new();
            let mut j = 0;
            while j < 1000 {
                row.push(i * j + k);
                j = j + 1;
            }
            m.push(row);
            i = i + 1;
        }
        acc = acc + m.len() as i64;
        k = k + 1;
    }
    acc
}

fn main() {
    println(build(3));
    println(big(2));
}
";
        let l = crate::mir::lower::build_source_recording(src).unwrap_or_else(|e| panic!("{e}"));
        let v = analyze_with(&l.program, &l.tys, true).auto_par;
        // Each function's `while i < ..` loop, the one inside `while k`.
        let at = |name: &str, line: usize| -> Vec<&AutoParVerdict> {
            v.iter()
                .filter(|x| x.instance == name && x.span.line == line)
                .filter(|x| matches!(x.kind, VerdictKind::Loop))
                .collect()
        };
        let small = at("build", 8);
        assert_eq!(small.len(), 1, "{v:#?}");
        assert_eq!(
            cost_reason(small[0]),
            "its 20 trips run about 400 inner trips each time, inside a loop, too few to pay"
        );
        let big = at("big", 34);
        assert_eq!(big.len(), 1, "{v:#?}");
        assert!(big[0].verdict.is_ok(), "{v:#?}");
    }

    /// The pins of the review thread's ruling: a group in a function
    /// called from a loop (kata 165's shape), in a recursive function
    /// (kata 222's), or inside a loop of its own function stays in order,
    /// however much work its statements do.
    #[test]
    fn auto_par_statements_in_hot_code_stay_in_order() {
        let v = written(&format!(
            "{WORK}
fn compare(v: ref Vec[i64]) -> i64 {{
    let mut a = 0;
    let mut b = 0;
    par {{
        a = work(v);
        b = work(v);
    }}
    a - b
}}

fn count(v: ref Vec[i64], n: i64) -> i64 {{
    if n == 0 {{
        return 0;
    }}
    let mut a = 0;
    let mut b = 0;
    par {{
        a = work(v);
        b = work(v);
    }}
    a + b + count(v, n - 1)
}}

fn looped(v: ref Vec[i64]) -> i64 {{
    let mut t = 0;
    for i in 0..3 {{
        let mut a = 0;
        let mut b = 0;
        par {{
            a = work(v);
            b = work(v);
        }}
        t = t + a + b + i;
    }}
    t
}}

fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    let mut s = 0;
    for i in 0..1000 {{
        s = s + compare(v);
    }}
    println(s);
    println(count(v, 5));
    println(looped(v));
}}
"
        ));
        assert_eq!(
            cost_reason(only(&v, "compare")),
            "compare is recursive or reached from a loop"
        );
        assert_eq!(
            cost_reason(only(&v, "count")),
            "count is recursive or reached from a loop"
        );
        assert_eq!(cost_reason(only(&v, "looped")), "it is inside a loop");
    }

    /// A statement that uses what an earlier statement binds keeps its
    /// order, which a written `par {}` cannot even express (resolution
    /// refuses the read); the statements before it can still pair up.
    #[test]
    fn auto_par_statement_reading_an_earlier_binding_stays_after_it() {
        let src = format!(
            "{WORK}
fn main() {{
    let v: Vec[i64] = vec![1, 2, 3];
    let w: Vec[i64] = vec![4, 5];
    let a = work(v);
    let b = work(w);
    let c = a + work(v);
    println(f\"{{a}} {{b}} {{c}}\");
}}
"
        );
        let v = by_lines(&src, "main", ParKind::Block, &[12..=12, 13..=13, 14..=14]);
        assert_eq!(groups(&v), [vec![0, 1]], "{v:#?}");
        assert_eq!(v.verdict, Ok(Vec::new()));
        let v = by_lines(&src, "main", ParKind::Block, &[12..=12, 14..=14]);
        match &v.verdict {
            Err(Refusal::Dependence {
                first: 0,
                second: 1,
                local,
            }) => assert_eq!(local, "a"),
            other => panic!("{other:?}"),
        }
    }

    /// A push onto a `Vec` local the body uses for nothing else is a push
    /// reduction; reading it too (`parts.len()`) orders the iterations. An
    /// accumulator written at several sites of one operator is a reduction
    /// at each; mixing `*` and `+` on it is not.
    #[test]
    fn auto_par_push_and_multi_site_reductions() {
        let v = written(
            "fn collect() -> i64 {
    let mut parts: Vec[i64] = Vec.new();
    par for i in 0..10 {
        if i % 2 == 0 {
            parts.push(i * i);
        }
    }
    parts.len()
}

fn peeks() -> i64 {
    let mut parts: Vec[i64] = Vec.new();
    par for i in 0..10 {
        parts.push(i + parts.len());
    }
    parts.len()
}

fn arms() -> i64 {
    let mut sink = 0;
    par for i in 0..10 {
        if i % 3 == 0 {
            sink = sink + i;
        } else {
            sink += 1;
        }
    }
    sink
}

fn mixed() -> i64 {
    let mut m = 1;
    par for i in 0..10 {
        if i % 2 == 0 {
            m = m * 2;
        } else {
            m = m + 1;
        }
    }
    m
}

fn main() {
    println(collect() + peeks() + arms() + mixed());
}
",
        );
        let r = only(&v, "collect")
            .verdict
            .as_ref()
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.iter().map(|x| x.op).collect::<Vec<_>>(), [ReduceOp::Push]);
        assert_eq!(r[0].span.line, 5);
        let r = only(&v, "arms")
            .verdict
            .as_ref()
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            r.iter().map(|x| (x.op, x.span.line)).collect::<Vec<_>>(),
            [
                (ReduceOp::Op(BinOp::Add), 23),
                (ReduceOp::Op(BinOp::Add), 25)
            ]
        );
        for name in ["peeks", "mixed"] {
            match &only(&v, name).verdict {
                Err(Refusal::Conflict(c)) => assert_eq!(c.branches, (0, 0), "{name}"),
                other => panic!("{name}: {other:?}"),
            }
        }
    }
}
