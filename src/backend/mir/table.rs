//! `Map`, `Set`, `SortedMap` and `SortedSet`: their natives and their
//! drop, over the runtime's insertion-ordered tables
//! (`runtime/src/mir_map.rs`), whose order is the interpreter's: entries
//! in insertion order, or in key order for the sorted kinds.

use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::values::{BasicMetadataValueEnum, CallSiteValue, IntValue, PointerValue};
use inkwell::IntPredicate;

use super::key::KeyOp;
use super::{Cx, R};
use crate::mir::ty::{IntTy, IntrinsicTy};
use crate::mir::{Operand, Place, Ty, TyKind};

fn e<T: ToString>(x: T) -> String {
    x.to_string()
}

/// A table type's parts.
#[derive(Clone, Copy)]
pub(super) struct Table {
    pub key: Ty,
    /// The value type of a map; `None` for a set.
    pub val: Option<Ty>,
    pub sorted: bool,
    /// The entry type: `(K, V)` for a map, `K` for a set.
    pub entry: Ty,
    /// The hasher it names, when its keys are hashed by Kāra code the
    /// program records (`Some(None)` for the default hasher over a key
    /// with its own `Hash`, B-2026-10-25-31).
    pub hasher: Option<Option<Ty>>,
}

/// Where a sorted table's scalar key is or would go, and whether the
/// table is still its dense array: what [`Cx::dense_search`] hands an
/// insert or removal that follows it, so neither searches again
/// (B-2026-12-12-2).
type DensePlace<'ctx> = Option<(IntValue<'ctx>, IntValue<'ctx>)>;

/// A search's hash and whether it computed one: a small table scanned
/// in line did not, and an insert that follows hashes then
/// (B-2026-12-12-1).
type Hash<'ctx> = Option<(IntValue<'ctx>, IntValue<'ctx>)>;

