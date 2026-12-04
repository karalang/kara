# Kāra core semantics (v2)

**Status: normative.** Approved by Gowtham on 2026-10-06 at 18:15Z, as DRAFT 2 from the review thread, which had folded in the drop schedule thread's review.
- It implements the decisions approved at 17:46Z: C1–C11 and P1 in §2 of the redesign proposal (`REDESIGN_PROPOSAL_2026-10-06.md`, in the project's shared `review/` folder).
- It is normative for the topics in §0. It supersedes `docs/spikes/ownership-drop-judgment.md` §0, and any part of `docs/design.md` that disagrees with it.
- **Pinning programs** are named after each rule, for example `drop_scope`. Each has a program, its v2 output and today's legacy output. They move to `corpus/core/<name>/` with the corpus extraction. Until then they are in the shared folder at `review/core-pins/`.
- **Drop reference model:** `review/drop-model/` in the shared folder checks §7 independently of the compiler. All 26 pins it can encode agree with it.
- **Changes** to this file need the owner's approval, like any language decision.

## Choices beyond the proposal (approved with this file)

1. **Evaluation is left to right everywhere, including assignment** (§8).
   - Today `v[i] = e` evaluates `e` before `i`.
   - Today `v[i] += e` evaluates `i` **twice** (pin `ok_compound_assign_once`; legacy prints `p1 p8 p1`).
2. **Order of parts inside a value** (§7.8):
   - Struct fields, tuple elements and enum payloads drop **last part first**.
   - `Vec`/`Array` elements drop **first to last**.
   - Tuples change: today they drop first to last.
   - This also corrects `design.md`'s enum line, which contradicted both the struct rule and the interpreter.
3. **Pattern bindings move by default, as in Rust** (§4.6). *Changed after the drop schedule thread's review; DRAFT 1 kept today's inferred mode.* Over an owned scrutinee, a non-`Copy` binding moves its part out; `ref name` borrows instead.
   - Why: with inference, adding `.push(x)` inside an arm moves the payload's `Drop` from the scrutinee's scope end to the arm's end. That is the non-local drop timing this redesign removes, and the per-arm "only reads the binding" classifier behind it produced a whole legacy bug family.
   - Cost: a read-only arm followed by a later use of the scrutinee becomes E0500, and `karac fix` adds `ref`. The parser must accept `ref name` in any pattern; today it accepts it only as `ref name @ PAT`, although `design.md` already specifies the general form.
   - `_` never binds and never moves.
4. **`errdefer` shares the one LIFO with `defer` and destructors** (§7.7). Today the interpreter runs an `errdefer` before a `defer` declared after it.
5. **Function-typed parameters are non-escaping by default** (§9.3). To store or return a parameter closure, declare it `escaping Fn(...)`. This is **new syntax**: one keyword, Swift's `@escaping`.
6. **Views in generic code are checked on monomorphised instances** (§5.8). There is no new syntax; an error names the generic body's offending line.
7. **Shared handles** (§6.1): every copy increments the count, and every holder releases at its own scope end. This makes `design.md`'s "assignment shares" precise.
8. **Two `par` branches that both print conflict** (§11.2), because `println` has `writes(Stdout)`. Today the runtime buffers each branch's output and replays it in source order.
9. **A panic exits with code 101** (§10), as today.

## Amendments (approved 2026-10-07)

Gowtham approved these at 16:53Z as decisions D1, D2, D4 and D6 of the design review (`review/DESIGN_REVIEW_2026-10-07.md`, revised by its §0).

1. **D1, peek-then-mutate** (§6.2). A `mut` field of a shared value whose type is `Copy` or a handle aggregate is read as a value, so `match cur.next { Some(nxt) => cur.next = nxt.next … }` works. For other `mut` fields, a conflict through the same handle is a compile error, and only a conflict through another handle is a runtime check.
2. **D2, closure kinds** (§9.4, §9.6). Function types are `Fn`, `MutFn` or `OnceFn`, so whether a function value may be called twice is known from its type. The capture prefixes `own |x|`, `ref |x|` and `mut ref |x|` are removed.
3. **D4, failure in `par {}`** (§11.7). No branch is cancelled. Every branch runs to completion, and the source-earliest error is returned. `Cancellable`, `#[derive(Cancellable)]` and `collect_all*` are removed. Cooperative cancellation at I/O calls is planned for M4.
4. **D6, sends and receives keep their order** (§11.2, §12). Two sends to the same resource conflict, and so do two receives. A resource rooted at a value (a channel, a connection, a file) is keyed by that value.
5. **Clarification: only bindings move** (§4.6). A pattern that binds nothing by value moves nothing.
6. **Follows from the review's batch and D6, adopted at the same time** (§4, §5.7, §6.3, §9.3, §9.5, §11.1–§11.3, §11.6, §11.7, §12, §13).
   - There is no free `spawn`. Tasks start only in `par {}`, `par for` and `TaskGroup.spawn`.
   - `par { e1, e2 }` is a comma-separated list of branch expressions whose value is the tuple of their values, and `par for x in it { body }` is one branch per element, whose value is a `Vec`.
   - `TaskGroup.spawn` borrows its receiver (`self`), so a group can be passed borrowed to the functions that spawn into it.
   - The `with _` annotation is removed: a non-escaping function parameter's effects come from the argument at each call.
   - `par struct` and `par enum` are renamed `sync struct` and `sync enum`, since `par` now names the fork-join constructs.
7. **Consistency with the design.md rewrite** (§1.1, §4.6, §4.7, §5.2, §5.3, §5.10, §6.1, §6.3, §7.4, §7.7, §7.11, §8.3, §9.1, §10), from the review thread's answers in `review/design-rewrite/DECISIONS.md`.
   - A `Fn` closure whose captures are all `Copy` is `Copy`.
   - `for x in e` consumes an `Iterator` and borrows anything else through `Iterable`.
   - §4.7's example uses D8's `Add[Rhs = Self]` with `Output`.
   - `StringSlice` is `Str`. A view of static data, such as a string literal typed `Str`, has no origins.
   - A `let … else` initializer's temporaries drop before the `else` block.
   - A `Drop` body may panic, since a panic aborts and `panics` is default-permitted.
   - The short-circuit operators are `and`, `or` and `??`.
   - `sync` fields are never `mut`; they must be `CrossTask`, and mutation goes through `Atomic[T]` and `Mutex[T]`. One error code, `E_NOT_CROSS_TASK`, covers any value that may not enter a task.
   - A `frozen` handle is not counted, so a closure that captures one is a view (§5.7).
   - A handle passed to a borrowed parameter is borrowed and not counted (§6.1). A deadlocked `recv` on a single-threaded target panics (§10.1).
   - Over a borrowed scrutinee a `Copy` part binds by copy (§4.6), and a `ref` to a `Copy` value is read wherever the value is expected (§5.10). Both matter more under D5, where most parameters are borrowed.
   - `errdefer` runs on every failure return, a tail `Err(...)` and `return None` included (§7.7). The panic handler is enabled by `#[panic_handler]` alone (§10.2).
8. **D5, borrow-by-default parameters** (Gowtham, 2026-10-07 18:26Z) (§3.1, §3.6, §4.1–§4.3, §4.7, §5.4, §5.9, §7.4, §9.5, §9.6). A bare parameter `x: T` borrows (for a `Copy` type it is a copy); `x: own T` is owned and the callee drops it; `x: mut ref T` is unchanged. Receivers are `self` (borrowed), `own self` and `mut ref self`. Only the spelling changes: every parameter still has one declared mode, and §4.2's rule for owned parameters is unchanged. The pins keep the earlier spelling until the `karac fix` migration rewrites them.

---

## 0. Scope and conventions

**This file is normative for:**
- values and moves;
- places;
- parameters, calls and patterns;
- references and views;
- sharing;
- destruction;
- evaluation order;
- closures;
- panics;
- concurrency safety;
- the soundness defaults of effects.

**`design.md` stays normative for** syntax, types and inference, traits, generics, modules, numerics and stdlib APIs, wherever it does not contradict this file.

**Words.**
- **Error** means a compile-time error that every command reports: `check`, `build`, `run`, `test`. There is no command that tolerates it.
- **Panic** is defined in §10.
- **Unspecified** means the result may differ between runs or backends, and a program must not depend on it.

**Every rule is pinned.** A rule is normative only if at least one pinning program exercises it. The corpus runner checks every pin on every backend.

**Implementation.** This is the contract for the v2 middle end (`--core=v2`) and the MIR interpreter. The legacy backend diverges in the places Appendix A lists, and it will not be fixed.

---

## 1. Values

**1.1 `Copy` types.**
- The primitives (integers, floats, `bool`, `char`).
- `Array[T, N]`, tuples, `Option[T]` and `Result[T, E]` when their parts are `Copy`. (`Result` added by Gowtham, 2026-10-09.)
- User types with `#[derive(Copy)]`, which the compiler checks field by field.
- `ref T`, but not `mut ref T`. Copying a shared reference gives a second reference to the same place, with the same origins (§5.3). So `let u = x;` with `x` bound by `ref` makes `u` a reference too, and moves nothing. The exception is a reference to a handle aggregate (§6.1), such as a bare `head: Option[ListNode]` parameter: `let mut cur = head;` uses it as a value, so `cur` is an owned, counted copy and `cur = n.next` is an ordinary assignment. A `let mut` of a reference to a `Copy` value copies the value too (§5.10), so `let mut t = since;` with `since: ref i64` is an `i64` counter and `t = t + 1` assigns to it. A plain `let` stays a reference, which reads the same. (Clarified 2026-10-22; the `let mut` rule is what check and v2 have done since 83b41fb1d0.)
- A closure of kind `Fn` (§9.6) whose captures are all `Copy`, `ref` captures included. A `MutFn` or `OnceFn` closure never is.
- `distinct type` does not inherit `Copy`.
- All of this is unchanged from `design.md` Part 6.

**1.2 Move-only types.** Every other type is move-only (§3). The shared handle types of §6 are the one exception: they are duplicated by counting, not by moving.

**1.3 `Clone`.** Duplication of a move-only value is written by the programmer as `.clone()`. The compiler never inserts a copy, a clone or a reference count to make a program legal.

**1.4 Drop glue.**
- A type **needs drop** if any part of it owns heap memory, holds a shared handle, or has a `Drop` body.
- A drop is **observable** if a `Drop` body or a shared handle is involved anywhere inside the value.
- The observable/unobservable distinction matters only for optimisation (§7.10).

---

## 2. Places

**2.1 What a place is.** A *place* is a root followed by a path of projections.
- **Roots:** a local binding, a parameter, or a temporary.
- **Projections:**
  - `.field`;
  - `.0` (a tuple element);
  - `[i]` (an index into a collection);
  - the implicit dereference of a `ref` or `mut ref`.

**2.2 Using a place as a value.**
- If the type is `Copy`, using the place copies it.
- If it is a shared handle, the use counts (§6.1).
- Otherwise the use is a **move** (§3), unless the context borrows it (a `ref` / `mut ref` parameter or receiver, or a borrowing operation).

**2.3 Initialization state.** For every place path and every program point, the compiler knows whether the place is initialized, moved, maybe-moved (moved on some paths) or partially moved. That state is what §3, §5 and §7 consult.

---

## 3. Moves

**3.1 Where a move happens.** In each of these positions, a move-only value moves:
- a `let` initializer;
- the right-hand side of an assignment;
- an argument to an `own` parameter;
- an `own self` (consuming) receiver;
- a `return` or a block's tail value;
- a field or element of a struct, tuple, array or enum literal;
- a capture by an escaping closure (§9);
- a pattern binding in move mode (§4.6);
- `for x in c.into_iter()`.

Whether an argument moves is decided only by the callee's declared parameter mode.
An operator is a call to the method its operand type's impl provides, so the same rule applies: the operands' modes are those declared by the impl method the operator resolves to (§4.7). `String`'s `+` is `fn add(self, other: String) -> String`, which borrows both, so `a + b` on `String` moves neither operand. Comparison operators borrow both. On `Copy` types the question does not arise.

**3.2 Use after move (C1).** Using a place that is moved, or maybe-moved, on any path reaching the use is error **E0500**. "Using" means reading it, borrowing it, moving it, or calling a method on it.

Pins:
- `err_use_after_move`: today a warning and a hidden copy; it prints `hi hi`.
- `err_maybe_moved`: today no diagnostic at all, an RC fallback note, and `hi hi`.

**3.3 Loops.** Moving, inside a loop body, a place declared outside the loop is E0500 unless every path back to the loop head initializes the place again. Pin: `err_moved_in_loop`; today there is no diagnostic.

**3.4 Reinitialization.** Assigning to a moved place makes it initialized again. Pin: `ok_reinit`. A root moved as a whole is reinitialized only by assigning the whole root: assigning one of its fields (`eat(p); p.a = x;`) is an error, as in Rust, because the other fields would be left uninitialized. Only a field moved out on its own (§3.6) may be assigned back. (Clarified 2026-11-13, probe.)

**3.5 Conditional moves.** A place moved on some paths only is maybe-moved after the paths join.
- Using it there is E0500 (§3.2).
- At scope end it is dropped only on the paths where it is still initialized. A backend implements that with a drop flag where the paths cannot be told apart statically.
- Pin: `drop_conditional_move`.

**3.6 Partial moves (C4).** A non-`Copy` field, tuple element or enum payload may be moved out of an **owned local, pattern binding or `own` parameter**, unless the root's type, or any type on the path from the root to the moved part, has a `Drop` body.
- After a partial move, the root cannot be used, borrowed or moved as a whole. Its remaining fields still can.
- Assigning a value back into the moved field restores it, without dropping anything. The root is usable as a whole again once every moved part is restored.
- The fields that were not moved drop at the root's scope end (§7.9).
- Pins: `drop_partial_move`, `err_partial_then_whole`.

**3.7 Moves that are errors (C3).** It is an error to move a non-`Copy` value out of a place rooted at:
- a `ref` or `mut ref` parameter or binding, or a view (§5);
- a `shared`, `sync` or `frozen` value (§6);
- an index projection `v[i]` (already `E_INDEX_MOVE_NON_COPY`);
- a field of a type with a `Drop` body.

**The fixes:** `.clone()`, `mem.take(place)` (for `T: Default`), `mem.replace(place, value)`, `mem.swap(a, b)`, `Option.take()`, or `for x in c.into_iter()`.

Pins:
- `err_move_out_of_ref`: today a `borrow_projection_copy` warning plus a deep copy.
- `err_partial_move_drop_type`.

---

## 4. Parameters, calls and patterns

**4.1 Modes are declared and unchanged.**
- Parameter forms: bare `T` (borrowed; a copy for a `Copy` type), `own T` (owned), `mut ref T`, `Slice[T]`, `mut Slice[T]`. `ref T` in a parameter is a redundant spelling of bare `T`; `karac fix` removes it.
- Receivers: `self` (borrowed), `own self`, `mut ref self`.
- An argument to a borrowed parameter of type `T` may be a value or place of type `T`, or a `ref T` or `mut ref T`. The callee sees a read-only borrow for the call. Nothing moves and no handle is counted (§6.1); a temporary argument drops at the end of the caller's statement (§7.4).
- An `escaping` function-typed parameter (§9.3) is owned.
- Call sites carry `mut` markers (`design.md` Part 1½).
- `ref` is never written at a call site.

**4.2 Owned parameters belong to the callee (C2).**
- An owned parameter (`own T`, including `own self`) is a local of the callee's outermost scope, declared before the body in parameter order.
- The callee drops it at its scope end (§7.3), unless it moves it on.
- The caller has moved the argument (§3.1) and never touches it again. A temporary passed as an argument also belongs to the callee.
- A conditional move inside the callee uses a drop flag inside the callee.

This replaces D3.4 of the drop judgment (the caller dropping the argument when the call returns). In ordinary code the printed order is the same; what changes is who emits the drop.

Pins: `drop_callee_owns`, `drop_callee_returns`.

**4.3 Receivers on shared types.** A `shared` type's methods take a borrowed `self` only. This is unchanged apart from the spelling. The one exception is `impl Drop` (§7.11): its `fn drop(mut ref self)` runs once, when the last handle goes and nothing else can reach the value, so the unique borrow cannot alias. (Clarified 2026-10-19, B-2026-10-19-65.)

**4.4 Return values** move to the caller.

**4.5 Argument evaluation.** Arguments are evaluated left to right, after the callee expression and the receiver (§8).

**4.6 Pattern binding modes.** This covers `match`, `if let`, `while let`, `let` destructuring and `for` patterns. A `let` whose pattern is a single identifier, such as `let s = h.name;`, is not destructuring: its initializer is a move (§3.1), so on a `shared` or borrowed place it is the §3.7 error, fixed by `.clone()` or `let s = ref h.name;` (§5.1). (Clarified 2026-10-19, B-2026-10-19-62.) A single identifier initialized from a binding that is itself a reference moves nothing: `let m = r;` with `r` a bare parameter or receiver copies the reference (§1.1), so `m` is a `ref` too, and `let mut b = self;` is a `ref Self` whose mutating calls and part moves are the errors (§5.9, §3.7). (Clarified 2026-10-23, B-2026-10-22-33.) The same holds when the reference reaches the `let` through a `match`, `if` or block: if every result of it that does not diverge is a reference (a `ref` pattern binding, a bare parameter or receiver, a local that is a reference), the expression is a reference and nothing moves, so `let r = match rx { Some(ref r) => r, None => return -1 };` makes `r` a `ref` whose origins are the union of its results' (§5.3). If some results are references and some are owned values, the reference results are moves out of a borrow, the §3.7 error, fixed by `.clone()` there. (Ruled 2026-10-29, B-2026-10-28-25.) The mode of every binding is decided by the pattern and the scrutinee's type, never by how the arm uses the binding.

- **A `ref` or view scrutinee:** a binding of a non-`Copy` part is a `ref` into it, and moving it is an error (§3.7). A binding of a `Copy` part copies it, so `match shape { Circle { radius } => radius * radius, … }` on a borrowed `shape` needs no `*`.
- **A `mut ref` scrutinee** (a `mut ref` parameter or local, or a place reached through one and through no `ref`): a binding of a non-`Copy` part is a `mut ref` into it, so the arm may write through it (`match v { V.Table(m) => { m.insert("z", 99); } … }` on `v: mut ref V`), and moving it is an error (§3.7). While such a binding is live, §5.6 applies to the scrutinee. A binding of a `Copy` part copies it; to write the part, bind it `mut ref n` (`V.Num(mut ref n) => n += 1`). A place reached through a `ref` anywhere on its path is a `ref` scrutinee (§5.9). (Clarified 2026-10-22.)
- **A `shared` scrutinee** (a handle, or any place reached through one) counts as a `ref` scrutinee. A shared value's contents are only ever reached through a handle (§6.1), so nothing can move out of them. A plain binding of a part is therefore a `ref` automatically, and moving it is an error whose fix is `.clone()`. A binding that covers the whole handle copies the handle (§6.1). This is unlike a type with a `Drop` body (below), where a plain binding of a part still needs an explicit `ref`. A `mut` field of `Copy` or handle-aggregate type is the exception: it is read as a value (§6.2), so the scrutinee is a temporary.
- **An index place** (`v[i]`, or a field or element of one) is a `ref` scrutinee whatever its root, because nothing can move out of an index (§3.7): a plain binding of a non-`Copy` part is a `ref` into the element, and a write through it is §5.9's error, fixed by binding it `mut ref name` from a mutable place. (Ruled 2026-11-18, B-2026-11-18-47; this amends the earlier reading of an owned local's element as an owned scrutinee.)
- **An owned scrutinee** (a place rooted at a local or parameter the function owns, or a temporary, and not an index place):
  - A plain binding `name` of a non-`Copy` part **moves** that part out of the scrutinee on that path. That is a partial move (§3.6), or a whole move if the binding covers the whole value. The binding drops at the end of its arm or body unless moved on.
  - `ref name` **borrows** the part instead and leaves the scrutinee intact. `mut ref name` borrows it mutably and requires a mutable scrutinee.
  - **`_` never binds and never moves.** `let _ = x;` leaves `x` intact, and `match x { _ => … }` does not move `x`. `..` likewise moves nothing.
  - **Only bindings move.** A pattern that binds nothing by value, such as a unit variant (`if let Level.Info = lv`), a literal, a range, or a variant whose sub-patterns are only `_`, `..` and `ref` bindings, tests the scrutinee and leaves it intact. So does a whole `match` whose arms bind nothing by value.
