//! Emit the scan proved by `mir::guarded_scan`; the checked loop and its
//! exits remain as emitted from the original MIR.

use inkwell::values::{FunctionValue, IntValue, PointerValue};
use inkwell::IntPredicate::*;

use super::{Cx, R};
use crate::mir::guarded_scan::Scan;
use crate::mir::{Operand, Place};

fn e<T: ToString>(err: T) -> String {
    err.to_string()
}

impl<'ctx> Cx<'ctx, '_> {
    pub(super) fn emit_guarded_scan(&mut self, f: FunctionValue<'ctx>, s: &Scan) -> R<()> {
        let prep = self.llcx.append_basic_block(f, "scan.guard");
        let start = self.llcx.append_basic_block(f, "scan.start");
        let next = self.llcx.append_basic_block(f, "scan.next");
        let compare = self.llcx.append_basic_block(f, "scan.compare");
        let tie = self.llcx.append_basic_block(f, "scan.tie");
        let order = self.llcx.append_basic_block(f, "scan.order");
        let step = self.llcx.append_basic_block(f, "scan.step");
        let done = self.llcx.append_basic_block(f, "scan.done");
        let checked = self.blocks[s.header];
        let exit = self.blocks[s.exit];
        let read = |this: &mut Self, l| this.operand_scalar(&Operand::Copy(Place::local(l)));
        let first = read(self, s.first)?.into_int_value();
        let stop = read(self, s.end)?.into_int_value();
        let vector = read(self, s.vector)?.into_pointer_value();
        let best_slot = self.place_ptr(&Place::local(s.best))?;
        let b = &self.builder;
        let above_zero = b
            .build_int_compare(SGE, first, self.i64(0), "")
            .map_err(e)?;
        let nonempty = b.build_int_compare(SLT, first, stop, "").map_err(e)?;
        let small = b
            .build_int_compare(ULE, stop, self.i64((i64::MAX / 2) as u64), "")
            .map_err(e)?;
        let ordered = b.build_and(above_zero, nonempty, "").map_err(e)?;
        let valid = b.build_and(ordered, small, "").map_err(e)?;
        b.build_conditional_branch(valid, prep, checked)
            .map_err(e)?;

        b.position_at_end(prep);
        let len = self.load_len(self.offset(vector, 8)?)?;
        let fits = b.build_int_compare(ULE, stop, len, "").map_err(e)?;
        b.build_conditional_branch(fits, start, checked)
            .map_err(e)?;

        b.position_at_end(start);
        let data = self.load_ptr(vector)?;
        let initial = self.load_scan_item(data, first)?;
        b.build_unconditional_branch(next).map_err(e)?;

        b.position_at_end(next);
        let prev = b
            .build_phi(self.llcx.i64_type(), "scan.previous")
            .map_err(e)?;
        let best = b.build_phi(self.llcx.i64_type(), "scan.best").map_err(e)?;
        let value = b.build_phi(self.llcx.i32_type(), "scan.value").map_err(e)?;
        let prev_v = prev.as_basic_value().into_int_value();
        let best_v = best.as_basic_value().into_int_value();
        let value_v = value.as_basic_value().into_int_value();
        let i = b.build_int_nsw_add(prev_v, self.i64(1), "").map_err(e)?;
        let finished = b.build_int_compare(EQ, i, stop, "").map_err(e)?;
        b.build_conditional_branch(finished, done, compare)
            .map_err(e)?;

        b.position_at_end(compare);
        let current = self.load_scan_item(data, i)?;
        let equal = b.build_int_compare(EQ, current, value_v, "").map_err(e)?;
        b.build_conditional_branch(equal, tie, order).map_err(e)?;

        // After peeling the first trip, best < i. Comparing the squared
        // distances factors out the positive i - best, so a strict win is
        // i + best < first + stop. Use differences, not sums.
        b.position_at_end(tie);
        let left = b.build_int_nsw_sub(i, first, "").map_err(e)?;
        let right = b.build_int_nsw_sub(stop, best_v, "").map_err(e)?;
        let closer = b.build_int_compare(SLT, left, right, "").map_err(e)?;
        b.build_unconditional_branch(step).map_err(e)?;

        b.position_at_end(order);
        let smaller = b.build_int_compare(SLT, current, value_v, "").map_err(e)?;
        b.build_unconditional_branch(step).map_err(e)?;

        b.position_at_end(step);
        let update = b
            .build_phi(self.llcx.bool_type(), "scan.update")
            .map_err(e)?;
        update.add_incoming(&[(&closer, tie), (&smaller, order)]);
        let update = update.as_basic_value().into_int_value();
        let best_next = b.build_select(update, i, best_v, "").map_err(e)?;
        let value_next = b.build_select(update, current, value_v, "").map_err(e)?;
        prev.add_incoming(&[(&first, start), (&i, step)]);
        best.add_incoming(&[(&first, start), (&best_next, step)]);
        value.add_incoming(&[(&initial, start), (&value_next, step)]);
        b.build_unconditional_branch(next).map_err(e)?;

        b.position_at_end(done);
        b.build_store(best_slot, best_v)
            .map_err(e)?
            .set_alignment(1)
            .map_err(e)?;
        b.build_unconditional_branch(exit).map_err(e)?;
        Ok(())
    }

    fn load_scan_item(&self, data: PointerValue<'ctx>, i: IntValue<'ctx>) -> R<IntValue<'ctx>> {
        let ty = self.llcx.i32_type();
        // Every trip is inside the guarded initialized extent of Vec[i32].
        let addr = unsafe { self.builder.build_in_bounds_gep(ty, data, &[i], "") }.map_err(e)?;
        let value = self
            .builder
            .build_load(ty, addr, "")
            .map_err(e)?
            .into_int_value();
        value
            .as_instruction()
            .expect("load emits an instruction")
            .set_alignment(1)
            .map_err(e)?;
        Ok(value)
    }
}