impl<'ctx> Cx<'ctx, '_> {
    /// The parts of the table type `ty` (through references), if it is one.
    pub(super) fn table_of(&self, mut ty: Ty) -> Option<Table> {
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ty) {
            ty = i;
        }
        let (key, val, sorted) = match self.tys.kind(ty) {
            TyKind::Intrinsic(IntrinsicTy::Map(k, v)) => (k, Some(v), false),
            TyKind::Intrinsic(IntrinsicTy::SortedMap(k, v)) => (k, Some(v), true),
            TyKind::Intrinsic(IntrinsicTy::Set(k)) => (k, None, false),
            TyKind::Intrinsic(IntrinsicTy::SortedSet(k)) => (k, None, true),
            _ => return None,
        };
        let entry = match val {
            Some(v) => self.tys.intern(TyKind::Tuple(vec![key, v])),
            None => key,
        };
        let hasher = Some(self.tys.hasher(ty))
            .filter(|&h| self.program.table_hashes.contains_key(&(key, h)));
        Some(Table {
            key,
            val,
            sorted,
            entry,
            hasher,
        })
    }

    pub(super) fn val_off(&self, t: Table) -> R<u64> {
        match t.val {
            Some(_) => self.field_offset(t.entry, None, 1),
            None => Ok(0),
        }
    }

    /// Writes a reference to the stored value at `v` into `d`: its address,
    /// or for a `dyn` value its pair, which is what a `ref dyn` is
    /// (B-2026-10-29-30).
    fn lend_value(
        &mut self,
        d: PointerValue<'ctx>,
        v: PointerValue<'ctx>,
        t: Table,
        rty: Ty,
    ) -> R<()> {
        // A value that is a reference is lent as itself (a borrow of a
        // borrow is the borrow, B-2026-11-02-38), and so is a view, which is
        // its own header: `m[k]` on a `Map[char, Str]` (B-2026-11-18-61);
        // a `mut ref` to a view is its address (kata 1258).
        self.store_ref_as(d, v, t.val.unwrap_or(t.key), rty)
    }

    pub(super) fn mrt_ptr(
        &self,
        name: &str,
        args: &[BasicMetadataValueEnum<'ctx>],
    ) -> R<PointerValue<'ctx>> {
        let tys = self.arg_tys(args);
        let f = self.extern_fn(
            &format!("karac_mir_{name}"),
            self.ptr_ty().fn_type(&tys, false),
        );
        let v = self.builder.build_call(f, args, "").map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_pointer_value())
    }

    pub(super) fn mrt_i64(
        &self,
        name: &str,
        args: &[BasicMetadataValueEnum<'ctx>],
    ) -> R<IntValue<'ctx>> {
        let tys = self.arg_tys(args);
        let f = self.extern_fn(
            &format!("karac_mir_{name}"),
            self.llcx.i64_type().fn_type(&tys, false),
        );
        let v = self.builder.build_call(f, args, "").map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_int_value())
    }

    /// The hash of the key at `p` in the table `t`: by glue that runs the
    /// program's code when its hashing does, called as any function is.
    fn table_hash(&mut self, p: PointerValue<'ctx>, t: Table) -> R<IntValue<'ctx>> {
        let Some(h) = t.hasher else {
            return self.hash_call(p, t.key);
        };
        let f = self.key_fn(KeyOp::UserHash(h), t.key);
        let v = self.builder.build_call(f, &[p.into()], "").map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_int_value())
    }

    /// The `hash`, `eq` and `cmp` glue pointers a table of `t` searches
    /// with: `cmp` alone for a sorted one, `hash` and `eq` otherwise.
    fn glue_ptrs(&mut self, t: Table) -> [PointerValue<'ctx>; 3] {
        let null = self.ptr_ty().const_null();
        let ptr = |f: inkwell::values::FunctionValue<'ctx>| f.as_global_value().as_pointer_value();
        if t.sorted {
            // A scalar key's order is the runtime's own, which a table
            // recognizes by its address and compares in place rather than
            // calling (B-2026-11-24-41 for `i64`; every scalar width
            // since the collection-op profile found an `i32` key through
            // its glue ~1.5x slower on entry alone).
            if self.own_order(t.key) == KeyOp::Cmp {
                if let Some(name) = self.scalar_cmp(t.key) {
                    let p = self.ptr_ty();
                    let ft = self.llcx.i32_type().fn_type(&[p.into(), p.into()], false);
                    let f = self.extern_fn(name, ft);
                    return [null, null, ptr(f)];
                }
            }
            // So is a tuple of two or three `i64`s laid out one after
            // another, compared in place lexicographically, as its derived
            // order is; through its glue every step of a search was a call
            // (B-2026-12-02-214).
            if let Some(name) = self.i64s_cmp(t.key) {
                let p = self.ptr_ty();
                let ft = self.llcx.i32_type().fn_type(&[p.into(), p.into()], false);
                let f = self.extern_fn(name, ft);
                return [null, null, ptr(f)];
            }
            [null, null, ptr(self.key_fn(self.own_order(t.key), t.key))]
        } else {
            let hash = match t.hasher {
                Some(h) => KeyOp::UserHash(h),
                None => KeyOp::Hash,
            };
            [
                ptr(self.key_fn(hash, t.key)),
                ptr(self.key_fn(KeyOp::Eq, t.key)),
                null,
            ]
        }
    }

    /// The runtime's in-place order for a scalar key
    /// (`karac_mir_cmp_i32` and kin), if `key` is one: an integer of at
    /// most 64 bits, a `char` (a `u32`), or a `bool` (a `u8`).
    fn scalar_cmp(&self, key: Ty) -> Option<&'static str> {
        Some(match self.tys.kind(key) {
            TyKind::Bool => "karac_mir_cmp_u8",
            TyKind::Char => "karac_mir_cmp_u32",
            TyKind::Int(it) => match (it.bits(), it.signed()) {
                (8, true) => "karac_mir_cmp_i8",
                (16, true) => "karac_mir_cmp_i16",
                (32, true) => "karac_mir_cmp_i32",
                (64, true) => "karac_mir_cmp_i64",
                (8, false) => "karac_mir_cmp_u8",
                (16, false) => "karac_mir_cmp_u16",
                (32, false) => "karac_mir_cmp_u32",
                (64, false) => "karac_mir_cmp_u64",
                _ => return None,
            },
            _ => return None,
        })
    }

    /// A scalar key's width and signedness, as the runtime's
    /// `cmp_scalar` reads them: `(bytes, signed)`.
    fn scalar_shape(&self, key: Ty) -> Option<(u32, bool)> {
        Some(match self.tys.kind(key) {
            TyKind::Bool => (1, false),
            TyKind::Char => (4, false),
            TyKind::Int(it) if it.bits() <= 64 => (it.bits() / 8, it.signed()),
            _ => return None,
        })
    }

    /// The scalar key at `p` widened to an order-preserving `i64`, as
    /// the runtime's `scalar_key` widens it (a `u64` flips its top bit).
    fn load_scalar_key(
        &self,
        p: PointerValue<'ctx>,
        bytes: u32,
        signed: bool,
    ) -> R<IntValue<'ctx>> {
        let it = self.int_ty(bytes * 8);
        let v = self
            .builder
            .build_load(it, p, "")
            .map_err(e)?
            .into_int_value();
        let i64t = self.llcx.i64_type();
        let v = if bytes == 8 {
            v
        } else if signed {
            self.builder.build_int_s_extend(v, i64t, "").map_err(e)?
        } else {
            self.builder.build_int_z_extend(v, i64t, "").map_err(e)?
        };
        if bytes == 8 && !signed {
            self.builder
                .build_xor(v, i64t.const_int(1 << 63, false), "")
                .map_err(e)
        } else {
            Ok(v)
        }
    }

    /// The entry for the scalar `key` in the sorted table `h`, bisected
    /// here over its dense array, or null where there is none, with the
    /// place the key is or would go and whether the table is still its
    /// dense array (the place is undefined where it is not): `None`
    /// where the key is not a scalar with its own order, and the
    /// runtime must search. A sorted table's entries are contiguous and
    /// hole-free, so the array is the search space (the collection-op
    /// profile: a runtime call per lookup, entry, first and last was
    /// the remaining ~2.3x against `BTreeMap` at dense sizes, where the
    /// tree layout was already 1.22x; insert and remove then paid the
    /// runtime call and a second search, B-2026-12-12-2).
    fn dense_search(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
    ) -> R<Option<(PointerValue<'ctx>, IntValue<'ctx>, IntValue<'ctx>)>> {
        let Some((bytes, signed)) = self.scalar_shape(t.key) else {
            return Ok(None);
        };
        if self.own_order(t.key) != KeyOp::Cmp {
            return Ok(None);
        }
        let f = self.cur_fn()?;
        let (dense, tree, done) = (
            self.llcx.append_basic_block(f, "sorted.dense"),
            self.llcx.append_basic_block(f, "sorted.tree"),
            self.llcx.append_basic_block(f, "sorted.found"),
        );
        // A table never inserted into has no header yet: the runtime
        // answers null for it, as for a tree.
        let head = self.llcx.append_basic_block(f, "sorted.head");
        let live = self.builder.build_is_not_null(h, "").map_err(e)?;
        self.builder
            .build_conditional_branch(live, head, tree)
            .map_err(e)?;
        self.builder.position_at_end(head);
        let buf = self.map_ptr_word(h, 0)?;
        let array = self.builder.build_is_not_null(buf, "").map_err(e)?;
        self.builder
            .build_conditional_branch(array, dense, tree)
            .map_err(e)?;
        // The tree: the runtime searches it, as before.
        self.builder.position_at_end(tree);
        let [hf, ef, cf] = self.glue_ptrs(t);
        let args: [BasicMetadataValueEnum<'ctx>; 5] =
            [h.into(), key.into(), hf.into(), ef.into(), cf.into()];
        let tys = self.arg_tys(&args);
        let rf = self.extern_fn("karac_mir_map_lookup", self.ptr_ty().fn_type(&tys, false));
        let call = self.builder.build_call(rf, &args, "").map_err(e)?;
        if self.plain_key(t.key) && t.hasher.is_none() {
            self.read_only(call);
        }
        let far = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        self.builder.build_unconditional_branch(done).map_err(e)?;
        // The dense array: bisect it here.
        self.builder.position_at_end(dense);
        let want = self.load_scalar_key(key, bytes, signed)?;
        let es = self.map_word(h, 1)?;
        let n = self.map_word(h, 2)?;
        let (head, body, miss) = (
            self.llcx.append_basic_block(f, "sorted.bisect"),
            self.llcx.append_basic_block(f, "sorted.step"),
            self.llcx.append_basic_block(f, "sorted.miss"),
        );
        self.builder.build_unconditional_branch(head).map_err(e)?;
        self.builder.position_at_end(head);
        let lo = self
            .builder
            .build_phi(self.llcx.i64_type(), "")
            .map_err(e)?;
        let hi = self
            .builder
            .build_phi(self.llcx.i64_type(), "")
            .map_err(e)?;
        lo.add_incoming(&[(&self.i64(0), dense)]);
        hi.add_incoming(&[(&n, dense)]);
        let (lo_v, hi_v) = (
            lo.as_basic_value().into_int_value(),
            hi.as_basic_value().into_int_value(),
        );
        let live = self
            .builder
            .build_int_compare(IntPredicate::ULT, lo_v, hi_v, "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(live, body, miss)
            .map_err(e)?;
        self.builder.position_at_end(body);
        let span = self.builder.build_int_sub(hi_v, lo_v, "").map_err(e)?;
        let half = self
            .builder
            .build_right_shift(span, self.i64(1), false, "")
            .map_err(e)?;
        let mid = self.builder.build_int_add(lo_v, half, "").map_err(e)?;
        let off = self.builder.build_int_mul(mid, es, "").map_err(e)?;
        // SAFETY of the pointer: `mid` is below the slot count.
        let at = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "")
        }
        .map_err(e)?;
        let got = self.load_scalar_key(at, bytes, signed)?;
        let less = self
            .builder
            .build_int_compare(IntPredicate::SLT, got, want, "")
            .map_err(e)?;
        let next = self
            .builder
            .build_int_add(mid, self.i64(1), "")
            .map_err(e)?;
        let lo_next = self.builder.build_select(less, next, lo_v, "").map_err(e)?;
        let hi_next = self.builder.build_select(less, hi_v, mid, "").map_err(e)?;
        lo.add_incoming(&[(&lo_next.into_int_value(), body)]);
        hi.add_incoming(&[(&hi_next.into_int_value(), body)]);
        self.builder.build_unconditional_branch(head).map_err(e)?;
        self.builder.position_at_end(miss);
        // `lo` is where the key would go: the entry there, if it is the
        // key's, else null.
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::ULT, lo_v, n, "")
            .map_err(e)?;
        let (check, out) = (
            self.llcx.append_basic_block(f, "sorted.check"),
            self.llcx.append_basic_block(f, "sorted.out"),
        );
        self.builder
            .build_conditional_branch(in_range, check, out)
            .map_err(e)?;
        self.builder.position_at_end(check);
        let off = self.builder.build_int_mul(lo_v, es, "").map_err(e)?;
        // SAFETY of the pointer: `lo` is below the slot count here.
        let at = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "")
        }
        .map_err(e)?;
        let got = self.load_scalar_key(at, bytes, signed)?;
        let same = self
            .builder
            .build_int_compare(IntPredicate::EQ, got, want, "")
            .map_err(e)?;
        let null = self.ptr_ty().const_null();
        let near = self.builder.build_select(same, at, null, "").map_err(e)?;
        self.builder.build_unconditional_branch(out).map_err(e)?;
        self.builder.position_at_end(out);
        let near_phi = self.builder.build_phi(self.ptr_ty(), "").map_err(e)?;
        near_phi.add_incoming(&[(&null, miss), (&near.into_pointer_value(), check)]);
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.ptr_ty(), "").map_err(e)?;
        phi.add_incoming(&[
            (&far, tree),
            (&near_phi.as_basic_value().into_pointer_value(), out),
        ]);
        let place = self
            .builder
            .build_phi(self.llcx.i64_type(), "")
            .map_err(e)?;
        place.add_incoming(&[(&self.llcx.i64_type().get_undef(), tree), (&lo_v, out)]);
        let dense_flag = self
            .builder
            .build_phi(self.llcx.bool_type(), "")
            .map_err(e)?;
        dense_flag.add_incoming(&[
            (&self.llcx.bool_type().const_zero(), tree),
            (&self.llcx.bool_type().const_all_ones(), out),
        ]);
        Ok(Some((
            phi.as_basic_value().into_pointer_value(),
            place.as_basic_value().into_int_value(),
            dense_flag.as_basic_value().into_int_value(),
        )))
    }

    /// The runtime's in-place order for a key of two or three `i64`s at
    /// offsets 0, 8 and 16 (`karac_mir_cmp_i64x2` / `x3`), if `key` is one.
    fn i64s_cmp(&self, key: Ty) -> Option<&'static str> {
        let TyKind::Tuple(ts) = self.tys.kind(key) else {
            return None;
        };
        let name = match ts.len() {
            2 => "karac_mir_cmp_i64x2",
            3 => "karac_mir_cmp_i64x3",
            _ => return None,
        };
        let laid = ts.iter().enumerate().all(|(i, &t)| {
            matches!(self.tys.kind(t), TyKind::Int(IntTy::I64))
                && crate::mir::layout::field_offset(self.tys, key, None, i as u32)
                    == Some(8 * i as u64)
        });
        (laid && self.own_order(key) == KeyOp::Cmp).then_some(name)
    }

    /// Word `k` of the table header at `h` (`runtime/src/mir_map.rs`'s
    /// `MirMap`: `buf`, `entry_size`, `slots`, `holes`, `cells`,
    /// `ncells`), a count widened to `i64`.
    fn map_word(&self, h: PointerValue<'ctx>, k: u64) -> R<IntValue<'ctx>> {
        let (w, it) = self.map_word_ty();
        let p = self.offset(h, k * w)?;
        let v = self.builder.build_load(it, p, "").map_err(e)?;
        self.builder
            .build_int_z_extend_or_bit_cast(v.into_int_value(), self.llcx.i64_type(), "")
            .map_err(e)
    }

    /// Word `k` of the table header at `h`, a pointer.
    fn map_ptr_word(&self, h: PointerValue<'ctx>, k: u64) -> R<PointerValue<'ctx>> {
        let (w, _) = self.map_word_ty();
        self.load_ptr(self.offset(h, k * w)?)
    }

    /// The width in bytes of a table header's words, and its integer type.
    fn map_word_ty(&self) -> (u64, inkwell::types::IntType<'ctx>) {
        if crate::target::active_target_is_wasm() {
            (4, self.llcx.i32_type())
        } else {
            (8, self.llcx.i64_type())
        }
    }

    /// The number of entries in the table `h` (null for none yet).
    pub(super) fn table_len(&self, h: PointerValue<'ctx>) -> R<IntValue<'ctx>> {
        let i64t = self.llcx.i64_type();
        let f = self.cur_fn()?;
        let here = self.builder.get_insert_block().ok_or("no block")?;
        let (live, done) = (
            self.llcx.append_basic_block(f, "len.live"),
            self.llcx.append_basic_block(f, "len"),
        );
        let null = self.builder.build_is_null(h, "").map_err(e)?;
        self.builder
            .build_conditional_branch(null, done, live)
            .map_err(e)?;
        self.builder.position_at_end(live);
        let slots = self.map_word(h, 2)?;
        let holes = self.map_word(h, 3)?;
        let n = self.builder.build_int_sub(slots, holes, "").map_err(e)?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(i64t, "").map_err(e)?;
        phi.add_incoming(&[(&i64t.const_zero(), here), (&n, live)]);
        Ok(phi.as_basic_value().into_int_value())
    }

    /// Whether a key of type `ty` is probed in line: an integer, `char`
    /// or `bool`, whose equality is its bits'.
    fn probe_in_line(&self, ty: Ty) -> bool {
        matches!(
            self.tys.kind(ty),
            TyKind::Bool | TyKind::Char | TyKind::Int(_)
        )
    }

    /// Where the entry whose key equals `key` is in the table `h`, or
    /// null; and for a hashed table the key's hash, for an `insert` that
    /// follows. A scalar key is probed in line, over the runtime's index
    /// (`MirMap::find_slot`); any other searches in the runtime, which
    /// hands back the entry rather than its index.
    fn lookup(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
    ) -> R<(PointerValue<'ctx>, Hash<'ctx>)> {
        self.lookup_cell(h, key, t).map(|(at, hv, _, _)| (at, hv))
    }

    /// [`Self::lookup`], with the dense place an insert that follows
    /// shifts at, where the search found one.
    fn lookup_place(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
    ) -> R<(PointerValue<'ctx>, Hash<'ctx>, DensePlace<'ctx>)> {
        self.lookup_cell(h, key, t)
            .map(|(at, hv, _, place)| (at, hv, place))
    }

    /// [`Self::lookup`], with the index cell an in-line probe found the
    /// entry in (`None` where the runtime searched): a removal then frees
    /// that cell without probing for it again (B-2026-11-17-134); and a
    /// sorted scalar key's dense place, for the same reason.
    #[allow(clippy::type_complexity)]
    fn lookup_cell(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
    ) -> R<(
        PointerValue<'ctx>,
        Hash<'ctx>,
        Option<IntValue<'ctx>>,
        DensePlace<'ctx>,
    )> {
        if t.sorted {
            if let Some((at, place, dense)) = self.dense_search(h, key, t)? {
                return Ok((at, None, None, Some((place, dense))));
            }
        }
        let [hf, ef, cf] = self.glue_ptrs(t);
        let (args, hv): (Vec<BasicMetadataValueEnum<'ctx>>, _) = if t.sorted {
            (
                vec![h.into(), key.into(), hf.into(), ef.into(), cf.into()],
                None,
            )
        } else {
            if self.probe_in_line(t.key) && t.hasher.is_none() {
                let (at, hv, cell) = self.lookup_small_or_probe(h, key, t)?;
                return Ok((at, Some(hv), Some(cell), None));
            }
            let hv = self.table_hash(key, t)?;
            (
                vec![h.into(), key.into(), hv.into(), ef.into()],
                Some((hv, self.i64(1))),
            )
        };
        let name = if t.sorted {
            "karac_mir_map_lookup"
        } else {
            "karac_mir_map_lookup_hv"
        };
        let tys = self.arg_tys(&args);
        let f = self.extern_fn(name, self.ptr_ty().fn_type(&tys, false));
        let call = self.builder.build_call(f, &args, "").map_err(e)?;
        // A search with glue that runs no user code only reads, so the
        // key's slot and the table's handle are not reloaded after it.
        if self.plain_key(t.key) && t.hasher.is_none() {
            self.read_only(call);
        }
        let at = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        Ok((at, hv, None, None))
    }

    /// The grouped probe of `MirMap::find_slot` for the scalar `key` (hash
    /// `hv`) in the hashed table `h`: where its entry is, or null. The index
    /// is control bytes (the top seven bits of a live slot's hash) read
    /// eight at a time as a word, then 4-byte slots; a slot and its entry
    /// are read only where a byte matches the key's tag, and a group with
    /// an empty byte ends the probe (B-2026-11-08-8). With the entry, the
    /// index cell it was found in (undefined on a miss).
    fn probe(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        hv: IntValue<'ctx>,
        t: Table,
    ) -> R<(PointerValue<'ctx>, IntValue<'ctx>)> {
        const LSB: u64 = 0x0101_0101_0101_0101;
        const MSB: u64 = 0x8080_8080_8080_8080;
        let i64t = self.llcx.i64_type();
        let f = self.cur_fn()?;
        let block = |name| self.llcx.append_basic_block(f, name);
        let (hdr, start, head, cand, next, after, step, miss, done) = (
            block("probe.live"),
            block("probe.start"),
            block("probe"),
            block("probe.key"),
            block("probe.next"),
            block("probe.empty"),
            block("probe.step"),
            block("probe.miss"),
            block("probe.done"),
        );
        let b = &self.builder;
        let null = b.build_is_null(h, "").map_err(e)?;
        b.build_conditional_branch(null, miss, hdr).map_err(e)?;
        b.position_at_end(hdr);
        let n = self.map_word(h, 5)?;
        let empty = self.is_zero(n)?;
        let b = &self.builder;
        b.build_conditional_branch(empty, miss, start).map_err(e)?;
        b.position_at_end(start);
        let ctrl = self.map_ptr_word(h, 4)?;
        let buf = self.map_ptr_word(h, 0)?;
        // The entry's size is the type's: no load of the header's word.
        let es = self.i64(self.layout(t.entry)?.size.max(1));
        let b = &self.builder;
        let mask = b.build_int_sub(n, self.i64(1), "").map_err(e)?;
        let mixed = b
            .build_int_mul(hv, self.i64(0x9E37_79B9_7F4A_7C15), "")
            .map_err(e)?;
        let mixed = b
            .build_right_shift(mixed, self.i64(32), false, "")
            .map_err(e)?;
        let home = b.build_and(mixed, mask, "").map_err(e)?;
        let tag = b
            .build_right_shift(hv, self.i64(57), false, "")
            .map_err(e)?;
        let tags = b.build_int_mul(tag, self.i64(LSB), "").map_err(e)?;
        let slots_at = b.build_int_add(n, self.i64(8), "").map_err(e)?;
        // SAFETY of the pointer: the slots follow the `ncells + 8` control
        // bytes in the index's block.
        let slots = unsafe { b.build_in_bounds_gep(self.llcx.i8_type(), ctrl, &[slots_at], "") }
            .map_err(e)?;
        let want = self.load(key, t.key)?.into_int_value();
        let cttz = inkwell::intrinsics::Intrinsic::find("llvm.cttz")
            .ok_or("no intrinsic llvm.cttz")?
            .get_declaration(&self.module, &[i64t.into()])
            .ok_or("llvm.cttz has no declaration")?;
        let b = &self.builder;
        b.build_unconditional_branch(head).map_err(e)?;
        // head: the group at `pos`, and the bytes in it that match the tag.
        b.position_at_end(head);
        let pos = b.build_phi(i64t, "").map_err(e)?;
        let stride = b.build_phi(i64t, "").map_err(e)?;
        let posv = pos.as_basic_value().into_int_value();
        let stridev = stride.as_basic_value().into_int_value();
        // SAFETY of the read: the control bytes run 8 past the last cell.
        let gp =
            unsafe { b.build_in_bounds_gep(self.llcx.i8_type(), ctrl, &[posv], "") }.map_err(e)?;
        let g = b.build_load(i64t, gp, "").map_err(e)?.into_int_value();
        g.as_instruction()
            .ok_or("a load")?
            .set_alignment(1)
            .map_err(e)?;
        let x = b.build_xor(g, tags, "").map_err(e)?;
        let lo = b.build_int_sub(x, self.i64(LSB), "").map_err(e)?;
        let nx = b.build_not(x, "").map_err(e)?;
        let m0 = b.build_and(lo, nx, "").map_err(e)?;
        let m0 = b.build_and(m0, self.i64(MSB), "").map_err(e)?;
        let any = b
            .build_int_compare(IntPredicate::NE, m0, self.i64(0), "")
            .map_err(e)?;
        b.build_conditional_branch(any, cand, after).map_err(e)?;
        // cand: the first matching byte's slot, and its entry's key.
        b.position_at_end(cand);
        let m = b.build_phi(i64t, "").map_err(e)?;
        let mv = m.as_basic_value().into_int_value();
        let tz = b
            .build_call(
                cttz,
                &[mv.into(), self.llcx.bool_type().const_int(1, false).into()],
                "",
            )
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let byte = b.build_right_shift(tz, self.i64(3), false, "").map_err(e)?;
        let i = b.build_int_add(posv, byte, "").map_err(e)?;
        let i = b.build_and(i, mask, "").map_err(e)?;
        // SAFETY of the read: `i < ncells`.
        let sp =
            unsafe { b.build_in_bounds_gep(self.llcx.i32_type(), slots, &[i], "") }.map_err(e)?;
        let sl = b
            .build_load(self.llcx.i32_type(), sp, "")
            .map_err(e)?
            .into_int_value();
        let sl = b.build_int_z_extend(sl, i64t, "").map_err(e)?;
        let off = b.build_int_mul(sl, es, "").map_err(e)?;
        // SAFETY of the pointer: a live slot is inside `buf`.
        let at =
            unsafe { b.build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "") }.map_err(e)?;
        let got = self.load(at, t.key)?.into_int_value();
        let b = &self.builder;
        let hit = b
            .build_int_compare(IntPredicate::EQ, got, want, "")
            .map_err(e)?;
        b.build_conditional_branch(hit, done, next).map_err(e)?;
        // next: the following matching byte of the group.
        b.position_at_end(next);
        let m1 = b.build_int_sub(mv, self.i64(1), "").map_err(e)?;
        let rest = b.build_and(mv, m1, "").map_err(e)?;
        let more = b
            .build_int_compare(IntPredicate::NE, rest, self.i64(0), "")
            .map_err(e)?;
        b.build_conditional_branch(more, cand, after).map_err(e)?;
        m.add_incoming(&[(&m0, head), (&rest, next)]);
        // after: a group with an empty byte ends the probe.
        b.position_at_end(after);
        let g1 = b.build_left_shift(g, self.i64(1), "").map_err(e)?;
        let em = b.build_and(g, g1, "").map_err(e)?;
        let em = b.build_and(em, self.i64(MSB), "").map_err(e)?;
        let stop = b
            .build_int_compare(IntPredicate::NE, em, self.i64(0), "")
            .map_err(e)?;
        b.build_conditional_branch(stop, miss, step).map_err(e)?;
        b.position_at_end(step);
        let stride2 = b.build_int_add(stridev, self.i64(8), "").map_err(e)?;
        let pos2 = b.build_int_add(posv, stride2, "").map_err(e)?;
        let pos2 = b.build_and(pos2, mask, "").map_err(e)?;
        b.build_unconditional_branch(head).map_err(e)?;
        pos.add_incoming(&[(&home, start), (&pos2, step)]);
        stride.add_incoming(&[(&self.i64(0), start), (&stride2, step)]);
        b.position_at_end(miss);
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(done);
        let phi = b.build_phi(self.ptr_ty(), "").map_err(e)?;
        phi.add_incoming(&[(&at, cand), (&self.ptr_ty().const_null(), miss)]);
        let cell = b.build_phi(i64t, "").map_err(e)?;
        cell.add_incoming(&[(&i, cand), (&i64t.get_undef(), miss)]);
        Ok((
            phi.as_basic_value().into_pointer_value(),
            cell.as_basic_value().into_int_value(),
        ))
    }

    /// [`Self::probe`], but a small hole-free table is scanned in line
    /// first: at most eight entries compare directly, with no SipHash
    /// call and no index probe, which is what a per-node `Map[char, i64]`
    /// trie pays per character (B-2026-12-12-1). The hash and its
    /// validity ride along for an insert that follows: a scan computed
    /// none (`valid` 0, cell -1), and the insert hashes then.
    fn lookup_small_or_probe(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
    ) -> R<(
        PointerValue<'ctx>,
        (IntValue<'ctx>, IntValue<'ctx>),
        IntValue<'ctx>,
    )> {
        let i64t = self.llcx.i64_type();
        let f = self.cur_fn()?;
        let block = |name| self.llcx.append_basic_block(f, name);
        let (hdr, scan, head, body, hit, miss, probeb, done) = (
            block("small.live"),
            block("small.scan"),
            block("small.head"),
            block("small.step"),
            block("small.hit"),
            block("small.miss"),
            block("small.probe"),
            block("small.done"),
        );
        let b = &self.builder;
        let null = b.build_is_null(h, "").map_err(e)?;
        b.build_conditional_branch(null, miss, hdr).map_err(e)?;
        b.position_at_end(hdr);
        let slots = self.map_word(h, 2)?;
        let holes = self.map_word(h, 3)?;
        let b = &self.builder;
        let small = b
            .build_int_compare(IntPredicate::ULE, slots, self.i64(8), "")
            .map_err(e)?;
        let whole = self.is_zero(holes)?;
        let scan_it = b.build_and(small, whole, "").map_err(e)?;
        b.build_conditional_branch(scan_it, scan, probeb)
            .map_err(e)?;
        // The scan: entries are contiguous and hole-free.
        b.position_at_end(scan);
        let buf = self.map_ptr_word(h, 0)?;
        let es = self.i64(self.layout(t.entry)?.size.max(1));
        let want = self.load(key, t.key)?.into_int_value();
        let b = &self.builder;
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(head);
        let i = b.build_phi(i64t, "").map_err(e)?;
        i.add_incoming(&[(&self.i64(0), scan)]);
        let iv = i.as_basic_value().into_int_value();
        let live = b
            .build_int_compare(IntPredicate::ULT, iv, slots, "")
            .map_err(e)?;
        b.build_conditional_branch(live, body, miss).map_err(e)?;
        b.position_at_end(body);
        let off = b.build_int_mul(iv, es, "").map_err(e)?;
        // SAFETY of the pointer: `iv < slots`, a live entry in `buf`.
        let at =
            unsafe { b.build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "") }.map_err(e)?;
        let got = self.load(at, t.key)?.into_int_value();
        let b = &self.builder;
        let eq = b
            .build_int_compare(IntPredicate::EQ, got, want, "")
            .map_err(e)?;
        let next = b.build_int_add(iv, self.i64(1), "").map_err(e)?;
        b.build_conditional_branch(eq, hit, head).map_err(e)?;
        i.add_incoming(&[(&next, body)]);
        b.position_at_end(hit);
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(miss);
        b.build_unconditional_branch(done).map_err(e)?;
        // The probe, as before, for a table too big or holed to scan.
        b.position_at_end(probeb);
        let hv = self.table_hash(key, t)?;
        let (pat, cell) = self.probe(h, key, hv, t)?;
        // The probe ends in its own done block, which is the phi
        // predecessor below, not `probeb`.
        let probe_end = self.builder.get_insert_block().ok_or("no block")?;
        let b = &self.builder;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(done);
        let at_phi = b.build_phi(self.ptr_ty(), "").map_err(e)?;
        at_phi.add_incoming(&[
            (&at, hit),
            (&self.ptr_ty().const_null(), miss),
            (&pat, probe_end),
        ]);
        let hv_phi = b.build_phi(i64t, "").map_err(e)?;
        hv_phi.add_incoming(&[(&self.i64(0), hit), (&self.i64(0), miss), (&hv, probe_end)]);
        let valid_phi = b.build_phi(i64t, "").map_err(e)?;
        valid_phi.add_incoming(&[
            (&self.i64(0), hit),
            (&self.i64(0), miss),
            (&self.i64(1), probe_end),
        ]);
        let cell_phi = b.build_phi(i64t, "").map_err(e)?;
        let none = i64t.const_int(u64::MAX, false);
        cell_phi.add_incoming(&[(&none, hit), (&none, miss), (&cell, probe_end)]);
        Ok((
            at_phi.as_basic_value().into_pointer_value(),
            (
                hv_phi.as_basic_value().into_int_value(),
                valid_phi.as_basic_value().into_int_value(),
            ),
            cell_phi.as_basic_value().into_int_value(),
        ))
    }

    /// Adds the entry at `entry` to the table whose handle is at `hp`.
    fn insert_entry(
        &mut self,
        hp: PointerValue<'ctx>,
        entry: PointerValue<'ctx>,
        t: Table,
    ) -> R<()> {
        self.insert_hashed(hp, entry, t, None).map(|_| ())
    }

    /// [`Cx::insert_entry`], with the key's hash `hv` when the caller has it.
    /// A hashed table hands back where the entry now is; a sorted one, none.
    fn insert_hashed(
        &mut self,
        hp: PointerValue<'ctx>,
        entry: PointerValue<'ctx>,
        t: Table,
        hv: Hash<'ctx>,
    ) -> R<Option<PointerValue<'ctx>>> {
        let size = self.i64(self.layout(t.entry)?.size.max(1));
        if t.sorted {
            let [hf, _, cf] = self.glue_ptrs(t);
            self.mrt_i64(
                "map_insert",
                &[hp.into(), size.into(), entry.into(), hf.into(), cf.into()],
            )?;
            return Ok(None);
        }
        // A lookup that scanned a small table in line computed no hash
        // (`valid` 0): hash here, where an insert actually follows.
        let hv = match hv {
            Some((hv, valid)) => {
                let slot = self.entry_slot(8, "hash")?;
                self.store(slot, hv.into())?;
                let need = self.is_zero(valid)?;
                self.if_then(need, |cx| {
                    let hv = cx.table_hash(entry, t)?;
                    cx.store(slot, hv.into())
                })?;
                self.builder
                    .build_load(self.llcx.i64_type(), slot, "")
                    .map_err(e)?
                    .into_int_value()
            }
            None => self.table_hash(entry, t)?,
        };
        let at = self.mrt_ptr(
            "map_insert_hv",
            &[hp.into(), size.into(), entry.into(), hv.into()],
        )?;
        Ok(Some(at))
    }

    /// Stores `v` in word `k` of the table header at `h`, as
    /// [`Self::map_word`] loads it.
    fn store_map_word(&self, h: PointerValue<'ctx>, k: u64, v: IntValue<'ctx>) -> R<()> {
        let (w, it) = self.map_word_ty();
        let v = self
            .builder
            .build_int_truncate_or_bit_cast(v, it, "")
            .map_err(e)?;
        self.store(self.offset(h, k * w)?, v.into())
    }

    /// The entries a sorted table of `es`-byte entries holds as one
    /// array at most, as the runtime's `tree::dense_max` has it: past
    /// it an insert moves the table into its tree, in the runtime.
    fn dense_max(es: u64) -> u64 {
        let es = es.max(1);
        (16384 / es).max(2 * (2048 / es).clamp(8, 512))
    }

    /// Adds the entry at `tmp`, whose key a search just missed at
    /// `place`, to the sorted table at `hp` (handle `h`): shifted into
    /// its dense array here while the array has room and has not
    /// outgrown itself, else by `slow`, the runtime insert, which
    /// grows the array or moves it into a tree. Either way, where the
    /// entry now is. The runtime insert searched again and paid a call
    /// per new key at dense sizes (B-2026-12-12-2).
    fn sorted_insert(
        &mut self,
        h: PointerValue<'ctx>,
        place: DensePlace<'ctx>,
        tmp: PointerValue<'ctx>,
        t: Table,
        slow: impl FnOnce(&mut Self) -> R<PointerValue<'ctx>>,
    ) -> R<PointerValue<'ctx>> {
        let Some((place, dense)) = place.filter(|_| t.sorted) else {
            return slow(self);
        };
        let slot = self.entry_slot(8, "inserted")?;
        let f = self.cur_fn()?;
        let (check, fast, slowb, done) = (
            self.llcx.append_basic_block(f, "insert.check"),
            self.llcx.append_basic_block(f, "insert.dense"),
            self.llcx.append_basic_block(f, "insert.runtime"),
            self.llcx.append_basic_block(f, "insert.done"),
        );
        self.builder
            .build_conditional_branch(dense, check, slowb)
            .map_err(e)?;
        // The array has room for one more, and one more does not move
        // it into a tree: the runtime's own tests, in its order.
        self.builder.position_at_end(check);
        let slots = self.map_word(h, 2)?;
        let cap = self.map_word(h, 10)?;
        let room = self
            .builder
            .build_int_compare(IntPredicate::ULT, slots, cap, "")
            .map_err(e)?;
        let es = self.layout(t.entry)?.size.max(1);
        let stays = self
            .builder
            .build_int_compare(IntPredicate::ULT, slots, self.i64(Self::dense_max(es)), "")
            .map_err(e)?;
        let fits = self.builder.build_and(room, stays, "").map_err(e)?;
        self.builder
            .build_conditional_branch(fits, fast, slowb)
            .map_err(e)?;
        self.builder.position_at_end(fast);
        let buf = self.map_ptr_word(h, 0)?;
        let esw = self.map_word(h, 1)?;
        let off = self.builder.build_int_mul(place, esw, "").map_err(e)?;
        // SAFETY of the pointer: `place` is at most the slot count,
        // which is below the capacity here.
        let dst = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "")
        }
        .map_err(e)?;
        let tail = self.builder.build_int_sub(slots, place, "").map_err(e)?;
        let bytes = self.builder.build_int_mul(tail, esw, "").map_err(e)?;
        // SAFETY of the move: the tail and the room after it are the
        // array's, as the capacity test above has it.
        let up = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), dst, &[esw], "")
        }
        .map_err(e)?;
        self.builder
            .build_memmove(up, 1, dst, 1, bytes)
            .map_err(e)?;
        self.copy(dst, tmp, t.entry)?;
        let n = self
            .builder
            .build_int_add(slots, self.i64(1), "")
            .map_err(e)?;
        self.store_map_word(h, 2, n)?;
        self.store(slot, dst.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(slowb);
        let at = slow(self)?;
        self.store(slot, at.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        self.load_ptr(slot)
    }

    /// Moves the entry at `place` of the sorted table `h` to `out`,
    /// closing its dense array's gap here, else by `slow`, the runtime
    /// removal (a tree, or a key the search did not place).
    fn sorted_remove(
        &mut self,
        h: PointerValue<'ctx>,
        place: DensePlace<'ctx>,
        out: PointerValue<'ctx>,
        t: Table,
        slow: impl FnOnce(&mut Self) -> R<()>,
    ) -> R<()> {
        let Some((place, dense)) = place.filter(|_| t.sorted) else {
            return slow(self);
        };
        let f = self.cur_fn()?;
        let (fast, slowb, done) = (
            self.llcx.append_basic_block(f, "remove.dense"),
            self.llcx.append_basic_block(f, "remove.runtime"),
            self.llcx.append_basic_block(f, "remove.done"),
        );
        self.builder
            .build_conditional_branch(dense, fast, slowb)
            .map_err(e)?;
        self.builder.position_at_end(fast);
        let buf = self.map_ptr_word(h, 0)?;
        let esw = self.map_word(h, 1)?;
        let slots = self.map_word(h, 2)?;
        let off = self.builder.build_int_mul(place, esw, "").map_err(e)?;
        // SAFETY of the pointer: `place` is a live entry's index.
        let src = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "")
        }
        .map_err(e)?;
        self.copy(out, src, t.entry)?;
        let tail = self.builder.build_int_sub(slots, place, "").map_err(e)?;
        let tail = self
            .builder
            .build_int_sub(tail, self.i64(1), "")
            .map_err(e)?;
        let bytes = self.builder.build_int_mul(tail, esw, "").map_err(e)?;
        // SAFETY of the move: both sides are inside the array.
        let down = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), src, &[esw], "")
        }
        .map_err(e)?;
        self.builder
            .build_memmove(src, 1, down, 1, bytes)
            .map_err(e)?;
        let n = self
            .builder
            .build_int_sub(slots, self.i64(1), "")
            .map_err(e)?;
        self.store_map_word(h, 2, n)?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(slowb);
        slow(self)?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        Ok(())
    }

    /// The entry at index `i` of the table `h`, which has more than `i`:
    /// slot `i` while the table is one array with no holes, else the
    /// runtime's count, or its tree's for a sorted table whose `buf` is
    /// null (`runtime/src/mir_map/tree.rs`, B-2026-11-10-39).
    pub(super) fn entry_at(
        &self,
        h: PointerValue<'ctx>,
        i: IntValue<'ctx>,
    ) -> R<PointerValue<'ctx>> {
        let f = self.cur_fn()?;
        let (dense, holed, done) = (
            self.llcx.append_basic_block(f, "entry.dense"),
            self.llcx.append_basic_block(f, "entry.holed"),
            self.llcx.append_basic_block(f, "entry.at"),
        );
        let holes = self.map_word(h, 3)?;
        let none = self.is_zero(holes)?;
        let buf = self.map_ptr_word(h, 0)?;
        let array = self.builder.build_is_not_null(buf, "").map_err(e)?;
        let none = self.builder.build_and(none, array, "").map_err(e)?;
        self.builder
            .build_conditional_branch(none, dense, holed)
            .map_err(e)?;
        self.builder.position_at_end(dense);
        let es = self.map_word(h, 1)?;
        let off = self.builder.build_int_mul(i, es, "").map_err(e)?;
        // SAFETY of the pointer: `i` is a live slot of `buf`.
        let near = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[off], "")
        }
        .map_err(e)?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(holed);
        let args: [BasicMetadataValueEnum<'ctx>; 2] = [h.into(), i.into()];
        let tys = self.arg_tys(&args);
        let rf = self.extern_fn("karac_mir_map_at", self.ptr_ty().fn_type(&tys, false));
        let call = self.builder.build_call(rf, &args, "").map_err(e)?;
        self.read_only(call);
        let far = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.ptr_ty(), "").map_err(e)?;
        phi.add_incoming(&[(&near, dense), (&far, holed)]);
        Ok(phi.as_basic_value().into_pointer_value())
    }

    /// The `i`th entry of a walk over the table `h`, which has more than
    /// `i`: in key order for a sorted table, else in the seeded walk order
    /// the interpreter walks too (`karac_hash::walk_perm`, collections.md
    /// § Map, B-2026-10-23-19): the entry at index `(a * i + c) mod n`.
    ///
    /// On a 64-bit target the runtime hands over `a`, `c` and the
    /// reciprocal of `n` through calls that read memory only, so a loop
    /// that walks the table makes them once, and the remainder is a
    /// multiply ([`Self::walk_index`]). A table of `2^32` entries or more
    /// walks through the runtime. On a 32-bit one the walk words are read
    /// from the header while current, and the runtime brings them up to
    /// date when not (B-2026-11-01-44).
    pub(super) fn walk_at(
        &self,
        h: PointerValue<'ctx>,
        i: IntValue<'ctx>,
        t: Table,
    ) -> R<PointerValue<'ctx>> {
        if t.sorted {
            return self.entry_at(h, i);
        }
        let f = self.cur_fn()?;
        let (fast, slow, done) = (
            self.llcx.append_basic_block(f, "walk.current"),
            self.llcx.append_basic_block(f, "walk.stale"),
            self.llcx.append_basic_block(f, "walk.at"),
        );
        let n = self.table_len(h)?;
        let (w, it) = self.map_word_ty();
        let small = self
            .builder
            .build_int_compare(IntPredicate::ULT, n, self.i64(1 << 32), "")
            .map_err(e)?;
        let near = if w == 8 {
            self.builder
                .build_conditional_branch(small, fast, slow)
                .map_err(e)?;
            self.builder.position_at_end(fast);
            let words = self.walk_words_fn()?;
            let call = self
                .builder
                .build_call(words, &[h.into(), n.into()], "")
                .map_err(e)?;
            let three = call.try_as_basic_value().unwrap_basic().into_struct_value();
            let part = |k: u32| -> R<IntValue<'ctx>> {
                Ok(self
                    .builder
                    .build_extract_value(three, k, "")
                    .map_err(e)?
                    .into_int_value())
            };
            let j = self.walk_index(i, n, part(0)?, part(1)?, part(2)?)?;
            self.entry_at(h, j)?
        } else {
            // `perm_len` is stored last, with release: once it reads
            // current, so do the multiplier and offset stored before it.
            let word = |k: u64, order| -> R<IntValue<'ctx>> {
                let v = self
                    .builder
                    .build_load(it, self.offset(h, k * w)?, "")
                    .map_err(e)?;
                let v = v.into_int_value();
                let inst = v.as_instruction().ok_or("a load")?;
                inst.set_alignment(w as u32).map_err(e)?;
                inst.set_atomic_ordering(order).map_err(e)?;
                self.builder
                    .build_int_z_extend_or_bit_cast(v, self.llcx.i64_type(), "")
                    .map_err(e)
            };
            let plen = word(6, inkwell::AtomicOrdering::Acquire)?;
            let current = self
                .builder
                .build_int_compare(IntPredicate::EQ, plen, n, "")
                .map_err(e)?;
            let ok = self.builder.build_and(current, small, "").map_err(e)?;
            self.builder
                .build_conditional_branch(ok, fast, slow)
                .map_err(e)?;
            self.builder.position_at_end(fast);
            let a = word(7, inkwell::AtomicOrdering::Monotonic)?;
            let c = word(8, inkwell::AtomicOrdering::Monotonic)?;
            // `a`, `c` and `i` are below `n` < 2^32, so `a * i + c` fits.
            let ai = self.builder.build_int_mul(a, i, "").map_err(e)?;
            let ai = self.builder.build_int_add(ai, c, "").map_err(e)?;
            let j = self.builder.build_int_unsigned_rem(ai, n, "").map_err(e)?;
            self.entry_at(h, j)?
        };
        let near_bb = self.builder.get_insert_block().ok_or("no block")?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(slow);
        let args: [BasicMetadataValueEnum<'ctx>; 2] = [h.into(), i.into()];
        let tys = self.arg_tys(&args);
        let rf = self.extern_fn(
            "karac_mir_map_walk_entry",
            self.ptr_ty().fn_type(&tys, false),
        );
        let call = self.builder.build_call(rf, &args, "").map_err(e)?;
        // What it writes is the walk words' cache, which compiled code on
        // a 64-bit target does not read.
        if w == 8 {
            self.read_only(call);
        }
        let far = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.ptr_ty(), "").map_err(e)?;
        phi.add_incoming(&[(&near, near_bb), (&far, slow)]);
        Ok(phi.as_basic_value().into_pointer_value())
    }

    /// `karac.walk.words(h, n)`: the multiplier, offset and reciprocal of a
    /// walk over the table `h` (null: none yet) of `n` entries, brought up
    /// to date by the runtime when the header's are not current. `perm_len` is stored last, with release: once it reads
    /// current, so do the words stored before it.
    ///
    /// Marked as reading its argument only, and safe to call at any point
    /// the table is live, so the passes hoist it out of a loop that writes
    /// nothing the table could be: what it writes is the header's cache,
    /// which only it reads, and a table of one length always gets the same
    /// words (B-2026-11-01-44). Out of line until `walk_carry` has run,
    /// which then has it inlined: in a loop that may write, it runs on every
    /// step, as cheap as the header's loads.
    fn walk_words_fn(&self) -> R<inkwell::values::FunctionValue<'ctx>> {
        let name = crate::backend::mir_aot::WALK_WORDS;
        if let Some(f) = self.module.get_function(name) {
            return Ok(f);
        }
        let i64t = self.llcx.i64_type();
        let three = self
            .llcx
            .struct_type(&[i64t.into(), i64t.into(), i64t.into()], false);
        let f = self.module.add_function(
            name,
            three.fn_type(&[self.ptr_ty().into(), i64t.into()], false),
            Some(inkwell::module::Linkage::Internal),
        );
        for (attr, v) in [
            ("noinline", 0),
            ("memory", 0b00_00_01),
            ("nounwind", 0),
            ("willreturn", 0),
            ("speculatable", 0),
        ] {
            f.add_attribute(
                AttributeLoc::Function,
                self.llcx
                    .create_enum_attribute(Attribute::get_named_enum_kind_id(attr), v),
            );
        }
        let at = self.builder.get_insert_block();
        let bb = |n: &str| self.llcx.append_basic_block(f, n);
        let (entry, none, live, stale, read) =
            (bb("entry"), bb("none"), bb("live"), bb("stale"), bb("read"));
        let b = &self.builder;
        b.position_at_end(entry);
        let h = f
            .get_first_param()
            .ok_or("karac.walk.words has a table")?
            .into_pointer_value();
        let n = f
            .get_nth_param(1)
            .ok_or("karac.walk.words has a length")?
            .into_int_value();
        let null = b.build_is_null(h, "").map_err(e)?;
        b.build_conditional_branch(null, none, live).map_err(e)?;
        b.position_at_end(none);
        let empty =
            three.const_named_struct(&[self.i64(1).into(), self.i64(0).into(), self.i64(0).into()]);
        b.build_return(Some(&empty)).map_err(e)?;
        b.position_at_end(live);
        let word = |k: u64, order| -> R<IntValue<'ctx>> {
            let v = b
                .build_load(i64t, self.offset(h, k * 8)?, "")
                .map_err(e)?
                .into_int_value();
            let inst = v.as_instruction().ok_or("a load")?;
            inst.set_alignment(8).map_err(e)?;
            inst.set_atomic_ordering(order).map_err(e)?;
            Ok(v)
        };
        let plen = word(6, inkwell::AtomicOrdering::Acquire)?;
        let current = b
            .build_int_compare(IntPredicate::EQ, plen, n, "")
            .map_err(e)?;
        b.build_conditional_branch(current, read, stale)
            .map_err(e)?;
        b.position_at_end(stale);
        let rf = self.extern_fn(
            "karac_mir_map_walk_perm",
            self.llcx
                .void_type()
                .fn_type(&[self.ptr_ty().into()], false),
        );
        b.build_call(rf, &[h.into()], "").map_err(e)?;
        b.build_unconditional_branch(read).map_err(e)?;
        b.position_at_end(read);
        let a = word(7, inkwell::AtomicOrdering::Monotonic)?;
        let c = word(8, inkwell::AtomicOrdering::Monotonic)?;
        let m = word(9, inkwell::AtomicOrdering::Monotonic)?;
        let mut out = three.get_undef();
        for (k, v) in [a, c, m].into_iter().enumerate() {
            out = b
                .build_insert_value(out, v, k as u32, "")
                .map_err(e)?
                .into_struct_value();
        }
        b.build_return(Some(&out)).map_err(e)?;
        if let Some(at) = at {
            b.position_at_end(at);
        }
        Ok(f)
    }

    /// `(a * i + c) mod n` for `i < n < 2^32`, `m` the reciprocal of `n`:
    /// a call of `karac.walk.index`
    /// ([`Self::walk_index_fn`]), which reads no memory, so the passes hoist
    /// and share it, and after them `mir_aot::walk_carry` carries it from
    /// one trip of a loop to the next or expands it in place
    /// (B-2026-11-01-44).
    fn walk_index(
        &self,
        i: IntValue<'ctx>,
        n: IntValue<'ctx>,
        a: IntValue<'ctx>,
        c: IntValue<'ctx>,
        m: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let f = self.walk_index_fn()?;
        let call = self
            .builder
            .build_call(f, &[i.into(), n.into(), a.into(), c.into(), m.into()], "")
            .map_err(e)?;
        Ok(call.try_as_basic_value().unwrap_basic().into_int_value())
    }

    /// `karac.walk.index(i, n, a, c, m)`, as `karac_hash::walk_index_near`
    /// takes it: the high word of `x * m` is `x / n` or one less, so one
    /// subtraction of `n` corrects the remainder. A division on every step
    /// costs a walk more than the probes it feeds. Out of line until
    /// `walk_carry` runs, which the attributes allow to be hoisted.
    fn walk_index_fn(&self) -> R<inkwell::values::FunctionValue<'ctx>> {
        let name = crate::backend::mir_aot::WALK_INDEX;
        if let Some(f) = self.module.get_function(name) {
            return Ok(f);
        }
        let i64t = self.llcx.i64_type();
        let f = self.module.add_function(
            name,
            i64t.fn_type(&[i64t.into(); 5], false),
            Some(inkwell::module::Linkage::Internal),
        );
        for (attr, v) in [
            ("noinline", 0),
            ("memory", 0),
            ("nounwind", 0),
            ("willreturn", 0),
            ("speculatable", 0),
        ] {
            f.add_attribute(
                AttributeLoc::Function,
                self.llcx
                    .create_enum_attribute(Attribute::get_named_enum_kind_id(attr), v),
            );
        }
        let at = self.builder.get_insert_block();
        self.builder
            .position_at_end(self.llcx.append_basic_block(f, "entry"));
        let p = |k: u32| -> R<IntValue<'ctx>> {
            Ok(f.get_nth_param(k)
                .ok_or("karac.walk.index has five parameters")?
                .into_int_value())
        };
        let j = self.walk_index_body(p(0)?, p(1)?, p(2)?, p(3)?, p(4)?)?;
        self.builder.build_return(Some(&j)).map_err(e)?;
        if let Some(at) = at {
            self.builder.position_at_end(at);
        }
        Ok(f)
    }

    fn walk_index_body(
        &self,
        i: IntValue<'ctx>,
        n: IntValue<'ctx>,
        a: IntValue<'ctx>,
        c: IntValue<'ctx>,
        m: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let b = &self.builder;
        let x = b.build_int_mul(a, i, "").map_err(e)?;
        let x = b.build_int_add(x, c, "").map_err(e)?;
        let i128t = self.llcx.i128_type();
        let wide = |v: IntValue<'ctx>| b.build_int_z_extend(v, i128t, "").map_err(e);
        let p = b.build_int_mul(wide(x)?, wide(m)?, "").map_err(e)?;
        let hi = b
            .build_right_shift(p, i128t.const_int(64, false), false, "")
            .map_err(e)?;
        let q = b
            .build_int_truncate(hi, self.llcx.i64_type(), "")
            .map_err(e)?;
        let qn = b.build_int_mul(q, n, "").map_err(e)?;
        let r = b.build_int_sub(x, qn, "").map_err(e)?;
        let over = b
            .build_int_compare(IntPredicate::UGE, r, n, "")
            .map_err(e)?;
        let less = b.build_int_sub(r, n, "").map_err(e)?;
        Ok(b.build_select(over, less, r, "")
            .map_err(e)?
            .into_int_value())
    }

    /// Marks a call into the runtime that only reads memory, so loads
    /// around it are not repeated.
    fn read_only(&self, call: CallSiteValue<'ctx>) {
        let attr = |name, v| {
            self.llcx
                .create_enum_attribute(Attribute::get_named_enum_kind_id(name), v)
        };
        // `memory(read)`: argmem, inaccessible and other memory, 2 bits
        // each, read only.
        call.add_attribute(AttributeLoc::Function, attr("memory", 0b01_01_01));
        call.add_attribute(AttributeLoc::Function, attr("nounwind", 0));
        call.add_attribute(AttributeLoc::Function, attr("willreturn", 0));
    }

    /// Where a key argument's bytes are, in the key type's layout: a `str`
    /// probe of a `String` key shares its first two words.
    fn key_arg(&mut self, a: &Operand, key: Ty) -> R<PointerValue<'ctx>> {
        let mut t = self.operand_type(a)?;
        let mut p = self.operand_ptr(a)?;
        while t != key {
            match self.tys.kind(t) {
                TyKind::Ref(i) | TyKind::MutRef(i) => {
                    if matches!(self.tys.kind(t), TyKind::Ref(_))
                        && matches!(self.tys.kind(i), TyKind::Str | TyKind::Slice(_))
                    {
                        break;
                    }
                    p = self.load_ptr(p)?;
                    t = i;
                }
                _ => break,
            }
        }
        // An integer of another width (a `u8` byte looked up in a
        // `Set[i64]`) is widened to the key type, as the interpreter's
        // untyped integers compare.
        if let (TyKind::Int(from), TyKind::Int(_)) = (self.tys.kind(t), self.tys.kind(key)) {
            if t != key {
                let signed = matches!(
                    from,
                    IntTy::I8 | IntTy::I16 | IntTy::I32 | IntTy::I64 | IntTy::I128 | IntTy::Isize
                );
                let v = self.load(p, t)?.into_int_value();
                let kt = self.llvm_ty(key)?.into_int_type();
                let w = self
                    .builder
                    .build_int_cast_sign_flag(v, kt, signed, "")
                    .map_err(e)?;
                let tmp = self.temp(key, "key")?;
                self.store(tmp, w.into())?;
                return Ok(tmp);
            }
        }
        Ok(p)
    }

    /// Drops the table at `p`: each entry in its order, its key before its
    /// value, then the table.
    pub(super) fn drop_table(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<()> {
        let t = self
            .table_of(ty)
            .ok_or_else(|| format!("`{}` is not a table", self.tys.display(ty)))?;
        let h = self.load_ptr(p)?;
        let live = self.builder.build_is_not_null(h, "").map_err(e)?;
        self.if_then(live, |cx| {
            cx.drop_entries(h, t)?;
            cx.rt("map_free", &[h.into()])
        })
    }

    fn drop_entries(&mut self, h: PointerValue<'ctx>, t: Table) -> R<()> {
        let kd = self.tys.needs_drop(t.key);
        let vd = t.val.is_some_and(|v| self.tys.needs_drop(v));
        if !(kd || vd) {
            return Ok(());
        }
        let voff = self.val_off(t)?;
        let n = self.table_len(h)?;
        self.count_loop(n, |cx, i| {
            let at = cx.walk_at(h, i, t)?;
            if kd {
                cx.call_glue(at, t.key)?;
            }
            if let (true, Some(v)) = (vd, t.val) {
                let q = cx.offset(at, voff)?;
                cx.call_glue(q, v)?;
            }
            Ok(())
        })
    }

    /// Writes a clone of the table at `src` to `dst`.
    pub(super) fn clone_table(
        &mut self,
        dst: PointerValue<'ctx>,
        src: PointerValue<'ctx>,
        ty: Ty,
    ) -> R<()> {
        let t = self
            .table_of(ty)
            .ok_or_else(|| format!("`{}` is not a table", self.tys.display(ty)))?;
        let h = self.load_ptr(src)?;
        // A table that walks unkeyed has a clone that does too.
        let size = self.i64(self.layout(t.entry)?.size.max(1));
        let like = self.mrt_ptr("map_like", &[h.into(), size.into()])?;
        self.store(dst, like.into())?;
        let n = self.table_len(h)?;
        let tmp = self.temp(t.entry, "entry")?;
        self.count_loop(n, |cx, i| {
            let at = cx.entry_at(h, i)?;
            cx.clone_into(tmp, at, t.entry)?;
            cx.insert_entry(dst, tmp, t)
        })
    }

    /// The natives of the table types, or `None` for a method that is not
    /// one of them.
    pub(super) fn table_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        if method == "new" || method == "with_capacity" {
            let d = self.place_ptr(dest)?;
            self.store(d, self.ptr_ty().const_null().into())?;
            return Ok(Some(()));
        }
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let rt_ty = self.operand_type(recv)?;
        let Some(t) = self.table_of(rt_ty) else {
            return Ok(None);
        };
        let hp = self.ref_arg(recv)?;
        let is_map = t.val.is_some();
        let unit = matches!(self.tys.kind(dty), TyKind::Unit);
        match (method, &args[1..]) {
            ("len", []) => {
                let h = self.load_ptr(hp)?;
                let n = self.table_len(h)?;
                let d = self.place_ptr(dest)?;
                let it = self.llvm_ty(dty)?.into_int_type();
                let n = self
                    .builder
                    .build_int_truncate_or_bit_cast(n, it, "")
                    .map_err(e)?;
                self.store(d, n.into())?;
            }
            ("is_empty", []) => {
                let h = self.load_ptr(hp)?;
                let n = self.table_len(h)?;
                let z = self.is_zero(n)?;
                self.store_bool(dest, z)?;
            }
            ("contains_key" | "contains", [k]) => {
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, _) = self.lookup(h, kp, t)?;
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                self.store_bool(dest, found)?;
                self.drop_moved(&args[1..])?;
            }
            ("get" | "get_mut_by_view", [k]) if is_map => {
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, _) = self.lookup(h, kp, t)?;
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                let voff = self.val_off(t)?;
                let d = self.place_ptr(dest)?;
                let (some, none) = self.option_variants(dty)?;
                self.store_tag(d, dty, none)?;
                self.if_then(found, |cx| {
                    let v = cx.offset(at, voff)?;
                    cx.store_tag(d, dty, some)?;
                    let vt = t.val.unwrap_or(t.key);
                    cx.store_found(d, dty, some, v, vt)
                })?;
                self.drop_moved(&args[1..])?;
            }
            ("index" | "index_mut", [k]) if is_map => {
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, _) = self.lookup(h, kp, t)?;
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                // As the interpreter says it (B-2026-10-25-1).
                self.abort_unless(found, "key not found")?;
                let v = self.offset(at, self.val_off(t)?)?;
                let d = self.place_ptr(dest)?;
                self.lend_value(d, v, t, dty)?;
                self.drop_moved(&args[1..])?;
            }
            // The position of the first key `>= k` (`> k` when `past`): one
            // tree descent, the library `range`'s bound (B-2026-11-14-16).
            ("bound_at", [k, past]) if t.sorted => {
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let past = self.operand_scalar(past)?.into_int_value();
                let past = self
                    .builder
                    .build_int_z_extend(past, self.llcx.i64_type(), "")
                    .map_err(e)?;
                let op = self
                    .builder
                    .build_int_add(self.i64(4), past, "")
                    .map_err(e)?;
                let i = self.pick_op(h, kp, t, op)?;
                let d = self.place_ptr(dest)?;
                self.store(d, i.into())?;
                self.drop_moved(&args[1..])?;
            }
            ("entry_at", [i]) => {
                let h = self.load_ptr(hp)?;
                let i = self.int_arg(i)?;
                let n = self.table_len(h)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, i, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let at = self.walk_at(h, i, t)?;
                let d = self.place_ptr(dest)?;
                // A set of references gives the reference it holds (a
                // borrow of a borrow is the borrow, B-2026-11-02-38).
                self.store_ref(d, at, t.entry)?;
            }
            // `pop_first` / `pop_last`: the `i`th entry moved out whole
            // into the destination (B-2026-11-05-41).
            ("take_entry_at", [i]) => {
                let h = self.load_ptr(hp)?;
                let i = self.int_arg(i)?;
                let n = self.table_len(h)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, i, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let at = self.walk_at(h, i, t)?;
                let d = self.place_ptr(dest)?;
                // A sorted table still in its array closes the gap
                // here; `i` is its slot, as it has no holes.
                let buf = self.map_ptr_word(h, 0)?;
                let dense = self.builder.build_is_not_null(buf, "").map_err(e)?;
                self.sorted_remove(h, Some((i, dense)), d, t, |cx| {
                    cx.rt("map_remove_entry", &[h.into(), at.into(), d.into()])
                })?;
            }
            // `values_mut`: the `i`th value, lent in place.
            ("value_at_mut", [i]) if is_map => {
                let h = self.load_ptr(hp)?;
                let i = self.int_arg(i)?;
                let n = self.table_len(h)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, i, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let at = self.walk_at(h, i, t)?;
                let v = self.offset(at, self.val_off(t)?)?;
                let d = self.place_ptr(dest)?;
                self.lend_value(d, v, t, dty)?;
            }
            ("insert", [k, rest @ ..]) => self.table_insert(hp, t, k, rest, dest, dty, unit)?,
            ("entries", []) if is_map => {
                let h = self.load_ptr(hp)?;
                let n = self.table_len(h)?;
                let size = self.layout(t.entry)?.size;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, n, size)?;
                let buf = self.load_ptr(d)?;
                self.count_loop(n, |cx, i| {
                    let at = cx.walk_at(h, i, t)?;
                    let out = cx.elem_ptr(buf, i, size)?;
                    cx.clone_into(out, at, t.entry)
                })?;
            }
            ("entry_or_insert" | "entry_or_insert_with", [k, val]) if is_map => {
                // A reference to the stored value, inserting `val` (or what
                // `val()` returns) when the key is new; a found key drops
                // the new key and the unused value.
                let v = t.val.unwrap_or(t.key);
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, hv, place) = self.lookup_place(h, kp, t)?;
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                let slot = self.entry_slot(8, "stored")?;
                let f = self.cur_fn()?;
                let (old, new, done) = (
                    self.llcx.append_basic_block(f, "entry.found"),
                    self.llcx.append_basic_block(f, "entry.new"),
                    self.llcx.append_basic_block(f, "entry"),
                );
                self.builder
                    .build_conditional_branch(found, old, new)
                    .map_err(e)?;
                self.builder.position_at_end(old);
                self.drop_moved(&args[1..])?;
                self.store(slot, at.into())?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(new);
                let tmp = self.temp(t.entry, "entry")?;
                self.copy(tmp, kp, t.key)?;
                let vslot = self.offset(tmp, self.val_off(t)?)?;
                if method == "entry_or_insert_with" {
                    let c = self.callee_of(val)?;
                    self.call_callee(&c, vslot, &[])?;
                    if !Self::consumes(&c) {
                        self.drop_moved(std::slice::from_ref(val))?;
                    }
                } else {
                    self.store_operand(vslot, val)?;
                }
                // The probe's hash serves the insert, which says where the
                // entry went; a sorted table's insert says its index, which
                // the tree answers from the leaf the insert left its cursor
                // on, with no second search (B-2026-11-24-41).
                let at = if t.sorted {
                    self.sorted_insert(h, place, tmp, t, |cx| {
                        let size = cx.i64(cx.layout(t.entry)?.size.max(1));
                        let [hf, _, cf] = cx.glue_ptrs(t);
                        let i = cx.mrt_i64(
                            "map_insert",
                            &[hp.into(), size.into(), tmp.into(), hf.into(), cf.into()],
                        )?;
                        let h2 = cx.load_ptr(hp)?;
                        cx.entry_at(h2, i)
                    })?
                } else {
                    self.insert_hashed(hp, tmp, t, hv)?
                        .ok_or("a hashed insert without its entry")?
                };
                self.store(slot, at.into())?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(done);
                let at = self.load_ptr(slot)?;
                let vp = self.offset(at, self.val_off(t)?)?;
                let d = self.place_ptr(dest)?;
                self.lend_value(d, vp, t, dty)?;
                let _ = v;
            }
            ("remove", [k]) => {
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, _, cell, place) = self.lookup_cell(h, kp, t)?;
                // The probe's cell when it probed in line; a sorted
                // table's dense place likewise, closing the gap here.
                let take = move |cx: &mut Self, out: PointerValue<'ctx>| {
                    cx.sorted_remove(h, place, out, t, |cx| match cell {
                        // A small table scanned in line names no cell
                        // (-1): the runtime finds it from the entry.
                        Some(c) => {
                            let probed = cx
                                .builder
                                .build_int_compare(IntPredicate::SGE, c, cx.i64(0), "")
                                .map_err(e)?;
                            cx.if_then(probed, |cx| {
                                cx.rt("map_remove_cell", &[h.into(), c.into(), out.into()])
                            })?;
                            let scanned = cx.is_zero(probed)?;
                            cx.if_then(scanned, |cx| {
                                cx.rt("map_remove_entry", &[h.into(), at.into(), out.into()])
                            })
                        }
                        None => cx.rt("map_remove_entry", &[h.into(), at.into(), out.into()]),
                    })
                };
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                let d = self.place_ptr(dest)?;
                let tmp = self.temp(t.entry, "removed")?;
                if is_map {
                    let (some, none) = self.option_variants(dty)?;
                    self.store_tag(d, dty, none)?;
                    let voff = self.val_off(t)?;
                    let v = t.val.unwrap_or(t.key);
                    self.if_then(found, |cx| {
                        take(cx, tmp)?;
                        if cx.tys.needs_drop(t.key) {
                            cx.call_glue(tmp, t.key)?;
                        }
                        cx.store_tag(d, dty, some)?;
                        let q = cx.offset(d, cx.field_offset(dty, Some(some), 0)?)?;
                        let src = cx.offset(tmp, voff)?;
                        cx.copy(q, src, v)
                    })?;
                } else {
                    self.store_bool(dest, found)?;
                    self.if_then(found, |cx| {
                        take(cx, tmp)?;
                        if cx.tys.needs_drop(t.key) {
                            cx.call_glue(tmp, t.key)?;
                        }
                        Ok(())
                    })?;
                }
                self.drop_moved(&args[1..])?;
            }
            ("clear", []) => {
                let h = self.load_ptr(hp)?;
                let live = self.builder.build_is_not_null(h, "").map_err(e)?;
                self.if_then(live, |cx| {
                    cx.drop_entries(h, t)?;
                    cx.rt("map_clear", &[h.into()])
                })?;
            }
            ("drain_entries", []) => {
                // Every entry moved out into a `Vec`, in iteration order;
                // the table is left empty, with nothing of its own to drop.
                let h = self.load_ptr(hp)?;
                let n = self.table_len(h)?;
                let size = self.layout(t.entry)?.size;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, n, size)?;
                let buf = self.load_ptr(d)?;
                self.count_loop(n, |cx, i| {
                    let at = cx.walk_at(h, i, t)?;
                    let out = cx.elem_ptr(buf, i, size)?;
                    cx.copy(out, at, t.entry)
                })?;
                let live = self.builder.build_is_not_null(h, "").map_err(e)?;
                self.if_then(live, |cx| cx.rt("map_clear", &[h.into()]))?;
            }
            ("get_or", [k, default]) if is_map => {
                let v = t.val.unwrap_or(t.key);
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, _) = self.lookup(h, kp, t)?;
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                let d = self.place_ptr(dest)?;
                let voff = self.val_off(t)?;
                let dt = self.operand_type(default)?;
                let by_ref = matches!(self.tys.kind(dt), TyKind::Ref(_) | TyKind::MutRef(_));
                let dp = if by_ref {
                    self.ref_arg(default)?
                } else {
                    self.operand_ptr(default)?
                };
                let f = self.cur_fn()?;
                let (yes, no, done) = (
                    self.llcx.append_basic_block(f, "get_or.found"),
                    self.llcx.append_basic_block(f, "get_or.default"),
                    self.llcx.append_basic_block(f, "get_or"),
                );
                self.builder
                    .build_conditional_branch(found, yes, no)
                    .map_err(e)?;
                self.builder.position_at_end(yes);
                let src = self.offset(at, voff)?;
                self.clone_into(d, src, v)?;
                if !by_ref {
                    self.drop_moved(std::slice::from_ref(default))?;
                }
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(no);
                if by_ref {
                    self.clone_into(d, dp, v)?;
                } else {
                    self.copy(d, dp, v)?;
                }
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(done);
                self.drop_moved(std::slice::from_ref(k))?;
            }
            ("keys" | "values", []) if is_map => {
                let TyKind::Intrinsic(IntrinsicTy::Vec(el)) = self.tys.kind(dty) else {
                    return Err(format!("{method} into a `{}`", self.tys.display(dty)));
                };
                let (part_ty, off) = if method == "values" {
                    (t.val.unwrap_or(t.key), self.val_off(t)?)
                } else {
                    (t.key, 0)
                };
                let by_ref = matches!(self.tys.kind(el), TyKind::Ref(_));
                let size = self.layout(el)?.size;
                let h = self.load_ptr(hp)?;
                let n = self.table_len(h)?;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, n, size)?;
                let buf = self.load_ptr(d)?;
                self.count_loop(n, |cx, i| {
                    let at = cx.walk_at(h, i, t)?;
                    let src = cx.offset(at, off)?;
                    let out = cx.elem_ptr(buf, i, size)?;
                    if by_ref && method == "values" {
                        cx.lend_value(out, src, t, el)
                    } else if by_ref {
                        cx.store(out, src.into())
                    } else {
                        cx.clone_into(out, src, part_ty)
                    }
                })?;
            }
            ("entry", [k]) if is_map => {
                // `Occupied` lends the stored value; `Vacant` keeps the key
                // and the map handle's address, its low bit set for a
                // sorted map (an `Entry` names a `Map` either way).
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let (at, _) = self.lookup(h, kp, t)?;
                let found = self.builder.build_is_not_null(at, "").map_err(e)?;
                let d = self.place_ptr(dest)?;
                let occ = self.variant_of(dty, "Occupied")?;
                let vac = self.variant_of(dty, "Vacant")?;
                let f = self.cur_fn()?;
                let (old, new, done) = (
                    self.llcx.append_basic_block(f, "entry.occupied"),
                    self.llcx.append_basic_block(f, "entry.vacant"),
                    self.llcx.append_basic_block(f, "entry.made"),
                );
                self.builder
                    .build_conditional_branch(found, old, new)
                    .map_err(e)?;
                self.builder.position_at_end(old);
                self.drop_moved(&args[1..])?;
                self.store_tag(d, dty, occ)?;
                let v = self.offset(at, self.val_off(t)?)?;
                let q = self.offset(d, self.field_offset(dty, Some(occ), 0)?)?;
                self.lend_value(q, v, t, self.tys.field_ty(dty, Some(occ), 0).unwrap_or(dty))?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(new);
                self.store_tag(d, dty, vac)?;
                let q = self.offset(d, self.field_offset(dty, Some(vac), 0)?)?;
                self.copy(q, kp, t.key)?;
                let q = self.offset(d, self.field_offset(dty, Some(vac), 1)?)?;
                let i64t = self.llcx.i64_type();
                let bits = self.builder.build_ptr_to_int(hp, i64t, "").map_err(e)?;
                let bits = self
                    .builder
                    .build_or(bits, i64t.const_int(u64::from(t.sorted), false), "")
                    .map_err(e)?;
                let tagged = self
                    .builder
                    .build_int_to_ptr(bits, self.ptr_ty(), "")
                    .map_err(e)?;
                self.store(q, tagged.into())?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(done);
            }
            ("min" | "max" | "first" | "last", []) => {
                let h = self.load_ptr(hp)?;
                let op = if matches!(method, "min" | "first") {
                    0
                } else {
                    1
                };
                let null = self.ptr_ty().const_null();
                let i = self.pick(h, null, t, op)?;
                self.store_picked(dest, dty, h, i, t)?;
            }
            ("floor" | "ceiling" | "lower" | "higher", [k]) if is_map => {
                let h = self.load_ptr(hp)?;
                let kp = self.key_arg(k, t.key)?;
                let op = match method {
                    "floor" => 2,
                    "ceiling" => 3,
                    "lower" => 6,
                    _ => 7,
                };
                let i = self.pick(h, kp, t, op)?;
                self.store_picked(dest, dty, h, i, t)?;
                self.drop_moved(&args[1..])?;
            }
            ("range" | "range_inclusive", [lo, hi]) if t.sorted => {
                // The entries with keys in `[lo, hi)` (`[lo, hi]`
                // inclusive), in key order: references when the `Vec`
                // holds them, else clones.
                let TyKind::Intrinsic(IntrinsicTy::Vec(el)) = self.tys.kind(dty) else {
                    return Err(format!("{method} into a `{}`", self.tys.display(dty)));
                };
                let by_ref = matches!(self.tys.kind(el), TyKind::Ref(_));
                let h = self.load_ptr(hp)?;
                let lp = self.key_arg(lo, t.key)?;
                let start = self.pick(h, lp, t, 4)?;
                let up = self.key_arg(hi, t.key)?;
                let end = self.pick(h, up, t, if method == "range" { 4 } else { 5 })?;
                let n = self.builder.build_int_sub(end, start, "").map_err(e)?;
                let neg = self
                    .builder
                    .build_int_compare(IntPredicate::SLT, n, self.i64(0), "")
                    .map_err(e)?;
                let n = self
                    .builder
                    .build_select(neg, self.i64(0), n, "")
                    .map_err(e)?
                    .into_int_value();
                let size = self.layout(el)?.size;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, n, size)?;
                let buf = self.load_ptr(d)?;
                self.count_loop(n, |cx, i| {
                    let j = cx.builder.build_int_add(start, i, "").map_err(e)?;
                    let at = cx.entry_at(h, j)?;
                    let out = cx.elem_ptr(buf, i, size)?;
                    if by_ref {
                        cx.store_ref(out, at, t.entry)
                    } else {
                        cx.clone_into(out, at, t.entry)
                    }
                })?;
                self.drop_moved(&args[1..])?;
            }
            ("is_disjoint" | "is_subset" | "is_superset", [other]) if !is_map => {
                // Whether no element of one set is in the other, or every
                // element of the walked set is (kata 1733, B-2026-11-20-50): true
                // until an element says otherwise. `is_superset` walks the
                // other set's elements in the receiver.
                let h = self.load_ptr(hp)?;
                let ot = self.operand_type(other)?;
                let op = if matches!(self.tys.kind(ot), TyKind::Ref(_) | TyKind::MutRef(_)) {
                    self.ref_arg(other)?
                } else {
                    self.operand_ptr(other)?
                };
                let oh = self.load_ptr(op)?;
                let (walked, probed) = if method == "is_superset" {
                    (oh, h)
                } else {
                    (h, oh)
                };
                let yes = self.llcx.bool_type().const_all_ones();
                self.store_bool(dest, yes)?;
                let n = self.table_len(walked)?;
                self.count_loop(n, |cx, i| {
                    let at = cx.entry_at(walked, i)?;
                    let (j, _) = cx.lookup(probed, at, t)?;
                    let breaks = if method == "is_disjoint" {
                        cx.builder.build_is_not_null(j, "").map_err(e)?
                    } else {
                        cx.builder.build_is_null(j, "").map_err(e)?
                    };
                    cx.if_then(breaks, |cx| {
                        let no = cx.llcx.bool_type().const_zero();
                        cx.store_bool(dest, no)
                    })
                })?;
                self.drop_moved(&args[1..])?;
            }
            ("union" | "intersection" | "difference" | "symmetric_difference", [other])
                if !is_map =>
            {
                // A new set of clones, the receiver's elements first (key
                // order for a sorted one, which its inserts keep).
                let h = self.load_ptr(hp)?;
                let ot = self.operand_type(other)?;
                let op = if matches!(self.tys.kind(ot), TyKind::Ref(_) | TyKind::MutRef(_)) {
                    self.ref_arg(other)?
                } else {
                    self.operand_ptr(other)?
                };
                let oh = self.load_ptr(op)?;
                let d = self.place_ptr(dest)?;
                self.store(d, self.ptr_ty().const_null().into())?;
                let tmp = self.temp(t.entry, "elem")?;
                let mine = self.table_len(h)?;
                self.count_loop(mine, |cx, i| {
                    let at = cx.entry_at(h, i)?;
                    let (j, _) = cx.lookup(oh, at, t)?;
                    let keep = match method {
                        "union" => cx.llcx.bool_type().const_all_ones(),
                        "intersection" => cx.builder.build_is_not_null(j, "").map_err(e)?,
                        _ => cx.builder.build_is_null(j, "").map_err(e)?,
                    };
                    cx.if_then(keep, |cx| {
                        cx.clone_into(tmp, at, t.entry)?;
                        cx.insert_entry(d, tmp, t)
                    })
                })?;
                if matches!(method, "union" | "symmetric_difference") {
                    let theirs = self.table_len(oh)?;
                    self.count_loop(theirs, |cx, i| {
                        let at = cx.entry_at(oh, i)?;
                        let (j, _) = cx.lookup(h, at, t)?;
                        let new = cx.builder.build_is_null(j, "").map_err(e)?;
                        cx.if_then(new, |cx| {
                            cx.clone_into(tmp, at, t.entry)?;
                            cx.insert_entry(d, tmp, t)
                        })
                    })?;
                }
                self.drop_moved(&args[1..])?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    #[allow(clippy::too_many_arguments)]
    fn table_insert(
        &mut self,
        hp: PointerValue<'ctx>,
        t: Table,
        k: &Operand,
        rest: &[Operand],
        dest: &Place,
        dty: Ty,
        unit: bool,
    ) -> R<()> {
        let h = self.load_ptr(hp)?;
        let kp = self.key_arg(k, t.key)?;
        let (at, hv, place) = self.lookup_place(h, kp, t)?;
        let found = self.builder.build_is_not_null(at, "").map_err(e)?;
        let f = self.cur_fn()?;
        let (old, new, done) = (
            self.llcx.append_basic_block(f, "insert.old"),
            self.llcx.append_basic_block(f, "insert.new"),
            self.llcx.append_basic_block(f, "inserted"),
        );
        // The destination's address is taken before the branch: a
        // projected one (the `Ok` payload of `try_insert`) emits code.
        let d = if unit {
            None
        } else {
            Some(self.place_ptr(dest)?)
        };
        self.builder
            .build_conditional_branch(found, old, new)
            .map_err(e)?;
        // The key is already there: the new key drops, and a map's value
        // is replaced, handing the old one back.
        self.builder.position_at_end(old);
        if self.tys.needs_drop(t.key) && matches!(k, Operand::Move(_)) {
            self.call_glue(kp, t.key)?;
        }
        match (t.val, rest) {
            (Some(v), [val]) => {
                let slot = self.offset(at, self.val_off(t)?)?;
                match d {
                    Some(d) => {
                        let (some, _) = self.option_variants(dty)?;
                        self.store_tag(d, dty, some)?;
                        let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
                        self.copy(q, slot, v)?;
                    }
                    None if self.tys.needs_drop(v) => self.call_glue(slot, v)?,
                    None => {}
                }
                self.store_operand(slot, val)?;
            }
            (None, []) => {
                if let Some(d) = d {
                    let z = self.llcx.bool_type().const_zero();
                    self.store_i1(d, z)?;
                }
            }
            _ => return Err("a table insert with the wrong arguments".into()),
        }
        self.builder.build_unconditional_branch(done).map_err(e)?;
        // A new key: the entry is built in a temporary and added.
        self.builder.position_at_end(new);
        let tmp = self.temp(t.entry, "entry")?;
        self.copy(tmp, kp, t.key)?;
        if let [val] = rest {
            let slot = self.offset(tmp, self.val_off(t)?)?;
            self.store_operand(slot, val)?;
        }
        self.sorted_insert(h, place, tmp, t, |cx| {
            cx.insert_hashed(hp, tmp, t, hv)?;
            Ok(cx.ptr_ty().const_null())
        })?;
        match (d, t.val) {
            (Some(d), Some(_)) => {
                let (_, none) = self.option_variants(dty)?;
                self.store_tag(d, dty, none)?;
            }
            (Some(d), None) => {
                let one = self.llcx.bool_type().const_all_ones();
                self.store_i1(d, one)?;
            }
            (None, _) => {}
        }
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        Ok(())
    }

    /// The natives of `Entry[K, V]`, the view `Map.entry` returns:
    /// `and_modify`, `or_insert` and `or_insert_with`.
    pub(super) fn entry_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let mut ety = self.operand_type(recv)?;
        let mut ep = self.operand_ptr(recv)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ety) {
            ep = self.load_ptr(ep)?;
            ety = i;
        }
        // A user type named `Entry` keeps its own methods.
        let (Ok(occ), Ok(vac)) = (
            self.variant_of(ety, "Occupied"),
            self.variant_of(ety, "Vacant"),
        ) else {
            return Ok(None);
        };
        let vref = self
            .tys
            .field_ty(ety, Some(occ), 0)
            .ok_or("an `Occupied` without its value")?;
        let mty = self
            .tys
            .field_ty(ety, Some(vac), 1)
            .ok_or("a `Vacant` without its map")?;
        let t = self
            .table_of(mty)
            .ok_or("a `Vacant` whose map is not a table")?;
        let tag = self.load_tag(ep, ety)?;
        let occupied = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                tag,
                tag.get_type().const_int(u64::from(occ), false),
                "",
            )
            .map_err(e)?;
        let at_occ = self.offset(ep, self.field_offset(ety, Some(occ), 0)?)?;
        match (method, &args[1..]) {
            ("and_modify", [f]) => {
                let d = self.place_ptr(dest)?;
                self.copy(d, ep, ety)?;
                let c = self.callee_of(f)?;
                let fd = self.cur_fn()?;
                let (yes, no, done) = (
                    self.llcx.append_basic_block(fd, "modify"),
                    self.llcx.append_basic_block(fd, "modify.skip"),
                    self.llcx.append_basic_block(fd, "modified"),
                );
                self.builder
                    .build_conditional_branch(occupied, yes, no)
                    .map_err(e)?;
                self.builder.position_at_end(yes);
                let ret = self.entry_slot(16, "modify.ret")?;
                self.call_callee(&c, ret, &[(at_occ, vref)])?;
                if !Self::consumes(&c) {
                    self.drop_moved(std::slice::from_ref(f))?;
                }
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(no);
                self.drop_moved(std::slice::from_ref(f))?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(done);
            }
            ("or_insert" | "or_insert_with", [val]) => {
                let d = self.place_ptr(dest)?;
                let fd = self.cur_fn()?;
                let (yes, no, done) = (
                    self.llcx.append_basic_block(fd, "or_insert.found"),
                    self.llcx.append_basic_block(fd, "or_insert.new"),
                    self.llcx.append_basic_block(fd, "or_insert"),
                );
                self.builder
                    .build_conditional_branch(occupied, yes, no)
                    .map_err(e)?;
                self.builder.position_at_end(yes);
                let v = self.load_ptr(at_occ)?;
                self.store(d, v.into())?;
                self.drop_moved(std::slice::from_ref(val))?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(no);
                let kq = self.offset(ep, self.field_offset(ety, Some(vac), 0)?)?;
                let mq = self.offset(ep, self.field_offset(ety, Some(vac), 1)?)?;
                let tagged = self.load_ptr(mq)?;
                let i64t = self.llcx.i64_type();
                let bits = self.builder.build_ptr_to_int(tagged, i64t, "").map_err(e)?;
                let low = self
                    .builder
                    .build_and(bits, i64t.const_int(1, false), "")
                    .map_err(e)?;
                let sorted = self.is_zero(low)?;
                let sorted = self.builder.build_not(sorted, "").map_err(e)?;
                let bits = self
                    .builder
                    .build_and(bits, i64t.const_int(!1, false), "")
                    .map_err(e)?;
                let hp = self
                    .builder
                    .build_int_to_ptr(bits, self.ptr_ty(), "")
                    .map_err(e)?;
                let tmp = self.temp(t.entry, "entry")?;
                self.copy(tmp, kq, t.key)?;
                let vslot = self.offset(tmp, self.val_off(t)?)?;
                if method == "or_insert_with" {
                    let c = self.callee_of(val)?;
                    self.call_callee(&c, vslot, &[])?;
                    if !Self::consumes(&c) {
                        self.drop_moved(std::slice::from_ref(val))?;
                    }
                } else {
                    self.store_operand(vslot, val)?;
                }
                let hashed = Table { sorted: false, ..t };
                let sorted_t = Table { sorted: true, ..t };
                let [hf, _, _] = self.glue_ptrs(hashed);
                let [_, _, cf] = self.glue_ptrs(sorted_t);
                let null = self.ptr_ty().const_null();
                let hf = self.builder.build_select(sorted, null, hf, "").map_err(e)?;
                let cf = self.builder.build_select(sorted, cf, null, "").map_err(e)?;
                // A sorted table still in its dense array shifts the
                // new entry in here, at the place its key bisects to:
                // `entry` searched, and the runtime insert searched
                // again (B-2026-12-12-2). A tree, a headerless table
                // and a hashed one keep the runtime insert, whose glue
                // the selects above picked.
                let slot = self.entry_slot(8, "or_insert.at")?;
                let (srt, srt_head, srt_dense, slowb, merged) = (
                    self.llcx.append_basic_block(fd, "or_insert.sorted"),
                    self.llcx.append_basic_block(fd, "or_insert.sorted_head"),
                    self.llcx.append_basic_block(fd, "or_insert.sorted_dense"),
                    self.llcx.append_basic_block(fd, "or_insert.runtime"),
                    self.llcx.append_basic_block(fd, "or_insert.merged"),
                );
                self.builder
                    .build_conditional_branch(sorted, srt, slowb)
                    .map_err(e)?;
                self.builder.position_at_end(srt);
                let h = self.load_ptr(hp)?;
                let live = self.builder.build_is_not_null(h, "").map_err(e)?;
                self.builder
                    .build_conditional_branch(live, srt_head, slowb)
                    .map_err(e)?;
                self.builder.position_at_end(srt_head);
                let buf = self.map_ptr_word(h, 0)?;
                let array = self.builder.build_is_not_null(buf, "").map_err(e)?;
                self.builder
                    .build_conditional_branch(array, srt_dense, slowb)
                    .map_err(e)?;
                self.builder.position_at_end(srt_dense);
                let place = self
                    .dense_search(h, kq, sorted_t)?
                    .map(|(_, place, dense)| (place, dense));
                let at = self.sorted_insert(h, place, tmp, sorted_t, |cx| {
                    let size = cx.i64(cx.layout(t.entry)?.size.max(1));
                    let [_, _, cf] = cx.glue_ptrs(sorted_t);
                    let null = cx.ptr_ty().const_null();
                    let i = cx.mrt_i64(
                        "map_insert",
                        &[hp.into(), size.into(), tmp.into(), null.into(), cf.into()],
                    )?;
                    let h2 = cx.load_ptr(hp)?;
                    cx.entry_at(h2, i)
                })?;
                self.store(slot, at.into())?;
                self.builder.build_unconditional_branch(merged).map_err(e)?;
                self.builder.position_at_end(slowb);
                let size = self.layout(t.entry)?.size.max(1);
                let i = self.mrt_i64(
                    "map_insert",
                    &[
                        hp.into(),
                        self.i64(size).into(),
                        tmp.into(),
                        hf.into(),
                        cf.into(),
                    ],
                )?;
                let h = self.load_ptr(hp)?;
                let at = self.entry_at(h, i)?;
                self.store(slot, at.into())?;
                self.builder.build_unconditional_branch(merged).map_err(e)?;
                self.builder.position_at_end(merged);
                let at = self.load_ptr(slot)?;
                let v = self.offset(at, self.val_off(t)?)?;
                let rty = self.place_type(dest)?;
                self.lend_value(d, v, t, rty)?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(done);
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// [`karac_mir_map_pick`]'s index into `h` for `op` (see the runtime).
    fn pick(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
        op: u64,
    ) -> R<IntValue<'ctx>> {
        // First and last of a sorted table still in its dense array are
        // its ends: no runtime call (see `dense_search`).
        if t.sorted && op <= 1 {
            let f = self.cur_fn()?;
            let (dense, tree, done) = (
                self.llcx.append_basic_block(f, "pick.dense"),
                self.llcx.append_basic_block(f, "pick.tree"),
                self.llcx.append_basic_block(f, "pick.done"),
            );
            let head = self.llcx.append_basic_block(f, "pick.head");
            let live = self.builder.build_is_not_null(h, "").map_err(e)?;
            self.builder
                .build_conditional_branch(live, head, tree)
                .map_err(e)?;
            self.builder.position_at_end(head);
            let buf = self.map_ptr_word(h, 0)?;
            let array = self.builder.build_is_not_null(buf, "").map_err(e)?;
            self.builder
                .build_conditional_branch(array, dense, tree)
                .map_err(e)?;
            self.builder.position_at_end(dense);
            let n = self.map_word(h, 2)?;
            let empty = self.is_zero(n)?;
            let last = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
            let end = if op == 0 { self.i64(0) } else { last };
            let near = self
                .builder
                .build_select(empty, self.i64(u64::MAX), end, "")
                .map_err(e)?;
            self.builder.build_unconditional_branch(done).map_err(e)?;
            self.builder.position_at_end(tree);
            let far = self.pick_op(h, key, t, self.i64(op))?;
            self.builder.build_unconditional_branch(done).map_err(e)?;
            self.builder.position_at_end(done);
            let phi = self
                .builder
                .build_phi(self.llcx.i64_type(), "")
                .map_err(e)?;
            phi.add_incoming(&[(&near.into_int_value(), dense), (&far, tree)]);
            return Ok(phi.as_basic_value().into_int_value());
        }
        let op = self.i64(op);
        self.pick_op(h, key, t, op)
    }

    /// [`Self::pick`] with the op computed at run time.
    fn pick_op(
        &mut self,
        h: PointerValue<'ctx>,
        key: PointerValue<'ctx>,
        t: Table,
        op: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        // Through `glue_ptrs`, so a sorted scalar key picks with the
        // runtime's in-place order; a hashed table's pick compares with
        // the key's own glue as before.
        let cmp = if t.sorted {
            self.glue_ptrs(t)[2]
        } else {
            self.key_fn(self.own_order(t.key), t.key)
                .as_global_value()
                .as_pointer_value()
        };
        let sorted = self.llcx.bool_type().const_int(u64::from(t.sorted), false);
        self.mrt_i64(
            "map_pick",
            &[h.into(), key.into(), cmp.into(), sorted.into(), op.into()],
        )
    }

    /// Writes `Some` of the entry at index `i` of `h` to the option
    /// `dest` (a reference or a clone, as its payload type has it), or
    /// `None` when `i` is -1.
    fn store_picked(
        &mut self,
        dest: &Place,
        dty: Ty,
        h: PointerValue<'ctx>,
        i: IntValue<'ctx>,
        t: Table,
    ) -> R<()> {
        let d = self.place_ptr(dest)?;
        let (some, none) = self.option_variants(dty)?;
        self.store_tag(d, dty, none)?;
        let found = self.found(i)?;
        self.if_then(found, |cx| {
            let at = cx.entry_at(h, i)?;
            cx.store_tag(d, dty, some)?;
            cx.store_found(d, dty, some, at, t.entry)
        })
    }

    fn found(&self, i: IntValue<'ctx>) -> R<IntValue<'ctx>> {
        self.builder
            .build_int_compare(IntPredicate::SGE, i, self.i64(0), "")
            .map_err(e)
    }

    /// Stores the `i1` `v` as a `bool` byte at `p`.
    pub(super) fn store_i1(&self, p: PointerValue<'ctx>, v: IntValue<'ctx>) -> R<()> {
        let b = self
            .builder
            .build_int_z_extend(v, self.llcx.i8_type(), "")
            .map_err(e)?;
        self.store(p, b.into())
    }

    pub(super) fn store_bool(&mut self, dest: &Place, v: IntValue<'ctx>) -> R<()> {
        let d = self.place_ptr(dest)?;
        self.store_i1(d, v)
    }
}