- **A temporary scrutinee:**
  - In `match`, `if let` and `while let`, the temporary lives through the construct (§7.4). Whatever its bindings did not move drops at the end of the construct.
  - In `let`, the temporary ends at the `;`. The parts not bound (by `_` or `..`) drop there with the rest of it, so `let (a, _) = pair();` drops the second element at the `;`.
- **`Copy` bindings** copy, whatever the scrutinee.
- **A pattern over a type with a `Drop` body** may bind the whole value, but may not move a part out (§3.7).
- **`for x in e`** consumes `e` when its type is an `Iterator`: `for x in c.into_iter()` moves `c` and each item. Otherwise it borrows `e` through `Iterable`, and `x` is the iterator's item, `ref T` for the standard collections.

Pins: `ok_match_binding_modes`, `drop_match_scrutinee`, `drop_underscore`, `ok_pattern_binds_nothing`, `ok_let_copies_a_ref`, `err_mut_through_copied_self`.

**4.7 An impl's modes may be weaker than its trait's.** An impl method may declare any parameter, the receiver included, with the same mode as the trait method or a weaker one, in the order `own` → `mut ref` → borrowed (and `mut Slice[T]` → `Slice[T]`). It may never declare a stronger one.
- A call whose impl is known where it is checked (a concrete type, including an operator on one) uses the impl's modes.
- A call through a generic bound is checked against the trait's modes, so an argument the trait takes `own` is moved there. When the instance's impl borrows it instead, the moved value becomes a temporary of the call and drops at the end of the enclosing statement (§7.4).
- So `trait Add[Rhs = Self] { type Output; fn add(own self, rhs: own Rhs) -> Self.Output; }` and `String`'s `fn add(self, other: String) -> String` conform. `a + b` on two `String` locals moves neither (§3.1). Inside `fn sum[T: Add[Output = T]](a: own T, b: own T) -> T { a + b }`, both move.

---

## 5. References and views (C5)

**5.1 Where `ref T` and `mut ref T` may appear:**
- as a parameter type;
- as a return type, or inside one (`Option[ref T]`, a tuple);
- as the type of a local bound to a call that returns a reference, to `ref place` or `mut ref place` (a borrow of a projection of a named place), or to another reference;
- inside a view (§5.2).

**A borrow of a place is written with an operator.** `ref place` borrows a place for reading and `mut ref place` borrows it for writing (`let up = mut ref pool.members[i]; up.hits += 1;`). A `let` annotation states the type and never creates the borrow: `let p: mut ref P = w.p;` is an error, whose fix inserts `mut ref`, and the same holds for `ref`. `mut ref place` needs a writable place (§5.9) and moves nothing. The binding needs no `let mut` to write through it; `let mut` would only let it be rebound. While it is live, §5.6 applies. At a call argument the marker `mut` is the only spelling (`f(mut x)`, not `f(mut ref x)`). (Decided by Gowtham, 2026-10-15.)

**5.2 Views.** A *view* is any type that contains a `ref` or `mut ref` after generic substitution. Examples:
- `Slice[T]` and `Str`;
- iterators over a borrowed collection;
- borrowed structs (structs with `ref` fields);
- `Option[ref T]`;
- `Vec[ref T]`;
- a closure that captures by reference (§9).

A view borrows exactly like a reference.

**5.3 Origins.** Every reference or view value has a set of **origins**: the places it borrows from. Origins are computed inside one function body:
- projecting a place `p` borrows `p`;
- a call result borrows the origins of the arguments that the signature rule (§5.4) selects;
- a literal that builds a view takes the union of its fields' origins;
- branches take the union of their arms;
- a call with a `mut ref` argument (a `mut ref self` receiver included) whose pointee can hold a reference may store the other reference and view arguments into it, so the pointee's origins grow by theirs. `v.push(r)` on a `Vec[ref T]` is the common case.

