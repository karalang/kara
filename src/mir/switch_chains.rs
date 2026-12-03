//! One `switchInt` for a `match` on an enum's variants.
//!
//! The builder lowers a `match` arm by arm, and an or-pattern alternative
//! by alternative: each test reads the discriminant again and tests one
//! value, falling through to the next test. So
//!
//! ```text
//!   match op { A => .., B => .., C | D | E => .., _ => .. }
//! ```
//!
//! reaches LLVM as a chain of one-value switches. LLVM folds such a chain
//! into one `switch` only in part: an or-pattern's adjacent values become
//! a range compare first, which the fold no longer sees through, and the
//! few tests above it become a compare tree under the jump-table floor
//! (rv32's `execute` tested its first four ops one by one, then two ranges,
//! and only then jumped through a table: B-2026-12-03-13). This pass hands
//! LLVM the one switch the source wrote:
//!
//! ```text
//!   A: ..; a = discriminant(P); switchInt(copy a) -> [vs.., otherwise: B]
//!   B: b = discriminant(P); switchInt(copy b) -> [ws.., otherwise: C]
//! ```
//!
//! with `B` reached only from `A`'s `otherwise` and `b` mentioned nowhere
//! else, becomes `A: ..; switchInt(copy a) -> [vs.., ws'.., otherwise: C]`,
//! where `ws'` drops a value `vs` already tests (`A` decides it first, as
//! it did). `B` is left unreachable. Nothing runs between the two reads of
//! `P`, so they read the same discriminant.

use super::rc_pairs::{predecessors, statement_mentions, terminator_mentions};
use super::syntax::*;

/// The discriminant test that ends `bb`: the local the switch reads, the
/// place whose discriminant it holds, assigned by `bb`'s last statement.
fn discriminant_test(bb: &BasicBlockData) -> Option<(Local, &Place)> {
    let TerminatorKind::SwitchInt {
        discr: Operand::Copy(d) | Operand::Move(d),
        ..
    } = &bb.terminator.kind
    else {
        return None;
    };
    if !d.projection.is_empty() {
        return None;
    }
    match &bb.statements.last()?.kind {
        StatementKind::Assign(l, Rvalue::Discriminant(p))
            if l.projection.is_empty() && l.local == d.local =>
        {
            Some((d.local, p))
        }
        _ => None,
    }
}

