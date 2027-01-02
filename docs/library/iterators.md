# Iterators

The lang-item traits `Iterator` and `Iterable`, and the way `for` uses them, are in [design.md §9](../design.md#9-traits) and [core-semantics.md §4.6](../core-semantics.md#4-parameters-calls-and-patterns): `for x in e` consumes `e` when its type is an `Iterator`, and otherwise borrows it through `Iterable`. `IntoIterator`, whose `into_iter(own self)` turns a value into an iterator, is an ordinary library trait. An `Iterator` implements one method, `next(mut ref self) -> Option[Self.Item]`. This file specifies the methods every iterator gets on top of it.

## How the methods work

- **They are provided methods of `Iterator`, written in Kāra.** A type that implements `next` gets every method below, whether it is a library iterator (`v.iter()`, `s.chars()`, a range) or a user type.
- **An adaptor returns an adapter struct.** `it.map(f)` returns a struct in `std.iter` that holds `it` and `f` and implements `Iterator`. The struct's name is not part of the contract, so the signatures below write the result as `impl Iterator[Item = U]`.
- **An adaptor takes its closure as a generic parameter** (`f: own F` with `F: MutFn(own Self.Item) -> U`), not as a function-typed parameter, because the adapter stores it. Storing it there does not make it escape: the adapter is a local view ([core-semantics.md §9.3](../core-semantics.md#9-closures)).
- **The adapter is a view when what it holds is one.** A closure that captures by `ref` or `mut ref` is a view ([core-semantics.md §9.2](../core-semantics.md#9-closures)), and so is an iterator over a borrowed collection. An adapter holding either is a view too, and [core-semantics.md §5](../core-semantics.md#5-references-and-views-c5) governs it: it can be used and passed down, but not stored where §5.7 forbids. So `xs.iter().filter(|r| r.x > limit)` works with no extra rule. An adapter over owned values whose closure borrows nothing is an ordinary value, and may be returned or stored.
- **Adaptors are lazy.** An adaptor computes nothing when called. Items are produced one at a time when a terminal method (`fold`, `collect`, `count`, `any`, `all`, `find` and the rest) or a `for` loop pulls them, so `xs.iter().map(f).filter(g).collect()` builds no intermediate collection. An adaptor pulls from upstream only what it needs for the item asked of it, so side effects upstream (`inspect`, a closure in `map`) run for exactly those items.
- **Fusion is an optimization.** The compiler may turn a chain into a single loop. That never changes what the program does.
- **Effects flow through a chain.** A source's `next` may have effects: an `impl Iterator` whose `next` reads a file has `reads(FileSystem)` and `blocks`. Each adaptor adds the effects of the function passed to it. A chain's effects are the source's plus every function's, counted once for the loop that drives it ([design.md §12](../design.md#12-effects)). That holds for a program's own iterator as for a library one, and for every trait a method's signature bounds: `sum` has the effects of the items' `add`, and `extend`, `zip` and `chain` those of their argument's `into_iter` and `next`. A method bounded on the item (`min` and `max` on `Self.Item: Ord`, `min_by_key` and `max_by_key` on `K: Ord`, `cloned` on `T: Clone`) adds the effects of that impl for the item type, and a `collect` into a keyed collection those of its key's `hash` and `eq`, or `cmp`. One `Iterator` trait therefore covers pure and blocking sources alike, with no separate stream type. (The line iterators of [io.md](io.md), `stdin.lines()` and `BufReader.lines()`, take no adaptors yet; a `for` loop drives them.)

## Sources

Besides the collections' own iterators and ranges, three free functions in the prelude start a chain:

| Function | Signature | Notes |
|---|---|---|
| `repeat` | `fn repeat[T: Clone](value: own T) -> impl Iterator[Item = T]` | `value` without end, a clone each time; `repeat(x).take(n)` is `n` copies |
| `once` | `fn once[T](value: own T) -> impl Iterator[Item = T]` | `value`, then nothing; `once(x).chain(rest)` puts `x` first |
| `successors` | `fn successors[T, F: MutFn(ref T) -> Option[T]](first: own Option[T], succ: own F) -> impl Iterator[Item = T]` | `first`, then `succ` of each item until it returns `None`; `successors(Some(n), \|x\| if x >= 10 { Some(x / 10) } else { None })` is `n`, `n / 10`, ... down to `n`'s first digit |

A program's own function named `repeat`, `once` or `successors` takes the name, and the library's is not seen.

An `Option` iterates as zero or one item: `opt.iter()` and `opt.into_iter()` ([core-types.md](core-types.md)). It is not an `Iterator`, so `flatten`'s bound refuses `Option` items.

### Ranges

A range `a..b` is a `Range[T]` value as well as an iterator source. Besides
`iter`, `contains(x)` and `is_empty` — which work for any ordered `T`, so
`((0.0)..(1.0)).contains(0.5)` is `true` — a range over a type it can count
through (every integer width and `char`, the types with `RangeStep`) has
`partition_point`: `r.partition_point(pred)` is the first value in `r` that
`pred` rejects, by binary search, when `pred` accepts a prefix of the range
and rejects the rest. It is `b` when `pred` accepts every value, and `b`
when the range is empty or reversed, so `(0..10).partition_point(|x| x < 4)`
is `4` and `(5..5).partition_point(|x| x < 9)` is `5`. `pred` runs
O(log width) times — at most 128 even for `i128.MIN..i128.MAX` — each probe
an O(1) midpoint of the remaining bounds, so no values are materialized and
the bound arithmetic does not overflow at the type's extremes. A `char`
range probes by scalar ordinal, stepping over the surrogate gap
`0xD800..=0xDFFF` as iteration does. This is the range form of the sequence
`partition_point` in [collections.md](collections.md): where that returns an
index into a sequence, this returns the value itself.

## Adaptors

| Method | Signature | Notes |
|---|---|---|
| `map` | `fn map[U, F: MutFn(own Self.Item) -> U](own self, f: own F) -> impl Iterator[Item = U]` | |
| `filter` | `fn filter[F: MutFn(Self.Item) -> bool](own self, pred: own F) -> impl Iterator[Item = Self.Item]` | Items that pass are yielded by value; items that fail are dropped |
| `filter_map` | `fn filter_map[U, F: MutFn(own Self.Item) -> Option[U]](own self, f: own F) -> impl Iterator[Item = U]` | Yields the `Some` results |
| `flat_map` | `fn flat_map[U: Iterator, F: MutFn(own Self.Item) -> U](own self, f: own F) -> impl Iterator[Item = U.Item]` | |
| `flatten` | `fn flatten(own self) -> impl Iterator[Item = Self.Item.Item] where Self.Item: Iterator` | |
| `enumerate` | `fn enumerate(own self) -> impl Iterator[Item = (i64, Self.Item)]` | Pairs each item with its index, from 0 |
| `zip` | `fn zip[Other: Iterator](own self, other: own Other) -> impl Iterator[Item = (Self.Item, Other.Item)]` | Ends when either side ends |
| `chain` | `fn chain[Other: Iterator[Item = Self.Item]](own self, other: own Other) -> impl Iterator[Item = Self.Item]` | All of `self`, then all of `other` |
| `take` | `fn take(own self, n: i64) -> impl Iterator[Item = Self.Item]` | At most `n` items. After the `n`th it pulls nothing more, so `inspect(f).take(2)` runs `f` twice. `n < 0` counts as 0 |
| `skip` | `fn skip(own self, n: i64) -> impl Iterator[Item = Self.Item]` | Drops the first `n` items. `n < 0` counts as 0, so nothing is dropped |
| `take_while` | `fn take_while[F: MutFn(Self.Item) -> bool](own self, pred: own F) -> impl Iterator[Item = Self.Item]` | Stops at the first item that fails, which it has pulled and drops |
| `skip_while` | `fn skip_while[F: MutFn(Self.Item) -> bool](own self, pred: own F) -> impl Iterator[Item = Self.Item]` | Skips items while `pred` holds, then yields the rest |
| `step_by` | `fn step_by(own self, step: i64) -> impl Iterator[Item = Self.Item]` | The first item, then every `step`-th. Panics with `step_by: step must be positive` if `step <= 0`, forward and under `rev` alike (review-thread ruling 2026-11-16) |
| `cycle` | `fn cycle(own self) -> impl Iterator[Item = Self.Item] where Self: Clone` | The items over and over; see [`cycle`](#cycle) below (review-thread ruling 2026-11-16) |
| `rev` | `fn rev(own self) -> impl Iterator[Item = Self.Item] where Self: DoubleEndedIterator` | Back to front |
| `peekable` | `fn peekable(own self) -> Peekable[Self, Self.Item]` | Adds `peek(mut ref self) -> Option[ref Self.Item]`, which looks at the next item without consuming it, and `next_if(mut ref self, pred: own MutFn(Self.Item) -> bool) -> Option[Self.Item]`, which takes the next item only when `pred` holds for it |
| `inspect` | `fn inspect[F: MutFn(Self.Item)](own self, f: own F) -> impl Iterator[Item = Self.Item]` | Calls `f` on each item as it passes |
| `scan` | `fn scan[A, U, F: MutFn(own A, own Self.Item) -> Option[(A, U)]](own self, init: own A, f: own F) -> impl Iterator[Item = U]` | Threads a state: `f` returns the next state and the item to yield. Stops at the first `None` |
| `by_ref` | `fn by_ref(mut ref self) -> impl Iterator[Item = Self.Item]` | Borrows the iterator instead of consuming it; see below |
| `cloned` | `fn cloned[T: Clone](own self) -> impl Iterator[Item = T] where Self.Item = ref T` | An owned copy of each viewed item. For a `Copy` `T` it copies, and is only needed where §5.10 does not already read the item |
| `unique` | `fn unique(own self) -> impl Iterator[Item = Self.Item] where Self.Item: PartialEq + Clone` | The first occurrence of each item, in order, dropping later repeats. Lazy: an item is pulled only when the next distinct one is asked for. Each yielded item is cloned into the seen set, so the walk is O(n * u) for n items and u distinct ones and the seen set is O(u) storage, as `Vec.unique` |

There is no `chunks` or `windows` adaptor: those are `Vec`, `Slice` and `Array` methods, so write `v.chunks(n)` rather than `v.iter().chunks(n)`, and collect any other iterator into a `Vec` first.

### `cycle`

`it.cycle()` yields `it`'s items, and when `it` ends, starts again from a copy of `it` taken before its first item, for ever: round-robin over a fixed set of backends or workers is `backends.iter().cycle()`. An empty iterator gives an empty cycle, not an endless wait. Bound it with `take(n)`, `zip` against a finite iterator, or a `break`.

It needs the iterator to be `Clone`, as in Rust. The views over a `Vec`, `Array`, `Slice` or `VecDeque` (`iter()`), a `String`'s `chars()` and `char_indices()`, the integer ranges, and `take`, `skip`, `enumerate`, `step_by`, `chain`, `zip`, `rev` and `cloned` over a `Clone` iterator are. Cycling a view copies the view, never an item; `v.iter().cloned().cycle()` clones each item as it hands it out. An adaptor that holds a closure (`map`, `filter`, `inspect`, ..) is not `Clone`, since a closure is not, and `cycle` on it is refused: cycle the source and adapt after it (`v.iter().cycle().map(f)`), or collect the items into a `Vec` and cycle over its `iter()`. An owning iterator (`v.into_iter()`) has no `cycle` either; cycle a view and clone what you keep. `cycle` is `Iterator`'s default method under `where Self: Clone`, so a program's own iterator has it once it is `Clone` (`#[derive(Clone)]` on its type).

`filter`, `take_while`, `skip_while`, `find`, `position` and `partition` lend each item to the predicate (a bare `Self.Item`), so the test does not consume it; only items that pass are yielded by value.

**Looping over part of an iterator.** `for x in it` consumes `it`. To stop part-way and keep the rest, loop over `it.by_ref()`, which borrows `it` mutably for the loop; afterwards `it` holds the items not yet taken:

```kara,uses=l-flags-line
let mut words = line.split_whitespace();
let mut flags: Vec[Str] = Vec.new();
for w in words.by_ref() {
    if w == "--" { break; }
    flags.push(w);
}
let rest: Vec[Str] = words.collect();   // the words after "--"
```

## Terminal methods

| Method | Signature | Notes |
|---|---|---|
| `fold` | `fn fold[A](own self, init: own A, f: own MutFn(own A, own Self.Item) -> A) -> A` | |
| `reduce` | `fn reduce(own self, f: own MutFn(own V, own V) -> V) -> Option[V]` | `None` if empty. `V` is defined below |
| `count` | `fn count(own self) -> i64` | Number of items |
| `sum` | `fn sum(own self) -> V` | Numeric items; 0 if empty. Overflow follows the item type's arithmetic |
| `product` | `fn product(own self) -> V` | Numeric items; 1 if empty |
| `min` | `fn min(own self) -> Option[Self.Item] where Self.Item: Ord` | `None` if empty; the first of several equal items |
| `max` | `fn max(own self) -> Option[Self.Item] where Self.Item: Ord` | `None` if empty; the last of several equal items |
| `min_by` | `fn min_by(own self, cmp: own MutFn(Self.Item, Self.Item) -> Ordering) -> Option[Self.Item]` | The first of several equal items |
| `max_by` | `fn max_by(own self, cmp: own MutFn(Self.Item, Self.Item) -> Ordering) -> Option[Self.Item]` | The last of several equal items |
| `min_by_key` | `fn min_by_key[K: Ord](own self, key: own MutFn(Self.Item) -> K) -> Option[Self.Item]` | The first of several equal keys |
| `max_by_key` | `fn max_by_key[K: Ord](own self, key: own MutFn(Self.Item) -> K) -> Option[Self.Item]` | The last of several equal keys |
| `any` | `fn any(own self, pred: own MutFn(own Self.Item) -> bool) -> bool` | Stops at the first `true` |
| `all` | `fn all(own self, pred: own MutFn(own Self.Item) -> bool) -> bool` | Stops at the first `false` |
| `find` | `fn find(own self, pred: own MutFn(Self.Item) -> bool) -> Option[Self.Item]` | First item that passes |
| `find_map` | `fn find_map[U](own self, f: own MutFn(own Self.Item) -> Option[U]) -> Option[U]` | First `Some` result |
| `try_fold` | `fn try_fold[A, R: Try[Output = A]](own self, init: own A, f: own MutFn(own A, own Self.Item) -> R) -> R` | `fold` while `f` returns `Some(acc)` or `Ok(acc)`; the first `None` or `Err(e)` is the answer, and no more items are pulled. `v.iter().try_fold(0, \|acc, x\| acc.checked_add(x))` is the sum, or `None` on overflow |
| `position` | `fn position(own self, pred: own MutFn(Self.Item) -> bool) -> Option[i64]` | Index of the first item that passes |
| `last` | `fn last(own self) -> Option[Self.Item]` | |
| `nth` | `fn nth(own self, n: i64) -> Option[Self.Item]` | The item at index `n`. `None` when `n < 0`, as for `get` (B-2026-11-17-5) |
| `collect` | `fn collect[C: FromIterator[V]](own self) -> C` | See below |
| `for_each` | `fn for_each(own self, f: own MutFn(own Self.Item))` | |
| `partition` | `fn partition(own self, pred: own MutFn(Self.Item) -> bool) -> (Vec[Self.Item], Vec[Self.Item])` | Items that pass, then items that fail |

A terminal method calls its function before it returns and keeps nothing, so it takes an ordinary non-escaping function parameter. The number of items is `count()`; iterators have no `len`.

**Items read through a reference.** `sum`, `product`, `reduce` and `collect` build a new value out of the items, so they read each item as a value (core-semantics.md §5.10). Their item type `V` is `T` when `Self.Item` is `ref T` or `mut ref T` and `T` is `Copy`, and `Self.Item` otherwise. So over a `Vec[i64]`, `v.iter().sum()` is an `i64` and needs no annotation, and `let w: Vec[i64] = v.iter().collect()` works. The other methods keep `Self.Item`: `v.iter().max()` is an `Option[ref i64]`, a view of the largest element, and `v.iter().max() ?? 0` is an `i64` (design.md, the `??` operator). For items that are not `Copy`, write `.cloned()` first: `let copy: Vec[String] = names.iter().cloned().collect()`. An item that is a tuple of references, such as a map's `(ref K, ref V)`, is not read this way; build the tuple you want with `map`: `m.iter().map(|(k, v)| (*k, *v))` for `Copy` keys and values.

## `collect` and `FromIterator`

`collect` builds a collection through a conversion trait:

```kara
trait FromIterator[T] {
    fn from_iter[I: Iterator[Item = T]](iter: own I) -> Self;
}
```

`Vec`, `Map`, `Set`, `VecDeque`, `SortedMap`, `SortedSet` and `String` implement `FromIterator` for their natural element type (`(K, V)` for the maps, `char` for `String`). `collect` takes its target type from context, so it usually needs an annotation:

```kara,uses=l-collect
let v: Vec[i32] = it.collect();
let chars: Vec[char] = s.chars().collect();
```

`Option[C]` and `Result[C, E]` implement `FromIterator` for `Option[T]` and `Result[T, E]` items when `C` implements it for `T`. Collecting gathers the values into `C` and gives `Some(c)` or `Ok(c)`, or stops at the first `None` or `Err(e)`, pulling no more items, and gives that:

```kara,uses=l-collect-results
let digits: Option[Vec[u32]] = s.chars().map(|c| c.to_digit(10)).collect();
let numbers: Result[Vec[i64], ParseError] = words.iter().map(|w| i64.parse(w)).collect();
```

The values wait in a `Vec` until the last item is known not to be `None` or `Err`. Only the item is read as a value (above), not the value inside it: `v.iter().map(|x| Some(x))` yields `Option[ref i64]`, which an `Option[Vec[i64]]` does not gather, so write `Some(*x)`.

`try_fold` reads its function's result through the prelude trait `Try`, which `Option` and `Result` implement: `branch` is `Ok(value)` to go on or `Err(self)` to stop with that result, and `from_output` wraps the final accumulator.

## `DoubleEndedIterator`

An iterator that can also yield from the back implements `DoubleEndedIterator` (in `std.iter`):

```kara
trait DoubleEndedIterator: Iterator {
    fn next_back(mut ref self) -> Option[Self.Item];
}
```

The iterators over `Vec`, `Array`, `Slice` and `VecDeque`, integer ranges, a `step_by` over an integer range, and a `String`'s `chars()`, `split_whitespace()` and `split(sep)` implement it, which is what `rev` needs. So do `map`, `filter`, `cloned`, `inspect` and `rev` over an iterator that does, each taking its items from the back of what it wraps: `v.iter().map(f).rev()` maps the last item first, and `inspect(f).rev()` runs `f` on the last item first. `a.chain(b)` does when both `a` and `b` do, as in Rust: its back is `b`'s back, then `a`'s, so `a.chain(b).rev()` yields `b` reversed and then `a` reversed. `skip(n)` and `take(n)` over an iterator that also implements `ExactSizeIterator` (below) do too, as in Rust: they need its length to know where their own back is, so `v.iter().skip(1).rev()` stops before the first item and `v.iter().take(3).rev()` starts at the third. `s.split_whitespace().rev()` yields the words last first, and `s.split(sep).rev()` the same pieces as `split(sep)` in reverse order: when `sep` cannot overlap itself (`","`, `" "`, but not `"aa"`) the back is found with `rfind`, and otherwise by matching forward, so the pieces are always the ones a forward walk finds (Rust's `rsplit` matches from the end instead, and splits `"aaa"` on `"aa"` differently). `(0..7).step_by(2).rev()` yields 6, 4, 2, 0: the values the step reaches, last first, so the back starts at the last value the step gives rather than at the range's end. (UTF-8 decodes backward as well as forward, so a string's chars cost nothing extra to walk from the end.)

An iterator that knows how many items it has left implements `ExactSizeIterator` (in `std.iter`):

```kara
trait ExactSizeIterator: Iterator {
    fn len(ref self) -> i64;
    fn is_empty(ref self) -> bool { self.len() == 0 }
}
```

The iterators over a `Vec`, an `Array` and a `Slice`, a `Vec`'s `into_iter()`, and `map`, `cloned`, `inspect`, `rev`, `enumerate`, `zip`, `skip` and `take` over ones that do, implement it. `chain` does not, as in Rust: the sum of its two lengths could overflow. It is what `enumerate().rev()` and `zip(..).rev()` need, as in Rust: an item `enumerate` takes from the back is numbered by how many items are still before it, so `v.iter().enumerate().rev()` yields `(v.len() - 1, last)` first, and `zip` first trims the longer side to the shorter, so its back pairs the same items its front does.

The iterators over a `Vec`, an `Array` and a `Slice` also have `rposition`, as Rust's do:

| Method | Signature | Notes |
|---|---|---|
| `rposition` | `fn rposition(mut ref self, pred: own MutFn(ref T) -> bool) -> Option[i64]` | Index, counted from the front of what is left, of the last item that passes, searching from the back. `v.windows(2).iter().rposition(\|w\| w[0] > w[1])` is the last place `v` falls |

## Example

```kara
fn load_all(paths: Slice[String]) -> Vec[Result[String, IoError]] {
    paths.iter()
        .filter(|p| p.ends_with(".txt"))      // no effects
        .map(|p| fs.read_to_string(p))        // reads(FileSystem), blocks
        .collect()
}
```

Nothing is read until `collect` pulls the first item. The chain, and so `load_all`, has `reads(FileSystem)` and `blocks`.