**An argument contributes only where its type can go.** A closure or function-typed argument adds its origins (its captures') to a `mut ref` pointee only when that pointee's type can hold a value of the argument's type: a generic `F` that the pointee's type mentions (`Map[I, F]`), or a function type that appears in it (`Vec[Fn() -> i64]`) when the argument goes to an `escaping` parameter. A non-escaping function-typed parameter (§9.3) cannot be stored, so it adds nothing to any pointee (review-thread ruling 2026-11-27, cs.331). It adds them to a call result under §5.4 only when the result's type can hold it the same way. So a lazy adaptor's result holds its closure's loans (`it.map(|x| x + t)` borrows `t` while the adaptor lives), while `it.find(|z| *z == t)` and `p.next_if(|y| y > x)` take none: `find`'s result borrows only what the receiver's items borrow, and `p`'s type mentions no closure type for `next_if` to store into. The test reads the signature alone, after substitution, so no body changes a caller's borrows (review-thread ruling 2026-11-16, extending B-2026-11-10-24 and B-2026-11-15-154 past the `Fn -> bool` case). A closure whose own signature can hand a borrow back (its result type can hold a reference, or it takes a `mut ref` to a value that can hold one) keeps the general flow, so `it.find_map(|x| w.first())` still borrows `w`; a closure's signature is the one its body gives it in the caller, so this reads nothing outside the caller (B-2026-11-16-42).

**A borrow through a reference is not a borrow of the reference.** A borrow of a place reached by dereferencing a reference local `r` borrows what `r`'s value borrows (`r`'s origins), at the projected path, and not the local `r`. That covers `mut ref r.f`, `ref r.f`, and a pattern binding or call result reached through `*r`. So `r` may be reassigned while that borrow is live. Reassigning `r` changes only which value `r` holds, and the earlier referent stays borrowed until the borrow's last use, under §5.6. Until `r` is reassigned, using `*r`, or a place through it, while such a borrow is live is still a §5.6 conflict, and a reborrow from a `mut ref` stays exclusive. So a cursor can walk to a list's tail: `let mut tail = mut ref list; while let Some(n) = tail { tail = mut ref n.next; } *tail = rest;`. This is the case Rust's non-lexical lifetimes accept. A reborrow returned on one branch, with the reference used again on the other (NLL "problem case #3"; #4 is the cursor case above), is accepted too: a loan is live only at points from which a use of it is reachable, and the returned borrow's use is not reachable from the other branch, which is the answer Polonius gives. It stays refused when the reborrow is used after the write on any path: returned after it, used after the join, or returned in a loop whose next round writes (review-thread ruling 2026-11-27, cs.345, measured on karac's location-sensitive liveness). (Decided 2026-11-10 by the review thread, on the drop schedule's proposal. B-2026-11-09-45. Pins: `ok_mut_ref_cursor_walks_to_tail`, `ok_ref_cursor_rebinds`, `err_cursor_used_while_reborrow_live`.)

**Static data has no origins.** A view of data that lives for the whole program, such as a string literal typed `Str` or a `Slice` of a constant, borrows nothing, so none of §5.5–§5.7 limits it.

**A literal where a reference is expected is static.** A literal (string, integer, float, `bool` or `char`) checked against `ref T` is a `ref T` to a constant `T` in static data, not a temporary. Like a `Str` literal, it borrows nothing, so `m.get(k).unwrap_or("")`, `counts.get(k).unwrap_or(0)` and `m.get(k) ?? ""` may be bound, kept and returned. The constant is never dropped and never reachable mutably: a literal checked against `mut ref T` is a temporary, and §5.5 applies. Only literals are promoted. An f-string, `String.new()` or `Vec.new()` in a `ref` slot is a temporary. (Decided by Gowtham, 2026-10-10.)

Only a value whose type can hold a reference has origins: a reference, a view, a closure, and an aggregate or collection containing one. A type the compiler cannot see into counts as one that can; `TaskGroup` is such a type, because it holds its tasks' closures. So an `i64` copied out through a reference borrows nothing.

**5.4 The signature rule.** For a function that returns a reference or a view:
- if it has a `self` or `mut ref self` receiver, the result borrows from `self` only;
- otherwise, the result borrows from every borrowed parameter of a non-`Copy` type, every `mut ref` parameter and every view parameter. A view parameter contributes its argument's origins (what the argument views), not the argument's place, so a `Str` local passed to it may be reassigned while the result lives (review-thread ruling 2026-11-27, cs.363);
- with no such parameter, the result borrows nothing, so the body may return only a value with no origins: static data (§5.3) or a collection that holds no reference. Returning a reference or view of anything else is an error. So `fn unit(metric: bool) -> Str { if metric { "km" } else { "mi" } }` is accepted (review-thread ruling 2026-11-27, cs.364).

The body is checked against the rule. A function that needs a different relation must be restructured or return an owned value.

**Items borrow what the receiver borrows.** For a method with a `ref self` or `mut ref self` receiver whose result type contains a reference only through a type parameter of the impl or an associated type (`T`, `Self.Item`, `I.Item`), and not through a `ref` written in the signature or a named type that declares a `ref` field, the result borrows what `self`'s value borrows (its origins, §5.3), not the receiver place. So two `it.next()` results can be live together, and both borrow the collection `it` iterates; `last`, `nth` and `find` can return items. The body is checked against this: the result may hold only references reached through `self`'s own `ref` fields, so an iterator whose items point into itself (a lending iterator) is an error at the return. A `ref` written in the signature keeps the rule above: `peek(mut ref self) -> Option[ref Self.Item]` borrows `self`. `Option.as_deref` and the library-internal view trait behind it are the other exception: their result is a view of the receiver's own value (a `String`'s text, a `Vec`'s elements), so it borrows the receiver place, as a `ref` in the signature would (review-thread ruling 2026-11-11, B-2026-11-11-3). (Decided by Gowtham, 2026-10-09.)