/// Fuses each chain of discriminant tests of one place into its head.
pub fn fuse_discriminant_switches(body: &mut Body) {
    let mut preds = predecessors(body);
    let n = body.blocks.len();
    let mut dead = vec![false; n];
    for a in 0..n {
        if dead[a] {
            continue;
        }
        loop {
            let Some((_, place)) = discriminant_test(&body.blocks[a]) else {
                break;
            };
            let place = place.clone();
            let TerminatorKind::SwitchInt { targets, .. } = &body.blocks[a].terminator.kind else {
                unreachable!()
            };
            let b = targets.otherwise.index();
            if b == a || dead[b] || preds[b].len() != 1 || preds[b][0] != a {
                break;
            }
            // `a` reaches `b` once, by its `otherwise` alone.
            if targets.values.iter().any(|(_, t)| t.index() == b) {
                break;
            }
            let bd = &body.blocks[b];
            if bd.statements.len() != 1 {
                break;
            }
            let Some((lb, pb)) = discriminant_test(bd) else {
                break;
            };
            if *pb != place {
                break;
            }
            let elsewhere = body.blocks.iter().enumerate().any(|(i, blk)| {
                i != b
                    && (blk
                        .statements
                        .iter()
                        .any(|s| statement_mentions(&s.kind, lb))
                        || terminator_mentions(&blk.terminator.kind, lb))
            });
            if elsewhere {
                break;
            }
            let TerminatorKind::SwitchInt { targets: tb, .. } = &bd.terminator.kind else {
                unreachable!()
            };
            let tb = tb.clone();
            let TerminatorKind::SwitchInt { targets, .. } = &mut body.blocks[a].terminator.kind
            else {
                unreachable!()
            };
            for &(v, t) in &tb.values {
                if !targets.values.iter().any(|(w, _)| *w == v) {
                    targets.values.push((v, t));
                }
            }
            targets.otherwise = tb.otherwise;
            // `b`'s edges are `a`'s now.
            for t in tb.all_targets() {
                for p in &mut preds[t.index()] {
                    if *p == b {
                        *p = a;
                    }
                }
            }
            dead[b] = true;
            body.blocks[b].statements.clear();
            body.blocks[b].terminator.kind = TerminatorKind::Unreachable;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::mir::lower::build_sequential_source;
    use crate::mir::lower::tests::run_source;
    use crate::mir::{Rvalue, StatementKind, TerminatorKind};

    /// The most values one discriminant switch in `f` tests.
    fn widest(src: &str, f: &str) -> usize {
        let l = build_sequential_source(src).unwrap_or_else(|e| panic!("{e}"));
        let body = l
            .program
            .bodies
            .values()
            .find(|b| b.instance.name == f)
            .unwrap_or_else(|| panic!("no body {f}"));
        body.blocks
            .iter()
            .filter(|b| {
                matches!(
                    b.statements.last().map(|s| &s.kind),
                    Some(StatementKind::Assign(_, Rvalue::Discriminant(_)))
                )
            })
            .filter_map(|b| match &b.terminator.kind {
                TerminatorKind::SwitchInt { targets, .. } => Some(targets.values.len()),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    const OPS: &str = "enum Op { A, B, C, D, E, F, G, H }\n\
fn exec(op: Op, x: i64) -> i64 {\n    match op {\n        Op.A => x + 1,\n        Op.B => x * 3,\n        Op.C | Op.D | Op.E => x - 7,\n        Op.F => x * 5,\n        _ => 0 - x,\n    }\n}\n\
fn main() {\n    let all = [Op.A, Op.B, Op.C, Op.D, Op.E, Op.F, Op.G, Op.H];\n    let mut s = \"\".to_string();\n    for op in all {\n        s = s + f\"{exec(op, 10)} \";\n    }\n    println(s);\n}\n";

    #[test]
    fn mir_switch_chains_fuse_a_variant_match_into_one_switch() {
        // A, B, C, D, E and F in one switch; G and H take `otherwise`.
        assert_eq!(widest(OPS, "exec"), 6);
        assert_eq!(
            run_source(OPS).unwrap(),
            ("11 30 3 3 3 50 -10 -10 \n".to_string(), Some(0))
        );
    }

    /// A guard's failure re-enters the chain at the next arm, which so has
    /// two ways in and heads a switch of its own: `[A, B]`, then `[B, C,
    /// A, D]` for the guard's failure and every value past it. `A` there
    /// is reached by no `A`, which the first switch decided.
    #[test]
    fn mir_switch_chains_stop_at_a_guard_and_keep_arm_order() {
        let src = "enum Op { A, B, C, D }\n\
fn exec(op: Op, x: i64) -> i64 {\n    match op {\n        Op.A => 1,\n        Op.B if x > 5 => 2,\n        Op.B | Op.C => 3,\n        Op.A | Op.D => 4,\n        _ => 5,\n    }\n}\n\
fn main() {\n    println(f\"{exec(Op.A, 9)} {exec(Op.B, 9)} {exec(Op.B, 1)} {exec(Op.C, 1)} {exec(Op.D, 1)}\");\n}\n";
        assert_eq!(widest(src, "exec"), 4);
        assert_eq!(
            run_source(src).unwrap(),
            ("1 2 3 3 4\n".to_string(), Some(0))
        );
    }

    /// Tests of a payload read another place and are left alone.
    #[test]
    fn mir_switch_chains_leave_payload_tests() {
        let src = "fn f(o: Option[i64]) -> i64 {\n    match o {\n        Some(1) => 10,\n        Some(2) => 20,\n        Some(_) => 30,\n        None => 40,\n    }\n}\n\
fn main() {\n    println(f\"{f(Some(1))} {f(Some(2))} {f(Some(7))} {f(None)}\");\n}\n";
        assert_eq!(
            run_source(src).unwrap(),
            ("10 20 30 40\n".to_string(), Some(0))
        );
    }
}