**Results borrow what a view parameter views.** When a parameter or receiver (bare, `mut ref` or `self` / `mut ref self`) has a view type, a type that declares `ref` or `Str` / `Slice` fields such as `struct Cursor { src: Str, pos: i64 }`, and the result's reference comes only through a view type (`Str`, `Slice[T]`, a named view type whose views are `Str` or `Slice` fields) and not through a `ref` written in the signature or a `ref` field, then that parameter contributes what its value borrows (its origins, §5.3) to the result, not the parameter place. So `fn parse_until(c: mut ref Cursor, stop: char) -> Str` returns a slice of the text `c.src` views, `c` stays usable, and two results can be live together while `c` keeps advancing, as Rust's `fn f<'a>(c: &mut Cursor<'a>) -> &'a str` allows. The body is checked against this: the result may hold only views reached through the parameter's own `ref`, `Str` or `Slice` fields, so returning a view of a field the parameter owns (a `String` or `Vec` field) is an error at the return. A `ref` written in the signature keeps the rule above: `fn pos_ref(c: mut ref Cursor) -> ref i64` borrows `c`. So does a result that holds a `ref` field, which may hold the parameter's own reference: `fn hold(c: mut ref Cursor) -> Hold`, with `struct Hold { c: mut ref Cursor }`, borrows `c`, as `by_ref` borrows its iterator. This is the parameter form of the item rule above (decided by Gowtham, 2026-11-13, on the probe's parser cells. B-2026-11-13-79. Pins: `ok_view_param_results_live_together`, `ok_view_receiver_results_live_together`, `err_view_param_returns_owned_field`, `err_view_param_ref_result_borrows_param`, `err_view_param_result_outlives_text`, `err_view_param_result_holding_a_ref_borrows_param`).

No body-dependent precision is allowed. `design.md` Part 3's tracing of private function bodies is removed, so a function's borrow contract cannot change when its body changes.

Pins:
- `ok_ref_self_wins`: the temporary argument does not limit the result.
- `err_ref_from_temp`.

**5.5 Borrows root at named places.**
- A reference or view whose origin is a temporary must not outlive the statement that created the temporary.
- There is no temporary lifetime extension. Bind the temporary to a variable first.
- Pin: `err_ref_from_temp`.

**5.6 Exclusivity inside a body.**
- While a `mut ref` borrow of place `p` is live, no place overlapping `p` may be used except through that borrow.
- While a `ref` borrow of `p` is live, `p` may not be written, moved, mutably borrowed or dropped.
- **Overlap:** a place overlaps its prefixes and its extensions. Distinct fields do not overlap. Any index projection overlaps the whole collection.
- **Liveness:** a borrow is live from its creation to its last use. Unlike drops, this is non-lexical, because when a borrow ends cannot be observed.
- **Calls (two-phase borrows):** in any call, the borrow for a `mut ref` argument, a `mut ref self` receiver included, starts after every argument is evaluated. So `v.push(v.len())` and `insert(nodes, nodes[root].left, v)` are legal. A later argument may read the place; one whose value still borrows the place when the call starts is an error. (Extended from receivers to every `mut ref` argument by Gowtham, 2026-10-08.)

**5.7 Where a view may not go.** A view may not be stored in, or flow into:
- a field of a `shared`, `sync` or `frozen` type;
- a global;
- a channel;
- an escaping closure (§9.3), except one that is the function's result: a returned closure that captures a view is a view result, which §5.4 allows and which carries the view's origins, so `fn mk(s: Str) -> Fn() -> i64 { || s.len() }` is accepted and `mk(t.as_str())` may not outlive `t` (ruled 2026-11-13, probe). A borrowed parameter (a bare non-`Copy` parameter or a `mut ref` one) counts as a view here: the returned closure captures the reference the parameter holds, so `fn mk(p: String) -> Fn(String) -> String { |s| f"{p}{s}" }` is accepted and `mk(name)` may not outlive `name`, exactly as when the capture reaches `p` through an inner closure. To return a closure that may outlive the argument, take `own p` (review-thread ruling 2026-11-26, probe H14). Cloning `p` into a local inside the body makes the closure own its copy, but the caller reads the signature alone (§5.4, §9.4), so `mk(name)` still may not outlive `name` (review-thread ruling 2026-11-27, cs.414b);
- the function's result, except as §5.4 allows.

A view **may** enter a branch of `par {}` or `par for`, or a `TaskGroup` task that joins inside the scope of every origin (§9.5).

**5.8 Views in generic code.** A generic parameter may be instantiated with a view.
- The checks of §5.6–§5.7 run on the monomorphised instance.
- An instance whose body stores a view-typed value somewhere a view may not go is an error. It is reported at the instantiation site, with a note at the generic body's line.

**5.9 Nothing is written through a `ref`.** A place whose path dereferences a `ref` is read-only. That covers a borrowed parameter or receiver (bare `T`, `self`), a `ref` pattern binding, the item of `for x in c` (§4.6), a `ref` returned by a call, and a local bound to any of these. Such a place may not be:
- assigned or compound-assigned;
- mutably borrowed: a `mut ref self` receiver, an argument marked `mut`, a `mut ref name` binding or a `mut ref place` expression;
- moved out of (§3.7).

**The exception** is a `mut` field of a `shared` value. It is writable through any handle, however the handle was reached, under §6.2's flags; that is why a shared type's methods can take a borrowed `self` (§4.3).

**The fixes:** declare the parameter `mut ref T` and mark its call sites `mut`; iterate with `c.iter_mut()`; bind with `mut ref name` from a mutable owned scrutinee; or borrow with `mut ref place` from a writable place.

Pins: `err_write_through_ref`, `ok_shared_field_through_ref`.

**5.10 Reading a `Copy` value through a reference.** A `ref T` or `mut ref T` whose `T` is `Copy` is read as a `T` wherever a `T` is expected: an operator operand, an argument, a `let` with a `T` annotation, a field or element of a literal, a return value. Nothing is moved and the reference stays usable. `*r` writes the read explicitly. So `for x in v { total += x }` over a `Vec[i64]` needs no `*`, and neither does a bare parameter of a `Copy` type, which is already a copy (§4.1).

**A closure's parameters follow the same rule.** A closure parameter takes its type from the function type it is checked against, after substitution, and is then an ordinary bare parameter. So when the item is `Copy`, a predicate gets a copy: in `(1..n).find(|j| w[j] == 13)` and `s.chars().filter(|c| c == 'Q')`, `j` is an `i64` and `c` is a `char`. Writing `*j` or `*c` there is an error, as it is on a named function's `c: char`, and its machine-applicable fix removes the `*`. When the item is already a `ref T`, as with `v.iter().filter(|x| …)`, `*x` is the explicit read and `x` alone also works. The library declares every predicate with a bare `Self.Item` (`docs/library/iterators.md`); `ref Self.Item` would mean the same thing (§4.1). The type of a closure parameter never depends on which backend or pipeline checks it. (Decided 2026-10-19 by the review thread, on Gowtham's instruction to make the call. B-2026-10-13-6 and B-2026-10-13-32.)

---

## 6. Sharing (C7)

**6.1 `shared struct` and `shared enum`.** These have reference semantics within one task, and their count is not atomic.
- Using a handle as a value (assigning it, passing it to an `own` parameter, storing it, returning it) **increments** the count, including when the handle is read from a borrowed place. The source stays usable. Passing a handle to a borrowed parameter borrows it and counts nothing.
- Every binding, field or temporary holding a handle **releases** it when that holder is dropped, under §7.
- The object's `Drop` body and fields run when the count reaches zero.
- An `Option`, a `Result` or a tuple whose parts are only handles, Copy values, and further such `Option`s, `Result`s and tuples (`Option[Node]`, `(Node, i64)`, `Option[(Node, Node)]`, `Result[Node, i64]`) is a **handle aggregate**. It is duplicated the same way: using it as a value increments every handle inside it, the source stays usable, and each copy releases its own handles when dropped. So `cur = node.next` walks a list without `.clone()` (decision 2026-10-06).
- Any other type that contains a handle, a user `struct` or `enum` or a `Vec[Node]`, is an ordinary move-only value. Moving it moves the handle without counting; `.clone()` increments.

**6.2 `mut` fields of a shared value** (amended 2026-10-07, D1).
- **`Copy` and handle-aggregate fields are read as values.** Reading a `mut` field whose type is `Copy` or a handle aggregate (§6.1) copies it, or counts its handles. That includes reading it as a `match`, `if let` or `while let` scrutinee. No borrow is held, so the field may be assigned while the copy is in use. So `match cur.next { Some(nxt) => { cur.next = nxt.next; } None => {} }` is legal: the arm works on a counted copy of the field. This is the `cur = node.next` rule of §6.1, applied to `match`.
- **Other `mut` fields are borrowed.** This covers a `Vec`, a `String`, a user struct, or any type that is neither `Copy` nor a handle aggregate.
  - Projecting a `ref` into such a field holds a read borrow of it while the reference is live.
  - A `mut ref`, including a `mut ref self` method call on the field, holds a write borrow.
  - A `match` or `for` over the field holds a read borrow for the whole construct.
- **A conflict through the same handle is a compile error.** Suppose the conflicting access reaches the field through the same handle place as the live borrow: the same local, parameter or `self`, not reassigned in between. Then writing the field, or taking a write borrow of it, while the borrow is live is an error. The borrow checker finds it as in §5.6. The common case is pushing to `self.items` inside `for x in self.items`.
- **A conflict through another handle is a runtime check.** Two different handles may name the same object, and the compiler cannot always see that. So each `mut` field of a type that is neither `Copy` nor a handle aggregate carries a borrow flag. A conflicting access through another handle is a **panic** (§10.1).

Pins: `ok_shared_peek_then_mutate`, `err_shared_field_same_handle`, `panic_shared_field_alias`.

**6.3 Across tasks.** Shared handles never cross a task boundary (`E_NOT_CROSS_TASK`).
- A function value is `CrossTask` only when everything its environment reaches is, through any depth of nested closures and erased `Fn` / `MutFn` / `OnceFn` values. A closure that captures a `shared` value cannot be spawned, captured by a spawned closure, or passed as a server handler, since a server runs its handler in a task per connection. State that tasks share is a `sync` type with `Mutex[T]` or `Atomic[T]` inside (B-2026-10-26-13, ruling 2026-10-26). This holds on one worker as on many: the rule is about the task boundary, not the thread count.
- **An erased function type, or a `dyn` type, is not `CrossTask` unless it is marked** (B-2026-11-01-26, ruling 2026-11-01; `dyn` views B-2026-11-02-12, ruling 2026-11-02). The bullets below are written for function types; `dyn T` / `dyn T + CrossTask` follow them the same way, including the absence of a view carve-out. Once a closure's type is erased to `Fn` / `MutFn` / `OnceFn`, by a parameter, a return type, a field or an element type, its environment is out of sight, as a `dyn` value's concrete type is. So it follows the `dyn` rule (`design.md` § Crossing tasks):
  - `Fn(A) -> R` is not `CrossTask`, and neither is any type that contains one (`Vec[Fn(Event)]`, `Option[OnceFn()]`, a struct with such a field).
  - `Fn(A) -> R + CrossTask` is. The marker follows the return type and precedes the effect clause, as in `dyn T + CrossTask with E`: `Fn(Event) + CrossTask with E`. The same holds for `MutFn` and `OnceFn`. It binds to the nearest function type, so `Fn() -> Fn() + CrossTask` marks the inner one; parenthesize to mark the outer.
  - Each coercion into a marked type checks the environment by the bullet above, at the coercion. That is where an unsound capture is reported.
  - A local bound directly from a closure literal, a named function, or a method path in the same body is not erased: its environment is visible and is checked as the literal's. So `let f = || k + 1; tg.spawn(|| f())` needs no marker, and neither does `let f = sq; par { f(2), f(3) }` or `let g = i64.abs;`, whose environment is empty. An annotation erases it: `let f: Fn(i64) -> i64 = sq;` is out of sight (B-2026-11-25-43).
  - A value whose type holds an unmarked function type at any depth (`Vec[Fn() -> i64]`, `Option[OnceFn()]`) is out of sight, and so is a `let mut` local of such a type, since what is pushed or assigned into it later is not followed. Coercing either into a marked type is refused; mark the local's type instead (`let mut hs: Vec[Fn() -> i64 + CrossTask]`), and each push is then checked as a coercion (B-2026-11-02-14).
  - The marker takes part in inference: a type parameter is solved from the argument's own type, never from a marked expected type, so `id(mkf(..))` is an unmarked `Fn` and its coercion into a marked `let` is checked (and refused when its environment is out of sight). A generic call's result reaches whatever its arguments reach; `collect()` into a marked collection checks each item as a push; and an argument passed `mut` whose type is marked is a coercion target for the call's other arguments (`mem.replace(mut f, g)`) (B-2026-11-02-15).
  - Stated once for every path: wherever a value flows into a slot whose type, after generic substitution, holds the marker, that flow is a coercion and is checked. This covers each call argument against its parameter's substituted type (free functions, methods and associated functions of generic impls, bodiless natives), each closure body's result against its substituted return type, and each write through a marked `mut` argument (B-2026-11-02-18).
  - There is no view carve-out. The race this closes is two tasks calling one function value through views, so an unmarked function type may not reach a task or a `par` branch even as a view. It applies at every site `CrossTask` governs: spawn and `par` captures, task results, channel sends, `sync` fields, `CrossTask` supertraits, `with_provider` (§14.9), and handler parameters. Auto-parallelization uses the same test, so a loop body that calls an unmarked function value stays sequential.
  - The fix-it adds `+ CrossTask` to the declaring type.
- `sync struct` and `sync enum` (formerly `par struct` and `par enum`) use an atomic count. Their fields are never `mut` and must be `CrossTask`; mutation goes through `Atomic[T]` and `Mutex[T]`, whose methods borrow.
- `frozen T` is read-only and may be shared by any number of tasks.

**6.4 No implicit sharing.** The compiler never turns an owned value into a shared or atomically counted one. `design.md` Part 4 (RC fallback) and the automatic promotion of Rc to Arc are removed. Where the fallback would have fired, the program has an E0500 (§3.2) or an escaping capture (§9.3).

**6.5 Cycles.** A cycle of strong handles is never freed. `weak` fields break cycles, and reading one yields `Option[T]`. This is unchanged.

---

## 7. Destruction (C6; supersedes the drop judgment §0)

**7.1 What is dropped.** At the end of its scope (§7.2), every holder that is still initialized is dropped. Holders are:
- locals;
- owned parameters (in the callee);
- move-mode pattern bindings;
- temporaries;
- a closure's captured values (dropped with the closure);
- the fields of a value being dropped.

A moved or maybe-moved holder is dropped only on the paths where it is still initialized (§3.5). Drops are not uses: a drop of a maybe-moved place is never E0500. A returned value is moved out of its binding before the scope's drops run, so the returning function does not drop it.

**7.2 When: at scope end, never at last use.** The scopes are:
- a block's closing brace;
- the end of a `match` arm, `if let` body or `while let` body;
- the end of each loop iteration;
- the end of a closure body or function body.

This holds for every value, observable or not; §7.10 is the only freedom.

**Loops.** Each iteration is its own scope. A place moved during an iteration and initialized again in the next one is tracked per iteration, so its drop at the end of each iteration runs only if it is initialized then. `continue` ends the iteration scope exactly as reaching the end of the body does.

Pins: `drop_scope`, `drop_nested`, `drop_loop`. Today they drop at last use; for `drop_scope` that is `d2 use1 d1 end` instead of `use1 end d2 d1`.

**7.3 Order: one LIFO per scope.**
- Bindings and `defer` / `errdefer` blocks are pushed in the order they are introduced, and popped in reverse at scope end.
- Pattern bindings belong to their arm's scope, so they drop before anything outside it.
- Parameters are introduced before the body, in parameter order, so they drop after the body's locals, last parameter first.
- **Shadowing ends nothing.** `let x = a(); let x = b();` leaves both values alive until the scope ends, where the second `x` drops first.

Pins: `drop_defer`, `drop_callee_owns`, `drop_shadowing`.

**7.4 Temporaries.**

| Where the temporary is created | When it drops |
|---|---|
| expression statement `e;` | at the `;` |
| `let` initializer | at the `;` (after the bindings take what they move) |
| argument passed to a borrowed or `mut ref` parameter or receiver, including an operator operand or index operand passed that way | at the end of the enclosing statement |
| argument passed to an **`own`** parameter | it is not a caller temporary: it moves into the callee, which drops it (§4.2) |
| `if` / `while` condition | after the condition is evaluated, before the branch |
| `let … else` initializer | before the `else` block runs, or at the `;` when the pattern matches |
| `match` guard | at the end of the guard |
| `match` / `if let` scrutinee | at the end of the whole construct |
| `while let` scrutinee | at the end of each iteration's body |
| block tail value | after the tail is computed, before the block's locals |
| `match` arm without braces (`p => e`) | as a block tail: after `e` is computed, at the arm's end |
| `return e` | after `e` is computed, before the function's locals and defers |
| `for` iterator | at loop exit |

When a temporary matches two rows, the row for the narrower construct wins: an argument to a borrowed parameter inside an `if` or `while` condition, a `match` guard, a `let … else` initializer or a brace-less arm drops where that construct's row says, not at the end of the enclosing statement. (Clarified 2026-10-19, B-2026-10-19-64.) The list is not exhaustive: the rule holds for every row, so the same argument inside a `match` / `if let` scrutinee, a block tail or a `return e` nested in a larger statement drops where that row says (review-thread ruling 2026-11-27, cs.561). Several temporaries that drop at the same point drop in reverse order of creation. Literal fields are not temporaries: they move into the literal.

Pins: `drop_temp_stmt`, `drop_match_scrutinee`.

**7.5 Assignment.** For `p = v`:
1. `p`'s operands are evaluated, then `v` (§8.2).
2. The old value of `p` is dropped, if `p` is initialized.
3. The new value is stored.

The same holds for a field or element place. Pin: `drop_assign`.

**7.6 Early exits.** `break`, `continue`, `return` and `?` run the drops and defers of every scope they leave, innermost scope first, each scope in its own LIFO order. Pin: `drop_early_return`.

**7.7 `defer` and `errdefer`.**
- A `defer` block runs when its scope ends, in its LIFO position.
- An `errdefer` block runs in its LIFO position only when the function returns the failure variant of its `Result` or `Option` return type, however that value was produced: `?`, `return Err(...)`, `return None`, or a tail `Err(...)`. Otherwise it is skipped.
- An `errdefer` belongs to its scope, like a `defer`. When that scope ends without a failure return leaving it (the block ends normally, or `break` or `continue` leaves it), the `errdefer` is discarded, and a later failure return of the function does not run it (review-thread ruling 2026-11-27, cs.581).
- Neither runs on a panic (§10).

Pin: `errdefer_only_on_error`. Today it prints `rollback` before `defer`.

**7.8 Inside a value.**
1. The type's own `Drop` body runs first, with every field still alive.
2. Then the parts drop:
   - **Struct fields:** reverse declaration order.
   - **Tuple elements:** last to first.
   - **Enum:** the active variant's payload, last to first.
   - **`Vec`, `Array`, and slices that own elements:** first index to last.
   - **`Option` / `Result`:** the payload, if present.
   - **`Map` / `Set`:** element order is unspecified (it follows iteration order); within an entry, the key drops before the value.
   - **`SortedMap` / `SortedSet`:** key order; within an entry, the key drops before the value (review-thread ruling 2026-11-27, cs.599).

The asymmetry is deliberate, and it is Rust's choice too. Fixed-shape parts (fields, tuple elements, payloads) drop in reverse of the order the type declares them, as locals drop in reverse of the order they are introduced; a literal that lists fields in another order changes nothing, as in Rust. Collection elements drop in index order, because a collection has no construction order to mirror once elements are pushed, inserted and removed.

Pins: `drop_aggregates`, `drop_user_body_first`.

**7.9 Partially moved values** drop their remaining parts in the §7.8 order, skipping the parts that were moved. Pin: `drop_partial_move`.

**7.10 Optimisation.** The program behaves as if every drop ran exactly where §7.2–§7.9 put it.
- A drop that is not observable (§1.4) is a plain memory free, and it may run at any point after the value's last use.
- An optimiser may never move, add or remove a `Drop` body call.
- An optimiser may remove a matched increment/decrement pair on a shared handle, but only if no count reaches zero at a different point as a result.

**7.11 `Drop` bodies.**
- Form: `fn drop(mut ref self)`. Any other receiver (`self`, `ref self`, `own self`) is refused with E_DROP_SIGNATURE_INVALID (review-thread ruling 2026-11-27, cs.613).
- A `Drop` body may panic. The panic ends the process like any other (§10.2); `panics` is default-permitted (§12).
- Its effects are charged to the scope that performs the drop (§12).

---

## 8. Evaluation order

**8.1 Left to right, everywhere.**
- The operands of a binary operator.
- A call: the callee expression, then the receiver, then the arguments.
- The fields of a struct literal, in **written** order.
- The elements of tuple and array literals.
- An index expression: the base, then the index.
- The interpolations of an f-string.
- A method chain.

Pin: `eval_order`.

**8.2 Assignment.** In `p = v` and `p op= v`:
1. The operands of the place `p` are evaluated once, left to right.
2. Then `v` is evaluated.
3. Then, in order: the bounds check, the read of the current value (for `op=`), the drop of the old value (§7.5), and the store.

Pins: `eval_order`, `ok_compound_assign_once`, `ok_assign_place_call_first`, `err_assign_place_call_then_value_reads`, `ok_assign_map_key_first`, `err_assign_map_key_moved_then_value_reads`.

**8.3 Short circuits.** `and`, `or` and `??` evaluate the right-hand side only when it is needed.

**8.4 No observable reordering.** An implementation may not reorder anything a program can observe:
- output and I/O;
- panics;
- `Drop` bodies;
- writes to shared or `mut` state.

Reordering that cannot be observed is allowed.

---

## 9. Closures

**9.1 Capture modes** are inferred per captured place, with disjoint field capture as in `design.md` § Captures ("Disjoint capture: closures capture places, not whole bindings"):
- **by `ref`** if the body only reads the place;
- **by `mut ref`** if the body mutates it;
- **by move** if the body moves it, if the closure escapes (§9.3), or if the place dies while the closure's borrow of it is still live (below).

A by-move capture of a `Copy` place copies it. A read-only capture of a `Copy` place is still a `ref` capture, so writing the place while the closure is live is an error (§5.6), never a silent read of a stale copy: in `for x in xs.iter().filter(|v| v < lim) { lim = lim - 1; }` the write to `lim` is rejected. To give the closure a snapshot, copy the value into a new binding first. (Decided by Gowtham, 2026-10-09.)

**A place that dies first is moved in.** Sometimes a `ref` or `mut ref` capture would outlive its place: the place drops at the end of its scope while the closure, or a group holding the closure (§9.5), is still live. Then the capture is by move instead, whatever the type.
- A non-`Copy` place is moved (§3), so a later use of it is E0500.
- A `Copy` place is copied, and it still counts as borrowed in the inferred mode until it dies. Writing it afterwards is an error (§5.6), and so is any use after a `mut ref` capture. So the closure never reads a stale copy, and the place never misses the closure's writes.
- So `while i < n { let c = i; tg.spawn(|| work(c)); i = i + 1; }` and `let name = req.name.clone(); tg.spawn(|| log(name));` compile.
- This applies to the captured place only. A captured view still borrows its origins, and they must outlive the closure.
- A place that outlives the closure keeps the capture inferred above.

(Decided by Gowtham, 2026-10-10.) `shared` and `sync` handles are counted. A `frozen` handle is never counted, so a closure that captures one is a view (§5.2, §5.7). Unlike the view result §5.7 allows, such a closure may not be returned: a frozen handle has no origin §5.4 can name, just as `return n` of the handle itself is refused (design.md § Frozen handles, property 3). Copy out the scalars the closure needs first (review-thread ruling 2026-11-27, cs.665).

**9.2 Closures as views.** A closure with any `ref` or `mut ref` capture is a view (§5). It can be called and passed down, but not stored where §5.7 forbids it.

**9.3 Escaping closures.** A closure **escapes** when it, or a value containing it, is:
- returned;
- stored in a struct field, a collection element or a global whose type is a function type (below). A closure held through a generic parameter, such as a lazy adaptor's `F`, does not escape: its holder borrows the closure's origins (§5.3) (review-thread ruling 2026-11-27, cs.670);
- passed to an `escaping` function parameter;
- sent through a channel.

An escaping closure captures every place by move. A captured place is then moved (§3), and using it afterwards is E0500. The fix is to clone before creating the closure. A borrowed parameter's place holds a reference, so moving it in moves the reference and makes the closure a view, which of the escapes above only a returned closure may be (§5.7).

A field or a collection element of function type is escaping by nature (`design.md` § Escaping function values), so a closure stored in one escapes even when the struct, tuple or collection is a local: `let h = Holder { f: || s.len() }` moves `s` in, and a `Copy` capture such as a counter is copied, so the enclosing function's own `n` does not see the closure's writes. Re-affirmed 2026-11-02 against the pin below (B-2026-11-02-32).

**A result that borrows the closure's own captures.** A call through a function value whose result is a view (`Fn(i64) -> ref i64`) may hand back a borrow of a place the closure owns, so the result borrows the function value it was called through (the local, field or element holding it), and that value must outlive the result (B-2026-11-19-96). Only a closure that owns a non-view capture (a by-move capture that is not itself a reference) and returns a view can do this; a closure whose captures are all by reference, or are moved-in references, hands back borrows of those origins, never of itself. Inside a generic body, which sees only `F`, the two kinds are told apart by the closure that instantiates `F`, so the erased function type records which kind it is. A lazy adaptor holding the first kind would be a lending iterator: its items would borrow the adaptor, which `Iterator.next` cannot express. Passing such a closure to an iterator adaptor is therefore refused at the adaptor call, naming the owned capture, rather than inside the library's body. So `(0..4).filter_map(|s| v.get(s)).sum()`, with `v` a local the closure borrows, compiles, and the same chain returned from the function that owns `v`, which moves `v` into the closure, is refused (review-thread ruling 2026-12-04, kata 3404).

**Function-typed parameters** are non-escaping by default:
- the callee may call such a parameter or pass it to another non-escaping parameter, and nothing else;
- storing or returning it requires the declaration `f: escaping Fn(A) -> R`;
- there is no free `spawn`. Tasks start only in `par {}`, `par for` and `TaskGroup.spawn`, and none of them takes an escaping closure (§9.5, §11.1).

Pins: `err_escaping_capture_reused`, `err_store_nonescaping_param`.

**9.4 When captures drop.**
- A by-move capture moves the captured value into the closure when the closure is created.
- A closure's captures drop when the closure value drops, in reverse capture order, which is the order their names first appear in the body.
- A closure whose body moves a capture out has kind `OnceFn` (§9.6). Calling it consumes the closure: the moved capture goes where the body sends it, and the other captures drop at the end of that call, as the callee's locals would.
- A function value a call returns (`let f = mk(name);` with `fn mk(p: String) -> Fn(Str) -> String`) hides its captures behind its type, so its caller counts on its drop reading them. What it borrows (§5.3, §5.7) stays borrowed until it drops at the end of its scope, unless it is moved first (`drop(f)`) or its scope ends sooner. A capture that drops nothing does not shorten this, since the callee's body may gain one without the signature changing (§5.4: no body-dependent precision). This is the rule `impl Trait` results follow (design.md § `impl Trait`, "What the result borrows"). A closure made in the same body has captures its caller can see, so its borrows end at their last use. (Decided 2026-11-26 by the review thread. Pins: `a_returned_closure_borrows_until_it_drops`, `a_returned_closure_moved_or_scoped_ends_its_borrow`.)

**9.5 `TaskGroup` tasks borrow.** The closure passed to `TaskGroup.spawn` captures as §9.1 infers: by `ref`, by `mut ref` or by move, place by place. It is not escaping.
- `spawn` borrows its receiver (`self`), so a group can be passed borrowed to the functions and tasks that spawn into it, such as a server's request handlers. Spawns on one group are synchronized.
- The group then borrows the closure's origins (§5.3) until it drops. Dropping a group joins its tasks, so the drop is the borrow's last use (§5.6). The returned `TaskHandle` borrows nothing; it owns its task's result.
- So while the group lives, a captured place may not be written, moved or dropped, and a second task may not capture by `mut ref` a place another task already captured.
- A captured place that drops before the group, such as a loop-body local or a place declared after the group in the same scope (§7.3), is moved into the task (§9.1). Using it afterwards is E0500. To let the task borrow the place instead, declare it before the group, or put the group in an inner block.
- The origins of a captured view are not moved, so every origin must outlive the group.
- So a task spawned from inside another task (a request handler, say) takes that task's own locals by move: they do not outlive the group.
- This is §5.3's rule for a method that stores a reference in its receiver. Nothing about `TaskGroup` is special except that it holds references through a `ref` receiver.

Pins: `ok_taskgroup_borrows`, `err_taskgroup_write_while_borrowed`, `err_taskgroup_origin_declared_after`.

**9.6 Function types have a kind** (2026-10-07, D2).
- **`Fn(A) -> R`** may be called any number of times, through any access, `ref` included. Its call only reads the captures.
- **`MutFn(A) -> R`** may be called any number of times, and a call may mutate its captures. It can be called only through an access that is unique and mutable: a `let mut` binding (an `own` parameter, or a `MutFn` taken out of a collection or a field, is rebound first, `let mut f = f;`) or a `mut ref`. A call changes the binding's value, so it needs a mutable binding like any other mutation (review ruling 2026-11-24; design.md §7 Function types and kinds). A shared borrow of a `MutFn` (a `ref`, or a bare parameter) cannot call it, which rules out a call re-entering the same closure.
- **`OnceFn(A) -> R`** may be called once. The call moves the value (§3), so a second call is E0500.
- **Kinds of closures and functions.**
  - A closure literal gets the most permissive kind its body allows: `Fn` if it only reads its captures, `MutFn` if it mutates one, `OnceFn` if it moves one out. Writing a `mut` field through a captured `shared` handle (`cache.n = 1`, `cache.items.push(x)`) leaves the capture, the handle, as it was (§6.2), so it is a read and the closure stays `Fn`; assigning the handle itself mutates it (B-2026-10-26-10).
  - A named function is an `Fn`.
  - An `Fn` may be passed where a `MutFn` or `OnceFn` is expected, and a `MutFn` where an `OnceFn` is expected. Passing a closure where a more permissive kind is expected is an error that names the capture responsible.
- **Orthogonal parts.** The kind is independent of `escaping` (§9.3) and of the effect clause, so `escaping MutFn(Event) with writes(Log)` is one type.
- **Removed.** The capture prefixes `own |x|`, `ref |x|` and `mut ref |x|` are removed; capture modes are §9.1's. Write `.clone()` before the closure to give it its own copy.

Pins: `ok_closure_kinds`, `err_once_called_twice`, `err_fn_kind_mismatch`.

---

## 10. Panics and errors (C8)

**10.1 What panics:**
- `panic(...)`;
- a failed bounds check, including an index read `m[k]` of a key a `Map` does not hold (kind `index_out_of_bounds`);
- integer overflow in checked arithmetic, which is the default;
- division by zero;
- `unwrap` / `expect` on `None` or `Err`;
- a shared borrow-flag conflict (§6.2);
- a failed assertion;
- allocation failure;
- a channel `recv` that can never complete because no other task can run (deadlock, on a single-threaded target).

Stack exhaustion is not a panic: it aborts the process with no panic record and no panic handler. Whether a given recursion exhausts the stack is not specified, since an optimizer may remove frames (review-thread ruling 2026-11-16, B-2026-11-16-319). Because the process aborts, output still buffered in `stdout` is lost; a program that must keep its output flushes before deep recursion (B-2026-11-17-12).

**10.2 What a panic does:**
1. It writes the message, the source location and the error-return trace to stderr.
2. It runs the program's custom panic handler (`#[panic_handler]`), if there is one. A panic inside the handler ends the process at once.
3. It ends the process with exit code **101**.

**No** `Drop` body, `defer` or `errdefer` runs, and every other task ends with the process. `catch_panic`, `panic = "unwind"` and `extern "C-unwind"` do not exist.

Pin: `panic_runs_no_drops`. (The note that the interpreter ran the `defer` first is deleted: no lane does; review-thread ruling 2026-11-16.)

**10.3 Errors are values.** `Result` with `?` returns through the normal path, so drops, `defer`s and `errdefer`s run (§7.6–§7.7).

A `main` that returns `Err(e)` is an ordinary error exit: `main`'s drops, `defer`s and `errdefer`s run first, then `e` is written to stderr and the process exits with code **1**. Code 101 stays reserved for a panic, so a script can tell the two apart.

**10.4 Tests.** `karac test` runs each test in its own process, so a panicking test fails alone.

---

## 11. Concurrency (C9)

**11.1 Structured constructs only.**
- `par { e1, e2, … }` runs its comma-separated branch expressions concurrently; its value is the tuple of their values. A branch may be a block.
- `par for x in it { body }` runs one branch per element; its value is the `Vec` of the bodies' values, in iteration order. It may take a limit on the number of branches in flight (`design.md`).
- `TaskGroup` runs tasks that join when the group drops (§9.5).
- There is no free `spawn`.
- Automatic parallelisation of loops and of independent statements is an optimisation the compiler may apply under §11.5's rule; it is not a construct a program writes. Statement auto-parallelisation returned in M4 (redesign amendment, 2026-10-07; design.md § Automatic parallelism).
- **Progress between tasks.** "Concurrently" means interleaved, not necessarily in parallel. A task is guaranteed to let its siblings run only at a suspension point: a channel `send` or `recv`, a `Mutex` lock that waits, a join, I/O, a sleep, or any other call with `blocks` or `suspends`. A target may also run tasks on separate workers, and native does by default, one per core (`KARAC_THREADS=1` runs one; wasm has one); no program may rely on either. So a loop that waits for a sibling without suspending, such as `while not flag.load() {}`, is not guaranteed to terminate on any target. Wait on a channel or a join instead. This is the same rule `wasm_wasi` has always had (design.md §16), now stated for every target (review-thread ruling on B-2026-10-21-69).
- **No order between tasks.** Nothing orders two `TaskGroup` tasks' effects except a join, a channel message or a lock: a task may start before or after its spawner's next statement, and two tasks that both print may print in either order, interleaved line by line. A program, test or corpus expectation that depends on that order is wrong. Order the output through a join or a channel, or print only from one task (review-thread ruling 2026-10-26). A test that pins the one-worker executor's order runs with `KARAC_THREADS=1` and says so. Two `par {}` branches cannot both print: that is a conflict (§11.2).

**11.2 `par {}` branches must not conflict.**
- Two branches conflict when one writes, moves, mutably borrows or drops a place or resource that another reads or writes.
- Resources come from effects (§12).
- `println` has `writes(Stdout)`, so two printing branches conflict.
- Two branches that both `sends` to the same resource conflict, and so do two that both `receives` from it, because messages on one channel or connection have an order (D6, 2026-10-07). A branch that sends and one that receives on the same resource do not conflict.
- The iterations of a `par for` are branches of one block, so two iterations conflict by the same rule.
- A conflict is an error that names both accesses.
- **Elements of one collection are one place in v1** (ruling 2026-11-02, B-2026-11-01-40). There is no index-disjointness analysis yet, so two branches of a `par {}`, or two iterations of a `par for`, that write elements of the same `Vec` or `Array` conflict even when the indices differ (`{ v[0] = 1 }` and `{ v[1] = 2 }`). Split the collection first and give each branch its own part: `let (a, b) = v.split_at_mut(mid);`. Proving disjoint index ranges is scheduled in `deferred.md` § Auto-Parallel Loops over Provably-Disjoint Indexed Writes; when it lands, ranges it proves disjoint will not conflict. The element an iterator hands out is already split: in `par for x in v.iter_mut() { *x += 1 }` each iteration receives a distinct element, so writes through the loop variable do not conflict between iterations, as with `split_at_mut`'s parts. A write to `v[i]`, or any other access through `v` itself, in the body still conflicts (review-thread ruling 2026-11-25, probe wk49f).

Pin: `err_par_conflict` (already an error today, E0418).

**11.3 What may enter a task:**
- owned values (moved in);
- `frozen` and `sync` handles;
- views, into `par {}` branches and `TaskGroup` tasks only (§5.7, §9.5).

Shared handles may not.

**11.4 Panics** in a task end the process (§10), except in an isolating `TaskGroup` (§11.12).

**11.5 Automatic parallelisation** of loops, and of statements from M4, is an optimisation, and it may change nothing observable:
- the same output;
- the same values, bit for bit, including floating point;
- the same panics, both whether and where.

It applies only where the compiler proves all of that. In particular, it does not reassociate floating-point reductions. It does not parallelise a checked integer reduction whose prefix sums could overflow where the parallel partial sums would not.

The one opt-in exception is experimental: a loop marked `#[par_order_free]` leaves unspecified the order in which it adds elements to a collection, and nothing else ([design.md § Automatic parallelism](design.md#automatic-parallelism)).

**11.6 Data races** cannot happen in a program that compiles: §11.2–§11.3 plus the field rules of `sync` types guarantee it.

**11.7 Failure in `par {}`** (2026-10-07, D4).
- **`?` in a branch** keeps `design.md`'s block-piercing meaning. It ends that branch, running the branch's drops, `defer`s and `errdefer`s as an error exit (§7.6–§7.7). The error is returned from the enclosing function once the block is done.
- **`return` in a branch** is the same early exit as `?`, with any value: `?` is a `return` of the error. It ends that branch, running the branch's drops and `defer`s, and its `errdefer`s if the value is an `Err` (§7.6–§7.7), and the enclosing function returns the value once the block is done. `break` and `continue` cannot leave a branch; aiming one at a loop outside the block is an error (review-thread ruling 2026-10-22, B-2026-10-21-68 follow-up).
- **The branches after it are cancelled** (§11.9, from M4 item 5). When a branch exits early, every branch after it in source order (iteration order for `par for`) is cancelled; it stops at its next suspension point, if it reaches one. The branches before it run to completion, because one of them may still be the source-earliest exit.
- **When the block is done:**
  - If any branch exited early (`?` or `return`), the enclosing function returns the **source-earliest** one's value (for `par for`, the earliest in iteration order). That holds whichever exited first, so the result is deterministic. A branch cancelled after it cannot change that result. The block's other values, errors included, drop in reverse source order as the block is left (§7.6); a branch torn down by cancellation has no value.
  - Otherwise the block has its value, as `design.md` defines it.
- **A panic** in any branch ends the process (§11.4).
- **Removed.** `Cancellable`, `#[derive(Cancellable)]`, `collect_all` and `collect_all_vec` are removed. A block whose branches produce `Result` values without `?` already returns every result, in source order.

Pin: `par_error_runs_siblings`, `par_early_exit_cancels_later` (B-2026-11-07-38). `karac` checks the branches' results as they join, in source order, so it cancels the later branches once every branch before the exiting one has finished; §11.9's timing freedom allows that delay.

**The M4a rules (§11.8–§11.12).** Decided 2026-10-24: Gowtham chose teardown at the wait for cancellation and opt-in isolating groups for panics, and the rest are review-thread rulings (`review/m4a-spec-draft.md` in the shared folder). Each rule took effect when its M4 plan item landed (`review/m4-plan-2026-10-24.md`): §11.8 with items 2–4, §11.9 and §11.10 with item 5, §11.11 with item 6 and §11.12 with item 9. All five are in v1.

**11.8 Waiting: which calls suspend a task.**
- Every program runs as tasks. `main` is the root task, and `par {}` branches, `par for` iterations and `TaskGroup.spawn` closures are tasks.
- A call **suspends** its task when it waits on a timer, a channel (`send`, `recv`), a join, a held `Mutex`, or a socket (`accept`, `connect`, `read`, `write`, UDP `send` and `recv`, and the HTTP client's request), or a child process (`Child.wait`, `wait_with_output`, `Command.status` and `output`, and reads and writes on a child's pipes, buffered ones included). While the task is suspended, other tasks run on the same worker. These calls carry the `suspends` effect. They are the **suspension points** of §11.1, §11.9 and §11.11.
- Every other waiting call **blocks** its worker: file I/O and any `extern` call. These carry `blocks`. With one worker, a blocking call stops every task until it returns. With several workers (M4 item 10), the runtime may start another worker to make up for it.
- **`blocks` admits `suspends`.** Wherever a declared effect clause is a ceiling (a public function's `with`, a trait method's clause, an `escaping Fn(..) with ..` type), a declared `blocks(R)` also covers `suspends(R)`, so no existing declaration has to change. A public function that declares `blocks` may call a `suspends` callee, and a trait method declared `blocks` may have an impl that suspends. Declaring `suspends` alone is the narrower promise: the function never holds its worker while it waits, so it may not call a `blocks` callee.
- **Every body that may suspend is a coroutine** (the stackless transform, `docs/spikes/coroutines.md`), not only a function with network effects. This supersedes deferred.md's network-boundary-only lowering.
- **No rule about `ref` across a wait.** A task's frame never moves, and no frame is a value (§9.5), so a `ref` held across a suspension point needs no rule beyond §5.
- **Foreign calls do not suspend.** An `extern` call runs to completion on the worker that made it. Whether a task may resume on a different worker after a wait, and so whether a foreign library's thread-local state survives a wait, is settled with M4 item 10.

**11.9 Cancellation.**
- **Who cancels.**
  - An early exit in `par {}` or `par for` cancels the branches after it (§11.7).
  - `TaskGroup.cancel(self)` cancels every task in the group that has not finished.
  - A deadline that passes cancels the work it covers (§11.10).
  - Cancelling a task cancels the `par`, `par for` and `TaskGroup` scopes running inside it.
- **When it takes effect.** Only at a suspension point (§11.8), never in pure computation. A task that is already past its last wait completes and keeps its result: completion wins. A loop with no wait inside it cannot be cancelled.
- **How the task stops: it is torn down at the wait.** The suspended call does not return. The task ends there, as an error exit from every frame on its chain, innermost first: each frame's drops, `defer`s and `errdefer`s run as §7.6 and §7.7 say for a `?` exit. No other code of the task runs after the wait.
  - An `errdefer` without a binding runs on teardown. An `errdefer(e)` is skipped, because there is no error value for it to name: cleanup that must also run on cancellation goes in a plain `errdefer` or `defer` (review-thread ruling, 2026-10-25).
  - Every suspension point can be cancelled, including `sleep`, `recv`, `join` and a `Mutex` lock, none of which returns a `Result`.
  - **Except inside cleanup.** The body of a `defer`, an `errdefer` or a `drop` runs to completion on every exit, ordinary, `?`, panic or teardown, and its suspension points are not cancellation points. A cancellation that arrives while one runs takes effect at the task's next suspension point after it, and if the task has none left, completion wins: a task whose body returned keeps its value although its `defer` waited on a contended `Mutex` (review-thread ruling 2026-12-03, extending design.md's `drop` rule of B-2026-11-17-35 to `defer` and `errdefer`).
  - A cancelled `par` branch or `TaskGroup` task has no value, and its scope ignores it. `try_join` on its handle returns `Err(Cancelled)`; plain `join` on a cancelled task of an ordinary group panics, since there is no value to return (review-thread ruling).
  - No value of type `Cancelled` reaches the cancelled task's own code, and no library signature changes for cancellation.
  - The teardown runs the drops an error exit already runs, so no rule restricts what may be held across a wait. deferred.md's `CancelSafe` marker and `E_RAII_ACROSS_YIELD` are withdrawn.
- **What is not deterministic.** How far a cancelled branch got before it stopped depends on timing, so its effects up to that point may or may not have happened. The block's value does not depend on timing (§11.7).

**11.10 Deadlines.**
- `std.time.timeout(d: Duration, f: OnceFn() -> T) -> Result[T, TimedOut]` runs `f` as a task scope. If `d` passes first, the scope is cancelled (§11.9) and the call returns `Err(TimedOut {})`. Otherwise it returns `Ok` of `f`'s value. A `?` inside `f` behaves as in any closure.
- `TaskGroup.with_deadline(own self, d: Duration) -> TaskGroup` returns the group with a deadline: once `d` has passed, the group is cancelled.
- A socket's `set_read_timeout` also bounds a suspended read, which then returns `Err(TimedOut)`, the existing `NetError` arm.
- Deadlines nest, and the earliest deadline covering a wait is the one that fires.

**11.11 `select`.**
- The syntax is [design.md § `select`](design.md#select). Arms are `recv`, `send` or `after(d)`, with an optional `default`. The first arm to become ready runs, and the block's value is that arm's value.
- Each arm's pattern is irrefutable, as in `let`. It binds the operation's own result: `Option[T]` for `recv`, `Result[(), SendError[T]]` for `send`, `()` for `after`. The channel, value and duration expressions are evaluated once, in source order, when the `select` is entered, and `after(d)` counts from then.
- **Choosing an arm performs its operation.** The arm that runs has received or sent, and no other arm has. A send arm that is not chosen still owns its value, which drops as the `select` ends, after the chosen arm's body. Several such values drop in reverse source order, as temporaries do (review-thread ruling 2026-12-04, probe gen16). A closed channel makes its arm ready: `recv` gives `None` and `send` gives `Err(SendError.Closed(v))`, as the plain calls do.
- **When several arms are ready at once, the source-first ready arm wins.** That is deterministic, unlike Go's random choice. The fairness cost is accepted: order the arms to suit.
- A `select` with no `default` is a suspension point, and so a cancellation point (§11.9).
- `Receiver.recv_timeout(self, d: Duration) -> Result[T, RecvTimeoutError]` and `Sender.send_timeout(self, value: own T, d: Duration) -> Result[(), SendTimeoutError[T]]` arrive with it. Each behaves as a two-arm `select` of the operation and `after(d)`. `RecvTimeoutError` is `Closed` or `TimedOut`. `SendTimeoutError[T]` is `Closed(T)` or `TimedOut(T)`: `send_timeout` hands the value back either way (review-thread ruling; this replaces deferred.md's `Option[T]` and `Result[(), T]` shapes, which cannot tell a closed channel from a timeout).

**11.12 Task failure: isolating groups.**
- `TaskGroup.isolating(; limit: i64 = i64.MAX) -> IsolatingGroup` makes a group that contains its tasks' panics. It has `TaskGroup`'s methods, except that `spawn` returns `TaskHandle[Result[T, TaskFailed]]`, so `join` on its tasks returns `Result[T, TaskFailed]`.
  - `TaskFailed` is `Panicked { message, location }` or `Cancelled`. On an ordinary group, `TaskHandle.try_join(own self) -> Result[T, TaskFailed]` gives the same view, where only `Cancelled` can occur.
  - A task that panics in such a group is torn down like a cancelled task (§11.9): its drops, `defer`s and plain `errdefer`s run, an `errdefer(e)` is skipped, the groups the task made are cancelled, and its handle holds `Err(Panicked { .. })`. Pinned by `corpus/core/isolating_panic_ends_its_task`.
  - The group's other tasks run on.
  - An allocation failure (§10.1's `alloc_failure`) is such a panic when it is a size the program asks for: `with_capacity`, `reserve` and `reserve_exact` on `Vec` and `String`, `Vec.filled`, `Vec.resize` and `String.repeat`, with a count no buffer can hold ("capacity overflow") or one the allocator refuses ("out of memory"). The task's handle holds `Err(Panicked { .. })` with that message, so a request that asks for a huge buffer ends its own task. Memory running out anywhere else, in a vector's ordinary growth or a library native's own work, still ends the process: by then the heap itself may be what failed, and the teardown could not be trusted to allocate (B-2026-11-17-86). Pinned by `tests/isolating_alloc_failure.rs`.
- Everywhere else (`par {}`, `par for`, an ordinary `TaskGroup` and `main`), a panic still ends the process as §10.2 says.
- A server writes one isolating group per accept loop, so a bad request ends its own connection's task, not the server.
- In a program that makes an isolating group, every call that may panic gets the same exit a cancel point has, and the teardown leaves by it. A call that cannot panic (by the effects analysis) needs none.
- As of 2026-10-25 this runs on the MIR interpreter (c2f859dacc) and in built binaries (M4 item 9's compiled half). A panic inside a library native's work (a bounds check, a comparator `sort_by` calls) ends the native there, and its call leaves by the exit.

---

## 12. Effects: soundness defaults (C10)

The effect system is as in `design.md`, with four defaults made sound:

1. A call whose callee cannot be resolved statically has every effect.
2. An `extern` function must declare its effects; otherwise it has every effect.
3. A drop's effects are those of the dropped type's drop glue, transitively. They are charged to the scope where §7 places the drop.
4. Recursive functions get their effects from a fixpoint over the call-graph strongly connected component, starting empty and iterating to a fixed point. Callees are identified by definition id, never by name.
5. A resource rooted at a value, such as `sends(tx)` or `writes(self.cache)`, is keyed by that value for conflict checking (D6, 2026-10-07). Two channels, two connections or two files are two resources. When the compiler cannot tell whether two such values are the same, they conflict. A program-wide resource such as `Network` stays a capability ("may use the network"), not one shared key, so two calls on separate connections do not conflict.

**Effect polymorphism needs no annotation** (D6, 2026-10-07).
- A call through a non-escaping function-typed parameter has the effects of the argument passed at each call site, and they are charged to that caller.
- The effects of a generic call are computed on the monomorphised instance.
- A call through an escaping function value has the effects its type declares (`escaping Fn(Request) -> Response with reads(Db)`); storing a value whose effects exceed them is an error. With no effect clause, a call through it has every effect (default 1), except a call through the escaping parameter itself, or a local bound to it, during the callee's body, which is charged the argument's effects at each call site, as a non-escaping parameter is; once stored (a field, a collection, a global), a call through it has every effect (review ruling 2026-12-02, B-2026-11-27-21). Effect variables for stored callbacks arrive with the services track.
- The `with _` annotation is removed.

---

## 13. Not in the core (C11)

These leave the core and the v2 gate until after parity:
- GPU, tensors, autograd;
- dataframe, columns, Arrow;
- `comptime` beyond `#[derive]`;
- layout blocks;
- self-hosting;
- the WASM component model;
- SSO.

Plain `wasm32` targets stay. Named effect variables (`with E`) and `dyn` were on this list; both were brought into v1 by the v1 release checklist (2026-10-28) and are specified in `design.md`.

**A later-track feature that compiles today is a warning, not an error** (ruling 2026-11-02, B-2026-11-01-41). `#[gpu]` and `comptime` outside a `#[derive]` backer are accepted, run with the meaning they have today (a `#[gpu]` kernel runs on the CPU; a `comptime` function or block may be evaluated at run time), and draw the warning `later_track`, which names the feature and this section. Their behaviour is not covered by 0.8's compatibility promise.

---

## 14. Providers (brought forward from M4a, 2026-10-20)

Gowtham moved providers before M3 on 2026-10-20 ("Providers first") and chose their mechanism the same day (review-thread card, "Hidden parameter"; the options are in the shared folder's `review/providers-v2-design.md`). The surface is the one `deferred.md` describes. The mechanism replaces its counted handle and vtable, which v2 cannot have (§6, §13).

**14.1 Declarations.** `effect resource R: T1 + T2;` declares a provider-rooted resource whose providers must implement every bound. `effect resource R;` with no bound is annotation-only: it takes part in effects and conflicts but cannot be bound with `with_provider` (an error naming the missing bound). Program-rooted resources (`Env`, `Clock`, `RandomSource`) are declared by the library with a library trait each, and have a default provider (14.7).

**14.2 Calls on a resource.** `R.m(args)` calls the trait method `m` on the provider bound to `R`. The receiver decides the verb: a bare `self` is `reads(R)`, a `mut ref self` is `writes(R)`, and an `own self` method cannot be called through a resource (a provider is lent, never given). A method that no bound declares is an error at the call, even when the provider type in some binding has it: the bound is the interface, so a program is checked once, not per provider.

**14.3 The provider is a hidden borrowed parameter.** Every function whose effects include `reads(R)` or `writes(R)` takes one hidden parameter for each provider binding its calls can reach: the binding of `R` in scope, and through that provider's methods, the bindings in scope where it was bound (14.4), which a nearer binding of the same resource may shadow. Each is `ref P` if it is only read, `mut ref P` if it is written. A function that reaches `R` only through callees takes them too, and passes them on. Private functions get this from effect inference (§12); a public function's declared effects are part of its calling convention, so an undeclared `R` is the usual effect mismatch. Each function is specialised for each binding its parameters stand for, a provider type and the bindings its methods run with, as a generic is (§12, "computed on the monomorphised instance"). Taking such a function as a value captures the provider in scope, as a closure would (14.5).

**14.4 `with_provider[R](p, f)`.** `p` moves into the call, which owns it. `f` is a non-escaping closure. Inside `f`, `R` is bound to `p`, borrowed as 14.3 says, and the call supplies the hidden argument, so `R` is not among the enclosing function's effects. The value of the call is `f`'s value. `p` drops when the call returns, after `f`'s value is computed (§7). `P` must implement every bound of `R`. An inner `with_provider[R]` shadows an outer one for its extent. A provider's methods run with the bindings in scope where it was bound, the enclosing ones or the defaults outside every override, even when a nearer binding of the same resource shadows them, and never with its own binding: no call reaches the provider it runs in. In `with_provider[Stderr](x, || with_provider[Stdout](c, || with_provider[Stderr](y, || print("hi"))))`, `c.write` reaches `x` when it prints to `Stderr`, not the nearer `y`, and `y.write` reaches `c` when it prints to `Stdout`. So a fake that forwards to the resource it fakes (a tee) reaches the binding outside it, the real stream at top level. The effect view is unchanged: a function's effects are `reads(R)` or `writes(R)` on the resources it uses, and a provider's methods' are counted where the provider is bound (B-2026-11-25-50). Each binding whose provider uses a binding outside it is compiled as its own copy of the provider's methods, so these chains are bounded: the compiler accepts 16 bindings nested this way, each bound where the one before it is in scope and used by its methods, and refuses the 17th with `E_PROVIDER_NEST` (`E0425`) at its `with_provider` or `providers` block. A recursion that binds such a provider on every round (a tee bound again around each recursive call) would need one copy per round, so it is refused however deep it runs; bind the provider once, outside the recursion. Seventeen nested blocks written out reach the limit without recursion, and are refused the same way.

**14.5 A provider cannot leave its scope.** A closure that uses `R` captures the hidden reference, which is a view of `p` (§5). So returning it, storing it, sending it, or handing it to a task that may outlive the call is the §5.7 / §9.1 error, and the diagnostic names `R` and the `with_provider` that bound it. Plain data computed from `R` leaves freely. The same holds for a program-rooted resource under an override (14.7): a callback stored in a field, such as an event bus's handler list, is escaping (design.md §7), so under `with_provider[Stdout](fake, ..)` a stored callback cannot print to the fake. Outside an override it uses the static default and captures nothing. In v1, test such a callback by calling it directly under the override, or store one that does not use the overridden resource; a struct that holds a provider-scoped callback is deferred ([deferred.md](deferred.md#provider-scoped-stored-callbacks)). (Recorded 2026-10-30 from the v1 integration pin, `tests/fixtures/v1_service`.) A `dyn` value is the same: it uses the providers in scope where it was coerced, so coercing a type whose methods reach a provider-rooted resource, or a resource overridden at the coercion, is refused with `E_DYN_PROVIDER` at the coercion. A `with_provider` around a later call through the value does not help, because the value has no room to carry the provider ([design.md § `dyn Trait`](design.md#dyn-trait)).

**14.6 No provider is a compile error.** A call that needs `R` where nothing supplies it is an error at that call (`E_NO_PROVIDER`), naming `R` and suggesting `with_provider[R]` or declaring the effect. This replaces `deferred.md`'s runtime panic. For a provider-rooted `R`, `main` and a `test` body supply nothing unless they enter a `with_provider[R]` (or `#[with_provider]`, 14.8). A function value whose type declares no effects has every effect (§12 default 1) except provider-rooted resources: by 14.5 no such value can carry a provider, so a call through it never needs one.

**14.7 Program-rooted resources.** `Env`, `Clock` and `RandomSource` have a default provider, a static value of a library type, in scope everywhere. A program that never overrides one compiles every function against that default only and pays nothing. Inside `with_provider[Env](fake, || ..)` the override is an ordinary provider: a closure that uses `Env` there captures `ref fake` and cannot escape (14.5). `FileSystem`, `Network`, `Stdout`, `Stderr` and `Stdin` are program-rooted the same way (14.10 to 14.13). A default is declared after the bounds, `effect resource Env: EnvProvider = OsEnv {};`, with a constant expression of a type that implements every bound; a resource with a default is program-rooted, one without is provider-rooted (14.6), and a program may declare its own (14.14). The library's provider traits (`EnvProvider`, `ClockProvider`, `RandomProvider`) give every method a default body that panics, naming the resource and the method. So a fake states only the methods it uses, a test never reaches the real environment, clock or random source by accident, and a method added to a trait later breaks no existing fake. A draw advances the source, so `RandomProvider`'s methods take `mut ref self` and charge `writes(RandomSource)` (14.2): two draws keep their order, and a seeded or counting fake can advance its state. (Ruled 2026-10-20 by the review thread, asked by Thread C.)

**14.8 Sugar.** `providers { R1 => e1, R2 => e2 } in { body }` evaluates `e1`, `e2`, ... in order (a `?` among them propagates), then nests `with_provider[R1]` outermost; it is an expression whose value is `body`'s. `#[with_provider(R, e)]` on a `test` runs the body inside `with_provider[R](p, || body)`, where `p` is `e` evaluated afresh for each test, so each test gets its own provider. `e` is an expression (`FakeClock { t: 42 }`, `FakeClock.at(1_700_000_000)`, `make_db()`), except that a path naming a function is called with no arguments: `InMemoryUserDB.new` means `InMemoryUserDB.new()`. If `p` is a `Result`, an `Err` fails the test before the body runs, with reason `provider_construction_failed`, as does a panic while evaluating `e`. (Clarified 2026-10-22.)

**14.9 Concurrency.** Branches and tasks inside the call borrow the provider like any captured place. Several that only read `R` share a `ref P`, which requires `P` to be `CrossTask` (`E_NOT_CROSS_TASK` at the `with_provider`). A branch that writes `R` conflicts with any other that uses it (§11.2), with `R` as the place.

**14.10 Overriding the standard streams.** `Stdout`, `Stderr` and `Stdin` are program-rooted, with the bounds `StdoutProvider`, `StderrProvider` and `StdinProvider`. `write(mut ref self, s: Str)` and `flush(mut ref self)` are the output methods; `read_line` and `read_to_string` the input ones. Every method takes `mut ref self`, because each call advances the stream, so every use charges `writes(R)` (14.2) and two uses keep their order. That includes reading standard input, which is `writes(Stdin)`, as a draw is `writes(RandomSource)`: two reads of one stream never run in parallel. Under `with_provider[Stdout](fake, || ..)`, `print`, `println` and every other library writer to standard output call `fake.write` with the formatted text. Outside an override they write to the process's stream directly, with no intermediate `String`. **The panic path never uses a provider.** A panic message, a failed `assert`, `dbg` and the runtime's own warnings always go to the process's real standard error, even under `with_provider[Stderr]`: a panic runs no drops (§10), so it cannot rely on a borrowed provider staying valid.

**14.11 Overriding `FileSystem`.** `FileSystem`'s bound is `FileSystemProvider`. Each path operation in [library/io.md](library/io.md) (`read_to_string`, `write`, `read_lines`, `exists`, `create_dir`, `remove_file`, `rename`, `metadata` and the rest) is a method of it, with a default that panics (14.7). **Handles.** `File` is one type whatever provides it. A file opened under an override belongs to that override's provider: reads, writes and its drop go to that provider. Once the `with_provider` call has returned, every operation on such a file returns `Err(IoError.ProviderUnavailable)` and its drop does nothing, so a handle that outlives its provider fails cleanly rather than reaching a dropped value. While that provider is live, its files reach it even inside a nested `with_provider[FileSystem]`: each `with_provider` call registers its provider's handle methods for the files opened under it. A file opened outside every override is the operating system's and works anywhere. `BufReader` and `BufWriter` over such a file behave the same way. A fake implements handles through the trait's `open`, `read_handle`, `write_handle` and `close` methods, which name a handle by the fake's own `i64` id; the library keeps track of which provider a handle belongs to. On a fake's file, `flush` and the `sync` methods return `Ok(())`, and `seek` and `set_len` return `Err(IoError.Unsupported)`. The library calls a fake's handle methods with every other resource at its default, so a handle method that reaches a resource overridden where the file is used (a `close` that prints, under a `Stdout` override) is refused when the program is checked, naming the method and the resource. (Chosen 2026-10-28 over an associated `File` type per provider, which would make `File` mean a different type in each specialisation.)

**14.12 Overriding `Network`.** `Network`'s bound is `NetworkProvider`. In v1 it covers the HTTP client and plain TCP: `send(mut ref self, req: Request) -> Result[Response, HttpError]`, through which `http.get`, `Client` and `RequestBuilder.send` route, and the TCP `connect`, `accept`, `read`, `write` and `shutdown`, with handles as in 14.11. Under an override of `Network`, TLS, WebSocket, `UdpSocket` and the `Server.serve` family are refused by the check (`E_PROVIDER_UNSUPPORTED`, naming the call and `Network`). Test a handler by calling it directly with a `Request`. A fake's methods run to completion: they never suspend, and the scheduler's reactor never sees a fake's handles. **Shapes.** `Request` is a value a program can build (`Request.new(method, url)`, `with_header`, `with_body`), so a fake's `send` and a test that calls a handler directly both have one; the client fills its `url` with the absolute URL, the server with the request target. The TCP methods are `bind`, `connect`, `accept`, `read_stream`, `write_stream`, `shutdown` and `close`, naming handles by the fake's own `i64` ids, and a handle whose provider has ended fails with `NetError.ProviderUnavailable`, as in 14.11. On a fake's socket, `try_clone` and `local_addr` return `Err(NetError.Unsupported)`, and `set_read_timeout` returns `Ok(())` and changes nothing, since a fake's read never waits (a timeout below 1 ms is still `InvalidInput`). In a program that binds `Network`, stream reads and writes charge `Network` rather than the socket value, so two `par` branches on two sockets conflict there; a program that never binds it keeps the per-socket keys (§12). **Effects.** Network calls keep the verbs the library declares (`sends(Network)`, `receives(Network)`), so two clients of the real network do not conflict. Under an override they still conflict through the provider: each routed call borrows the fake `mut ref` (14.3), so two `par` branches that reach one fake conflict by §11.2.

**14.13 `#[test(requires: [R, ..])]`.** Each `R` must be program-rooted (an error otherwise, naming `R`), so that a test which runs uses the real resource through its default provider. `karac test` skips such a test unless `KARA_RESOURCE_<NAME>=1` is set for each `R`, reporting `unsatisfied_requires`; `karac test --all` fails it instead.

**14.14 Program-rooted resources declared by a program.** A program may declare `effect resource R: T = e;` (14.7). `e` is a constant expression, evaluated once before `main`, into one static value per resource. The static is never dropped, so a `Drop` impl on its type never runs for it. **A default with state is read-only.** If the default's type has fields, calls on `R` outside an override may use only `self` methods, because a `mut ref self` method would be a global that tasks race on (`E_STATEFUL_DEFAULT`, naming the method). A default with no fields, such as the library's `OsRandom`, may have `mut ref self` methods. Under an override either kind of method may be called on the override's provider. (Rulings 2026-10-28, asked by Thread C.)

---

## Appendix A — Where legacy differs (measured on the pins, `karac run --interp`)

| Pin | v2 (this file) | Legacy today |
|---|---|---|
| `drop_scope` | `use1 end d2 d1` | `d2 use1 d1 end` |
| `drop_defer` | `body d2 defer d1` | `d1 d2 body defer` |
| `drop_nested` | `inner d2 outer d1` | `d1 d2 inner outer` |
| `drop_assign` | `a d1 b d2` | `a d1 d2 b` |
| `drop_loop` | `it0 d0 it1 d1 done` | `d0 it0 d1 it1 done` |
| `drop_early_return` | `d2 d1 after` | `d1 d2 after` |
| `drop_callee_owns` | `in1 d9 d1 after` | `d9 in1 d1 after` |
| `drop_callee_returns` | `after d1` | `d1 after` |
| `drop_conditional_move` | `took1 d1 end end d1` | `took1 d1 end d1 end` |
| `drop_aggregates` | `end d11 d10 d9 d8 d7 d6 d5 d4 d1 d2 d3` | `d1 d2 d3 d4 d5 d6 d9 d8 d7 d11 d10 end` |
| `drop_user_body_first` | `end dW d2 d1` | `dW d2 d1 end` |
| `drop_partial_move` | `mid d8 d9 d7` | `d8 d9 d7 mid` |
| `errdefer_only_on_error` | `defer -- defer rollback` | `defer -- rollback defer` |
| `panic_runs_no_drops` | nothing on stdout, exit 101 | `d1 defer`, then the error, exit 101 |
| `eval_order` | `… p7 p1 p8 …` | `… p7 p8 p1 …` |
| `ok_compound_assign_once` | `p1 p8 8` | `p1 p8 p1 8` |
| `ok_match_binding_modes` | `show1 d1 after move-mode match show2 after ref-mode match eat3 d3 end d2` | parse error: `ref` in a pattern is accepted only as `ref name @ PAT` |
| `drop_shadowing` | `end2 d2 d1` | `d1 end2 d2` |
| `drop_underscore` | `d2 mid1 x9 d1 d9` | `d9 d2 mid1 d1 x9`, with an E0500 warning: `let _ = x` is treated as a move |
| `ok_ref_self_wins` | compiles, prints `x` | error E0509, "borrow-return form not yet supported" |
| `err_use_after_move` | E0500 | warning, prints `hi hi` |
| `err_maybe_moved` | E0500 | no diagnostic (an RC note), prints `hi hi` |
| `err_moved_in_loop` | E0500 | no diagnostic, prints `hi hi` |
| `err_move_out_of_ref` | error | warning, deep copy |
| `err_partial_then_whole` | E0500 | warning |
| `err_ref_from_temp` | error | compiles, prints `abc` |
| `err_escaping_capture_reused` | E0500 | compiles, prints `abc 3` |
| `err_store_nonescaping_param` | error | compiles |
| `err_partial_move_drop_type`, `err_par_conflict` | error | error (E0200, E0418) |
| `drop_temp_stmt`, `drop_match_scrutinee`, `ok_reinit` | as legacy | — |

## Appendix B — Open items

- ~~The drop schedule thread's review of §7.~~ Folded in on 2026-10-06 from its rewritten §0 (D1–D9) and its review of DRAFT 1 (binding modes by pattern, `_` and `..`, shadowing, by-value argument temporaries, closure captures, loops, the collection-order note): partial moves are rejected when any type on the path has a `Drop` body; by-value `self` and temporary arguments are callee-owned; drops are not uses; restoring a moved field drops nothing. Its D9 forbade removing any reference-count change; this file allows removing a matched pair when no count reaches zero at a different point, to keep RC elision possible.
- ~~Whether a tail `Err(...)` is an error exit for `errdefer` (§7.7).~~ Settled 2026-10-07: it is, as is `return None` (§7.7).
- Diagnostic codes for the new errors in §3.7, §5.4–§5.7 and §9.3. Thread A assigns them while implementing C1/C3/C7.
- More pins: one per remaining rule (§5.6 overlap and two-phase borrows, §7.4's guard, condition and `while let` rows, §11.5, §12 item 5). These come with the corpus extraction. §6.2 has its pins as of 2026-10-07.
