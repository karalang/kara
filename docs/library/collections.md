# Collections

The standard collections are library types written in Kāra, not language primitives.

| Type | Rust equivalent | Purpose |
|---|---|---|
| `Array[T, N]` | `[T; N]` | Fixed-size array |
| `Vec[T]` | `Vec<T>` | Dynamic array |
| `Slice[T]` | `&[T]` / `&mut [T]` | Borrowed view into contiguous memory ([design.md §5](../design.md#5-types)) |
| `Map[K, V]` | `HashMap<K, V>` | Key-value lookup, `K: Hash + Eq` |
| `Set[T]` | `HashSet<T>` | Unique values, `T: Hash + Eq` |
| `SortedMap[K, V]` | `BTreeMap<K, V>` | Key-value lookup in key order, `K: Ord` |
| `SortedSet[T]` | `BTreeSet<T>` | Unique values in ascending order, `T: Ord`; min, max and range queries |
| `VecDeque[T]` | `VecDeque<T>` | Double-ended queue (ring buffer) |
| `BitSet` | — | Growable packed bits. `set(i)` panics if `i` is negative; `contains` of a negative index is false and `clear` of one is a no-op. `contains` and `clear` are O(1), `count` is O(words), and `set` is O(1) within existing words but may grow and reallocate storage. `union(other)` (or), `intersection(other)` (and) and `shifted_left(n)` are dense O(words) and return a new set, leaving operands unchanged; a negative shift panics, an empty/all-cleared set shifts to empty without padding (trailing zero words are ignored), and a shift that would move the highest set bit past the largest representable index panics before allocating; there is no artificial size cap, so a large shift attempts a dense allocation proportional to the result's highest set bit |
| `PriorityQueue[T]` | `BinaryHeap<T>` | Binary heap, `T: Ord`. Smallest-first by default, the opposite of Rust's `BinaryHeap` |

`String` and `Str` are in [strings.md](strings.md); `Option` and `Result` are in [core-types.md](core-types.md).

**Effects.** A method that grows or reallocates a collection allocates, and a method noted "panics if ..." can panic. Both effects are default-permitted ([README](README.md#signature-conventions)), so the signatures below omit them. A method that takes a function parameter has that argument's effects at each call.

**Element traits.** A method that runs a trait on the values it holds has the effects of that trait's impl for the element type at the call, as any call through a bound does ([design.md §12](../design.md#12-effects)). For the built-in element types that is nothing; for a program type it is whatever its impl does. The signatures below say which trait each method runs:

- A method bounded on the element (`where T: PartialEq`, `where T: Ord`, `where T: Clone`, `where T: Display`, `[K: Ord]`) runs that trait's method on the elements it compares, copies or renders: `contains`, `starts_with`, `ends_with` and `dedup` run `eq`; `sort`, `binary_search` and `is_sorted` run `cmp`, and `sort_by_key` the key's `cmp`; `to_vec`, `reversed`, `fill`, `clone_from_slice`, `filled`, `resize` and `extend_from_slice` run `clone`; `join` runs `to_string`.
- A `Map` or `Set` method has the effects of its key's `hash` and `eq`, and of the hasher's methods when `H` is a program type; a `SortedMap`, `SortedSet` or `PriorityQueue` method those of its key's or element's `cmp`. The types are declared with the bound (`Map[K, V]` where `K: Hash + Eq`), so that is every method of the five, `m[key]`, `from`, a literal and a `collect` into one included, whether or not the call compares a key. A `Map`'s values are never hashed or ordered.
- `==`, `!=`, the ordering operators, `clone()`, `Display` and `Debug` on a collection ([Common traits](#common-traits)) run the same trait on each key, value or element; `==` on a `Map` or `Set` also looks each key up.

## Collection literals

The literal forms (`[a, b]`, `[v; n]`, `[k: v]`, `[]` and `[:]`), and how an expected type picks the collection a literal builds, are in [design.md §5](../design.md#collection-literals). Where no expected type is available, and for the collections no literal names, the `from` constructors build a collection from a list:

```kara
let primes = Set.from([2, 3, 5, 7]);                 // Set[i64]
let ages = Map.from([("ann", 31), ("bo", 27)]);      // Map[String, i64]
let pq = PriorityQueue.from([9, 7, 8]);              // PriorityQueue[i64]
let seen = SortedSet.from([3, 1, 2]);                // SortedSet[i64]
```

## `Array[T, N]`

A fixed-size array of `N` elements, stored inline. It has every [`Slice[T]`](#slicet) method, `as_slice(self) -> Slice[T]`, and indexing. An `Array[T, N]` argument passes as `Slice[T]`.

**Definite assignment.** `let arr: Array[T, N];` without an initializer reserves the storage and initializes nothing. Reading `arr` before a whole-value assignment is a compile error, as for any binding ([design.md §6](../design.md#6-expressions-and-statements)). Assigning every slot one at a time does not count: the analysis tracks whole-value assignment only. To fill slot by slot, initialize the whole array first (`let mut arr: Array[i64, 8] = [0; 8];`) and overwrite, or build it with `Array.from_fn(n, f)`.

## `Slice[T]`

`Slice[T]` is the borrowed view of a contiguous sequence. Its type and borrow rules are in [design.md §5](../design.md#slices). A `Vec[T]` or `Array[T, N]` receiver finds every method below: method lookup searches the type's own methods first, then `Slice[T]`'s, through the same coercion that passes a `Vec[T]` argument as `Slice[T]` ([design.md §9](../design.md#method-resolution)).

**Reading.**

| Method | Signature | Notes |
|---|---|---|
| `len` | `fn len(self) -> i64` | Number of elements |
| `is_empty` | `fn is_empty(self) -> bool` | `self.len() == 0` |
| `get` | `fn get(self, idx: i64) -> Option[ref T]` | `None` if `idx` is out of bounds. `v[i]` panics instead |
| `get_unchecked` | `unsafe fn get_unchecked(self, idx: i64) -> ref T` | No bounds check: the caller ensures `0 <= idx < self.len()`, and an index outside is undefined behaviour. Called inside `unsafe { }`; `*xs.get_unchecked(i)` reads the element ([design.md § Bounds checks and `get_unchecked`](../design.md#bounds-checks-and-get_unchecked)) |
| `first` | `fn first(self) -> Option[ref T]` | `None` if empty |
| `last` | `fn last(self) -> Option[ref T]` | `None` if empty |
| `split_first` | `fn split_first(self) -> Option[(ref T, Slice[T])]` | The first element, borrowed, and the view of the rest, as `xs[1..]` is; `None` if empty. Rust's `split_first()` is the same call (review-thread ruling 2026-12-03, B-2026-12-03-23) |
| `split_last` | `fn split_last(self) -> Option[(ref T, Slice[T])]` | The last element, borrowed, and the view of the rest before it, as `xs[..n - 1]` is; `None` if empty |
| `contains` | `fn contains(self, val: T) -> bool where T: PartialEq` | Linear search |
| `position` | `fn position(self, val: T) -> Option[i64] where T: PartialEq` | First index equal to `val`, or `None`; `iter().position(pred)` searches by predicate instead (B-2026-12-25-11) |
| `index_of` | `fn index_of(self, val: T) -> Option[i64] where T: PartialEq` | Alias of `position(val)`: first index equal to `val`, or `None` (B-2026-12-25-11) |
| `find_from` | `fn find_from(self, val: T, from: i64) -> Option[i64] where T: PartialEq` | First index equal to `val` at or after `from`, relative to this sequence, or `None`. Negative, end or past-end offsets return `None`; linear in the searched suffix, without allocation |
| `starts_with` | `fn starts_with(self, prefix: Slice[T]) -> bool where T: PartialEq` | Whether the first `prefix.len()` elements equal `prefix`'s; an empty `prefix` begins every slice |
| `ends_with` | `fn ends_with(self, suffix: Slice[T]) -> bool where T: PartialEq` | Whether the last `suffix.len()` elements equal `suffix`'s |
| `binary_search` | `fn binary_search(self, val: T) -> Option[i64] where T: Ord` | Index of an element equal to `val`, or `None`. The sequence must be sorted ascending |
| `partition_point` | `fn partition_point(self, pred: own MutFn(T) -> bool) -> i64` | Index of the first element `pred` rejects, by binary search. The sequence must hold every element `pred` accepts before every one it rejects; `len()` when it accepts all. `v.partition_point(\|x\| x < t)` is where `t` would go in a sorted `v` |
| `is_sorted` | `fn is_sorted(self) -> bool where T: Ord` | Non-strict ascending check: equal neighbours count as sorted, and 0 or 1 elements are sorted |
| `split_at` | `fn split_at(self, mid: i64) -> (Slice[T], Slice[T])` | `[0, mid)` and `[mid, len)`. Panics if `mid > self.len()` |
| `windows` | `fn windows(self, size: i64) -> Vec[Slice[T]]` | Every run of `size` consecutive elements. Panics with `windows: size must be positive` if `size <= 0`. The result is a `Vec`. On a `Vec` or a `Slice`, consumed straight away by `.into_iter()` (`v.windows(k).into_iter()`) or by a `for` (`for r in v.windows(k)`), the runs are instead walked lazily, cut one at a time with no `Vec` built, as the library's internal `SliceRuns[T]`: the same views in the same order, the `Iterator`, `DoubleEndedIterator` and `ExactSizeIterator` methods a `Vec`'s `into_iter()` has, and the same panic for a size of zero or less. `SliceRuns` is not part of the API: programs do not name it, and its name may change (B-2026-11-20-109) |
| `chunks` | `fn chunks(self, size: i64) -> Vec[Slice[T]]` | Consecutive runs of `size` elements; the last may be shorter. Panics with `chunks: size must be positive` if `size <= 0`. The result is a `Vec`. On a `Vec` or a `Slice`, consumed straight away by `.into_iter()` (`v.chunks(k).into_iter()`) or by a `for` (`for r in v.chunks(k)`), the runs are instead walked lazily, cut one at a time with no `Vec` built, as the library's internal `SliceRuns[T]`: the same views in the same order, the `Iterator`, `DoubleEndedIterator` and `ExactSizeIterator` methods a `Vec`'s `into_iter()` has, and the same panic for a size of zero or less. `SliceRuns` is not part of the API: programs do not name it, and its name may change (B-2026-11-20-109) |
| `split` | `fn split(self, pred: own MutFn(T) -> bool) -> Vec[Slice[T]]` | The runs between elements `pred` accepts, which are dropped: `[1, 0, 2, 3, 0].split(\|x\| x == 0)` is `[[1], [2, 3], []]`. Separators at either end or side by side give empty runs, so the result always has one more run than there are separators (review-thread ruling 2026-11-09, B-2026-11-08-47) |
| `chunk_by` | `fn chunk_by(self, same: own MutFn(T, T) -> bool) -> Vec[Slice[T]]` | Consecutive runs in which `same` accepts each adjacent pair: `[1, 1, 2, 3, 3].chunk_by(\|a, b\| a == b)` is `[[1, 1], [2], [3, 3]]`. An empty slice gives no runs (review-thread ruling 2026-11-09, B-2026-11-09-37) |
| `to_vec` | `fn to_vec(self) -> Vec[T] where T: Clone` | Owned copy |
| `interleave_eager` | `fn interleave_eager(ref self, other: ref Vec[T]) -> Vec[T] where T: Clone` | Alternate left then right, retaining duplicates and cloning values; append the longer tail. O(n+m) time and output storage; inputs unchanged |
| `pairwise_eager` | `fn pairwise_eager(ref self) -> Vec[(T, T)] where T: Clone` | Adjacent pairs `(self[i], self[i + 1])` in order, cloned; empty when fewer than two elements. O(n) time and output storage; input unchanged |
| `accumulate_eager` | `fn accumulate_eager(ref self, f: own MutFn(T, T) -> T) -> Vec[T] where T: Clone` | Running accumulation: first element, then `f(acc, next)` per following element; empty slice gives empty. O(n) time and output storage; input unchanged |
| `zip_longest_eager` | `fn zip_longest_eager[U: Clone](ref self, other: ref Vec[U]) -> Vec[(Option[T], Option[U])] where T: Clone` | Pair left and right values, padding the shorter side with `None` until the longer ends; clones values, inputs unchanged. O(n+m) time and output storage |
| `reversed` | `fn reversed(ref self) -> Vec[T] where T: Clone` | A reversed copy; the original is untouched (B-2026-12-24-10) |
| `try_into_array` | `fn try_into_array(self) -> Option[Array[T, N]] where T: Copy` | The elements copied into an array, `None` when the length is not `N`. `N` is never written at the call: the expected type gives it, a parameter (`u32.from_le_bytes(b[..4].try_into_array().unwrap())`), an annotated `let` (`let a: Array[u8, 4] = s.try_into_array().unwrap();`) or a return type, and where nothing does it is an error that asks for the annotation. Rust's `TryFrom<&[T]> for [T; N]` (`s.try_into()`), which `karac fix` rewrites to this |
| `join` | `fn join(self, sep: Str) -> String where T: Display` | Displays each element, separated by `sep` |
| `concat` | `fn concat(self) -> Vec[U]` for `T = Vec[U]`, `Slice[U]` or `Array[U, N]`; `-> String` for `T = String` or `Str` | A sequence of `Vec`s, `Slice`s or arrays flattens into one `Vec` of every element's items in order, as Rust's does; a sequence of text joins into one `String`. On other elements it joins their `Display` forms, which is deprecated in 0.8.x (`karac fix` writes `join("")`) and an error at the next minor release (design.md § Vec, B-2026-11-11-51) |
| `[]` | `v[i]` and `v[a..b]` | Index operator through `Index` ([design.md §9](../design.md#9-traits)). `v[i]` is `ref T` and panics if out of bounds; `v[a..b]` is a `Slice[T]` |

**Changing in place.** On a `Slice[T]` these need a `mut Slice[T]`.

| Method | Signature | Notes |
|---|---|---|
| `sort` | `fn sort(mut ref self) where T: Ord` | Stable sort, ascending |
| `sort_desc` | `fn sort_desc(mut ref self) where T: Ord` | Stable sort, descending (B-2026-12-24-5) |
| `sort_by` | `fn sort_by(mut ref self, cmp: own MutFn(T, T) -> Ordering)` | Stable sort by a comparison: `w.sort_by(f64.total_cmp)` |
| `sort_by_key` | `fn sort_by_key[K: Ord](mut ref self, key: own MutFn(T) -> K)` | Stable sort by a derived key |
| `reverse` | `fn reverse(mut ref self)` | Reverses in place |
| `cartesian_product_eager` | `fn cartesian_product_eager[U: Clone](ref self, other: ref Vec[U]) -> Vec[(T, U)] where T: Clone` | Every pair in left-major order (duplicates retained), cloning both values. O(n*m) time and output storage; empty when either input is empty |
| `combinations_eager` | `fn combinations_eager(ref self, k: i64) -> Vec[Vec[T]] where T: Clone` | Eagerly allocates C(n,k) vectors and k*C(n,k) cloned elements in index order; empty if `k` out of range, one empty combination for k=0 (B-2026-12-24-14) |
| `permutations_eager` | `fn permutations_eager(ref self) -> Vec[Vec[T]] where T: Clone` | Eagerly allocates n! vectors and n*n! cloned elements in index order, duplicates kept by position; empty input has one empty permutation |
| `fill` | `fn fill(mut ref self, val: T) where T: Clone` | Sets every element to a copy of `val` |
| `swap` | `fn swap(mut ref self, i: i64, j: i64)` | Exchanges the elements at `i` and `j`. Neither value is destroyed, so no `Drop` body runs. Panics if either index is out of bounds; `i == j` does nothing. This is the way to exchange two elements: `let t = xs[i]; xs[i] = xs[j]; xs[j] = t` is rejected for a non-`Copy` `T` |
| `rotate_left` | `fn rotate_left(mut ref self, mid: i64)` | Turns the elements `mid` places toward the front: the element at `mid` comes first. Panics if `mid` is outside `0..=len`. On a `Vec`, an array, or a `mut Slice[T]` (`v[a..b].rotate_left(1)`, B-2026-11-15-35) |
| `rotate_right` | `fn rotate_right(mut ref self, k: i64)` | Turns the elements `k` places toward the back: the last `k` come first. Panics if `k` is outside `0..=len`. On a `Vec`, an array, or a `mut Slice[T]` (`v[a..b].rotate_right(1)`, B-2026-11-15-35) |
| `clone_from_slice` | `fn clone_from_slice(mut ref self, src: Slice[T]) where T: Clone` | Overwrites every element with a clone of the matching element of `src`. Panics if the lengths differ. The element-wise copy for a non-`Copy` `T`: `v[a..b].clone_from_slice(other)` |
| `copy_from_slice` | none | Not a method: Rust's `dst.copy_from_slice(src)` is a range assignment in Kāra, `dst[a..b] = src` for a `Copy` element, and `clone_from_slice` for any other. A call is refused, and `karac fix` rewrites it to whichever of the two fits |
| `split_at_mut` | `fn split_at_mut(mut ref self, mid: i64) -> (mut Slice[T], mut Slice[T])` | Two disjoint mutable halves, `[0, mid)` and `[mid, len)`. Panics if `mid > self.len()`. Both halves may be live at once because their ranges cannot overlap; the sequence itself may not be used while either is live. Handing one half to each task gives statically disjoint parallel writes |
| `[]=` | `v[i] = x` | Index assignment through `IndexMut` ([design.md §9](../design.md#index-and-indexmut)). Panics if out of bounds |
| `[a..b]=` | `v[a..b] = other` | Copies the elements of `other` into the range. Requires `T: Copy`; panics if the lengths differ. For other `T`, use `clone_from_slice` |

The sorts guarantee their result (sorted, and stable where the table says so), not how they get there: the number and order of calls to `cmp` or `key` are unspecified and may change between releases. A comparator that is not a total order leaves the elements in some unspecified permutation, and never panics or loses an element.

## `Vec[T]`

A growable array. It has every [`Slice[T]`](#slicet) method, plus:

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> Vec[T]` | Empty, no allocation |
| `with_capacity` | `fn with_capacity(cap: i64) -> Vec[T]` | Preallocates `cap` slots. `cap < 0` counts as 0, as in `filled` |
| `filled` | `fn filled(n: i64, val: own T) -> Vec[T] where T: Clone` | `n` copies of `val`. `n < 0` counts as 0 |
| `from_fn` | `fn from_fn(n: i64, f: own MutFn(i64) -> T) -> Vec[T]` | `n` elements computed from their index. `n < 0` counts as 0, as in `resize` |
| `as_slice` | `fn as_slice(self) -> Slice[T]` | The whole vector as a `Slice[T]` value |
| `as_ptr` | `fn as_ptr(self) -> *const T` | The address of element 0, for FFI ([design.md §15](../design.md#15-unsafe-ffi-and-layout-control)); `as_mut_ptr` gives `*mut T`. Also on `Array[T, N]`. Valid to hold for an empty vector, never to read through. The pointer holds no borrow, so the vector must outlive every use, and a push may move its buffer |
| `push` | `fn push(mut ref self, val: own T)` | Appends |
| `pop` | `fn pop(mut ref self) -> Option[T]` | Removes the last element |
| `insert` | `fn insert(mut ref self, idx: i64, val: own T)` | Inserts at `idx`, shifting the rest. Panics if `idx > self.len()` |
| `remove` | `fn remove(mut ref self, idx: i64) -> T` | Removes at `idx`, shifting the rest. Panics if out of bounds |
| `remove_first` | `fn remove_first(mut ref self, pred: own MutFn(T) -> bool) -> Option[T]` | Removes and returns the first element satisfying `pred`. O(n) |
| `remove_value` | `fn remove_value(mut ref self, x: ref T) -> bool where T: PartialEq` | Removes the first element equal to `x`, shifting the rest, and returns whether one was present. The by-value counterpart of the index-based `remove`. O(n) |
| `retain` | `fn retain(mut ref self, pred: own MutFn(T) -> bool)` | Keeps the elements satisfying `pred` and drops the rest, in one pass |
| `unique` | `fn unique(ref self) -> Vec[T] where T: PartialEq + Clone` | Eagerly clones the first occurrence of each element, preserving order and leaving the original unchanged. O(n²) comparisons in the worst case and O(n) additional storage; not a lazy iterator adaptor |
| `dedup` | `fn dedup(mut ref self) where T: PartialEq` | Drops consecutive equal elements |
| `dedup_by` | `fn dedup_by(mut ref self, same: own MutFn(T, T) -> bool)` | Drops each element `same` calls equal to the element kept before it, keeping the first of each run. `same` gets the later element first, as in Rust |
| `dedup_by_key` | `fn dedup_by_key[K: PartialEq](mut ref self, key: own MutFn(T) -> K)` | Drops each element whose `key` equals the key of the element kept before it, keeping the first of each run |
| `truncate` | `fn truncate(mut ref self, len: i64)` | Drops the elements from `len` on, first to last ([core semantics §7.8](../core-semantics.md)). Does nothing if `len >= self.len()`; `len < 0` counts as 0, so it clears |
| `set_len` | `unsafe fn set_len(mut ref self, n: i64)` | Sets the length to `n` and drops nothing: the elements from `n` on are forgotten. `n` must be at most `self.len()`, and the caller must already own what those slots held (it read them out through a raw pointer, as `VecIntoIter` does); otherwise the behaviour is undefined. Called inside `unsafe { }`. Rust's `set_len` may also grow into initialized spare capacity; Kāra has no spare-capacity API to initialize it through, so only shrinking is defined, and the interpreter refuses a larger `n` |
| `copy_from_raw` | `unsafe fn copy_from_raw(p: *const T, n: i64) -> Vec[T]` where `T: Copy` | A new vector holding copies of the `n` elements starting at `p`. This is how bytes or values that a C function hands back (`sqlite3_column_blob`, a filled buffer) become Kāra's. `p` must point at `n` readable elements, which the call's `unsafe { }` promises. `n == 0` reads nothing, so a null `p` is allowed then, and a negative `n` panics. It copies: Kāra has no slice view over C memory yet ([deferred.md](../deferred.md#a-slice-view-over-c-memory-slicefrom_raw_parts)) |
| `drain` | `fn drain(mut ref self, r: Range[i64]) -> VecIntoIter[T]` | Removes the elements at `start..end` (the end excluded), shifting the rest down, and returns them front to back. They are removed at once, so dropping the iterator unread still removes them; the elements it has not yielded drop front to back when it drops. Panics if the range is reversed or past the end. Rust's `drain(a..)`, `drain(..b)`, `drain(a..=b)` and `drain(..)` are refused with the `start..end` that means the same as a fix |
| `split_off` | `fn split_off(mut ref self, at: i64) -> Vec[T]` | Moves the elements from `at` on into a new `Vec` and returns it, leaving `[0, at)`. Panics if `at > self.len()` |
| `splice` | `fn splice(mut ref self, at: i64, items: own Vec[T])` | Inserts `items` at `at`, shifting the rest right. Panics if `at` is negative or past the end, as `split_off` does |
| `clear` | `fn clear(mut ref self)` | Drops every element, first to last (§7.8) |
| `resize` | `fn resize(mut ref self, n: i64, val: own T) where T: Clone` | Sets the length to exactly `n`: truncates when shrinking, appends copies of `val` when growing. `n < 0` counts as 0. `val` is cloned into every new slot but the last and moved into the last, as Rust's `resize` does, and dropped when there is no new slot (review-thread ruling 2026-11-16) |
| `extend` | `fn extend[I: IntoIterator[Item = T]](mut ref self, items: own I)` | Appends every item, in order. `a.extend(b)` moves every element of the `Vec` `b` onto the end of `a`. There is no `append`: a borrowed `b` is emptied onto `a` with `a.extend(mem.take(mut b))` |
| `extend_from_slice` | `fn extend_from_slice(mut ref self, items: Slice[T]) where T: Clone` | Appends a clone of every element of `items`, in order, and leaves the source alone: `buf.extend_from_slice(s.bytes())` |
| `capacity` | `fn capacity(self) -> i64` | A lower bound, not an allocator promise: `capacity() >= len()` always, and `capacity() >= len() + n` after `reserve(n)`. The exact value is unspecified, so compare with `>=` |
| `reserve` | `fn reserve(mut ref self, additional: i64)` | Makes room for `additional` more elements; it may over-allocate. `additional <= 0` does nothing. Never changes `len()` |
| `reserve_exact` | `fn reserve_exact(mut ref self, additional: i64)` | As `reserve`, but asks for no slack beyond `len() + additional` |
| `transpose` | `fn transpose(self) -> Vec[Vec[T]] where T: Clone` | Only on nested `Vec[Vec[T]]`: transpose, ragged rows truncate to shortest, source unchanged (B-2026-12-25-12) |

Build a `Vec` from an iterator with `collect` ([iterators.md](iterators.md)).

## `Map[K, V, H]`

`Map[K, V, H = SipHash13BuildHasher]` where `K: Hash + Eq` and `H: BuildHasher`. The third parameter picks the hasher; see [Hashing](#hashing).

The bound holds wherever a table type is written, not only where a table is built. A key that is a type parameter needs the bound on the item that declares the parameter: `struct Matcher[T] { b2j: Map[T, Vec[i64]] }` is an error, and `struct Matcher[T: Hash + Eq]` is required there and on every impl or function that writes `Map[T, _]`. `karac fix` adds the bound. The same holds for `Set[T]`.

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> Map[K, V, H]` | Empty map |
| `from` | `fn from(pairs: own Vec[(K, V)]) -> Map[K, V, H]` | Builds a map from key-value pairs |
| `insert` | `fn insert(mut ref self, key: own K, val: own V) -> Option[V]` | Returns the previous value if the key was present |
| `extend` | `fn extend[I: IntoIterator[Item = (K, V)]](mut ref self, items: own I)` | Inserts every pair, in order; a later pair replaces an earlier value, as `insert` does |
| `get` | `fn get(self, key: K) -> Option[ref V]` | Lookup. For a `Copy` value, `m.get(k) ?? d` supplies a default and yields a `V` (`counts.get(word) ?? 0`); otherwise write `m.get(k).cloned() ?? d` |
| `get_mut` | `fn get_mut(mut ref self, key: K) -> Option[mut ref V]` | Lookup for in-place change |
| `remove` | `fn remove(mut ref self, key: K) -> Option[V]` | Removes and returns the value |
| `contains_key` | `fn contains_key(self, key: K) -> bool` | |
| `len` | `fn len(self) -> i64` | Number of entries |
| `is_empty` | `fn is_empty(self) -> bool` | `self.len() == 0` |
| `keys` | `fn keys(self) -> impl Iterator[Item = ref K]` | |
| `values` | `fn values(self) -> impl Iterator[Item = ref V]` | |
| `values_mut` | `fn values_mut(mut ref self) -> impl Iterator[Item = mut ref V]` | Each value, for in-place change |
| `into_keys` | `fn into_keys(own self) -> impl Iterator[Item = K]` | Consumes the map; values drop |
| `into_values` | `fn into_values(own self) -> impl Iterator[Item = V]` | Consumes the map; keys drop |
| `retain` | `fn retain(mut ref self, pred: own MutFn(K, mut ref V) -> bool)` | Keeps the entries for which `pred` returns `true` and drops the rest, in one pass. `pred` borrows the key and may change the value |
| `entry` | `fn entry(mut ref self, key: own K) -> Entry[K, V]` | The slot for `key`, occupied or vacant |
| `clear` | `fn clear(mut ref self)` | Drops every entry |
| `reserve` | `fn reserve(mut ref self, additional: i64)` | Makes room for `additional` more entries. `additional <= 0` does nothing. There is no `capacity()`: the bucket count is not part of the contract |
| `[]` | `m[key]` | Index operator through `Index`. Panics if the key is missing |
| `[]=` | `m[key] = val` | Index assignment through `IndexSet` ([design.md §9](../design.md#index-and-indexmut)): inserts the entry, or replaces and drops the old value. `m[key] += 1` and `m[key].push(x)` go through `IndexMut` and panic if the key is missing; use `entry` for those |

**`Entry[K, V]`: insert or modify in place.** `entry` gives one lookup with an in-place update path, with no second hash and no key clone:

```kara
enum Entry[K, V] {
    Occupied { value: mut ref V },
    Vacant { key: K, map: mut ref Map[K, V] },
}

impl[K: Hash + Eq, V] Entry[K, V] {
    fn or_insert(own self, default: own V) -> mut ref V
    fn or_insert_with(own self, f: own OnceFn() -> V) -> mut ref V
    fn and_modify(own self, f: own OnceFn(mut ref V)) -> Entry[K, V]
}
```

Append to a per-key `Vec` without cloning:

```kara,fragment
self.table.entry(key).or_insert_with(Vec.new).push(row);
```

`or_insert` and `or_insert_with` return a `mut ref V` into the map, which borrows the map ([core-semantics.md §5.4](../core-semantics.md#5-references-and-views-c5)). `and_modify` changes an occupied entry and returns the entry for further chaining.

**Iteration order is unspecified and varies between runs.** The default hasher is seeded per process (see [Hashing](#hashing)), so the order of iteration differs from one run to the next. Code that needs a stable order (sorted output, snapshot tests, reproducible runs) uses `SortedMap`. `Set` behaves the same way.

**Destruction order follows iteration order.** When a `Map` or `Set` drops, every element drops exactly once, in the unspecified iteration order, and within an entry the key drops before the value. `SortedMap` and `SortedSet` drop in key order. See [core-semantics.md §7.8](../core-semantics.md#7-destruction-c6-supersedes-the-drop-judgment-0). A program whose output depends on the order in which `Map` elements run their `Drop` bodies depends on unspecified behaviour.

## `Set[T, H]`

`Set[T, H = SipHash13BuildHasher]` where `T: Hash + Eq`.

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> Set[T, H]` | Empty set |
| `from` | `fn from(items: own Vec[T]) -> Set[T, H]` | Builds a set from a list; duplicates collapse |
| `insert` | `fn insert(mut ref self, val: own T) -> bool` | `false` if already present |
| `extend` | `fn extend[I: IntoIterator[Item = T]](mut ref self, items: own I)` | Inserts every item |
| `remove` | `fn remove(mut ref self, val: T) -> bool` | `true` if it was present |
| `contains` | `fn contains(self, val: T) -> bool` | Membership test |
| `len` | `fn len(self) -> i64` | Number of elements |
| `is_empty` | `fn is_empty(self) -> bool` | `self.len() == 0` |
| `union` | `fn union(self, other: Set[T, H]) -> Set[T, H]` | |
| `intersection` | `fn intersection(self, other: Set[T, H]) -> Set[T, H]` | |
| `difference` | `fn difference(self, other: Set[T, H]) -> Set[T, H]` | Elements of `self` not in `other` |
| `is_disjoint` | `fn is_disjoint(self, other: Set[T, H]) -> bool` | No element of `self` is in `other` |
| `is_subset` | `fn is_subset(self, other: Set[T, H]) -> bool` | Every element of `self` is in `other` |
| `is_superset` | `fn is_superset(self, other: Set[T, H]) -> bool` | Every element of `other` is in `self` |
| `retain` | `fn retain(mut ref self, pred: own MutFn(T) -> bool)` | Keeps the elements satisfying `pred` and drops the rest |
| `reserve` | `fn reserve(mut ref self, additional: i64)` | As `Map.reserve` |
| `clear` | `fn clear(mut ref self)` | Drops every element |

## `SortedMap[K, V]`

A B-tree map, `K: Ord`. Every operation is O(log n), and iteration is in ascending key order.

**Complexity under the MIR interpreter.** The O(log n) bounds for `SortedMap` and `SortedSet` are those of compiled code (`karac build`, and `karac run` and `karac test` through the JIT). `karac repl`, comptime evaluation and the `--interp` flags run on the MIR interpreter, which keeps a sorted table's entries where they were inserted and their key order in an index of slots in chunks of at most 1024: a lookup is O(log n) comparisons, and an insert or removal is O(log n) comparisons plus O(1024 + n / 1024) slot moves, so no entry moves (B-2026-11-21-50; an insert used to shift every later entry, which made 10^5 inserts in falling order quadratic). The interpreter is the reference for semantics, not for speed ([design.md § Compilation model](../design.md#compilation-model), principle 4).

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> SortedMap[K, V]` | Empty map |
| `from` | `fn from(pairs: own Vec[(K, V)]) -> SortedMap[K, V]` | Builds a map from key-value pairs; a repeated key keeps its last value |
| `insert` | `fn insert(mut ref self, key: own K, val: own V) -> Option[V]` | Returns the previous value if the key was present |
| `extend` | `fn extend[I: IntoIterator[Item = (K, V)]](mut ref self, items: own I)` | Inserts every pair, in order; a later pair replaces an earlier value |
| `get` | `fn get(self, key: K) -> Option[ref V]` | |
| `get_mut` | `fn get_mut(mut ref self, key: K) -> Option[mut ref V]` | Lookup for in-place change, as for `Map` |
| `remove` | `fn remove(mut ref self, key: K) -> Option[V]` | |
| `contains_key` | `fn contains_key(self, key: K) -> bool` | |
| `entry` | `fn entry(mut ref self, key: own K) -> Entry[K, V]` | The slot for `key`, occupied or vacant, as for `Map` |
| `len` | `fn len(self) -> i64` | |
| `is_empty` | `fn is_empty(self) -> bool` | |
| `keys` | `fn keys(self) -> impl Iterator[Item = ref K]` | Ascending |
| `values` | `fn values(self) -> impl Iterator[Item = ref V]` | In key order |
| `range` | `fn range(self, from: K, to: K) -> impl Iterator[Item = (ref K, ref V)]` | Entries with keys in `[from, to)`, half-open like `from..to`. Empty if `from >= to` |
| `range_inclusive` | `fn range_inclusive(self, from: K, to: K) -> impl Iterator[Item = (ref K, ref V)]` | Entries with keys in `[from, to]`, like `from..=to`. Empty if `from > to` |
| `range_from` | `fn range_from(self, from: K) -> impl Iterator[Item = (ref K, ref V)]` | Entries with keys `>= from`, ascending, like Rust's `range(from..)`: a prefix scan is `range_from(prefix).take_while(\|(k, _)\| k.starts_with(prefix))` |
| `rank` | `fn rank(self, key: K) -> i64` | How many keys are `< key` (B-2026-12-24-13) |
| `floor` | `fn floor(self, key: K) -> Option[(ref K, ref V)]` | The entry with the largest key `<= key` |
| `ceiling` | `fn ceiling(self, key: K) -> Option[(ref K, ref V)]` | The entry with the smallest key `>= key` |
| `lower` | `fn lower(self, key: K) -> Option[(ref K, ref V)]` | The entry with the largest key `< key`. Rust's `range(..k).next_back()` |
| `higher` | `fn higher(self, key: K) -> Option[(ref K, ref V)]` | The entry with the smallest key `> key`. Rust's `range((Excluded(k), Unbounded)).next()`, so an SNMP `GETNEXT` is `mib.higher(oid)` |
| `first` | `fn first(self) -> Option[(ref K, ref V)]` | The entry with the smallest key. Rust's `first_key_value` |
| `last` | `fn last(self) -> Option[(ref K, ref V)]` | The entry with the largest key. Rust's `last_key_value` |
| `pop_first` | `fn pop_first(mut ref self) -> Option[(K, V)]` | Removes and returns the entry with the smallest key |
| `pop_last` | `fn pop_last(mut ref self) -> Option[(K, V)]` | Removes and returns the entry with the largest key |
| `values_mut` | `fn values_mut(mut ref self) -> impl Iterator[Item = mut ref V]` | In key order |
| `into_keys` | `fn into_keys(own self) -> impl Iterator[Item = K]` | Ascending; values drop |
| `into_values` | `fn into_values(own self) -> impl Iterator[Item = V]` | In key order; keys drop |
| `retain` | `fn retain(mut ref self, pred: own MutFn(K, mut ref V) -> bool)` | As `Map.retain`, in key order |
| `clear` | `fn clear(mut ref self)` | Drops every entry in key order |
| `[]` | `m[key]` | Index operator through `Index`. Panics if the key is missing |
| `[]=` | `m[key] = val` | Index assignment through `IndexSet`, as for `Map` |

## `SortedSet[T]`

A B-tree set, `T: Ord`. Every operation is O(log n), and iteration is in ascending order. Use `Set[T]` for membership tests alone; use `SortedSet[T]` for min, max, ordered iteration or range queries.

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> SortedSet[T]` | Empty set |
| `from` | `fn from(items: own Vec[T]) -> SortedSet[T]` | Builds a set from a list; duplicates collapse |
| `insert` | `fn insert(mut ref self, val: own T) -> bool` | `false` if already present |
| `extend` | `fn extend[I: IntoIterator[Item = T]](mut ref self, items: own I)` | Inserts every item |
| `remove` | `fn remove(mut ref self, val: T) -> bool` | `true` if it was present |
| `contains` | `fn contains(self, val: T) -> bool` | |
| `min` | `fn min(self) -> Option[ref T]` | Smallest element |
| `max` | `fn max(self) -> Option[ref T]` | Largest element |
| `pop_first` | `fn pop_first(mut ref self) -> Option[T]` | Removes and returns the smallest element |
| `pop_last` | `fn pop_last(mut ref self) -> Option[T]` | Removes and returns the largest element |
| `clear` | `fn clear(mut ref self)` | Drops every element in ascending order, as `SortedMap.clear` drops its entries in key order (B-2026-11-26-12) |
| `retain` | `fn retain(mut ref self, pred: own MutFn(T) -> bool)` | Keeps the elements satisfying `pred`, in ascending order |
| `range` | `fn range(self, from: T, to: T) -> impl Iterator[Item = ref T]` | Elements in `[from, to)`, ascending, half-open like `from..to`. Empty if `from >= to` |
| `range_inclusive` | `fn range_inclusive(self, from: T, to: T) -> impl Iterator[Item = ref T]` | Elements in `[from, to]`, ascending, like `from..=to`. Empty if `from > to` |
| `range_from` | `fn range_from(self, from: T) -> impl Iterator[Item = ref T]` | Elements `>= from`, ascending, like Rust's `range(from..)` |
| `floor` | `fn floor(self, val: T) -> Option[ref T]` | The largest element `<= val`, as `SortedMap.floor` |
| `ceiling` | `fn ceiling(self, val: T) -> Option[ref T]` | The smallest element `>= val` |
| `lower` | `fn lower(self, val: T) -> Option[ref T]` | The largest element `< val`. Rust's `range(..val).next_back()` |
| `higher` | `fn higher(self, val: T) -> Option[ref T]` | The smallest element `> val`. Rust's `range((Excluded(val), Unbounded)).next()` |
| `len` | `fn len(self) -> i64` | |
| `is_empty` | `fn is_empty(self) -> bool` | |
| `union` | `fn union(self, other: SortedSet[T]) -> SortedSet[T]` | |
| `intersection` | `fn intersection(self, other: SortedSet[T]) -> SortedSet[T]` | |
| `difference` | `fn difference(self, other: SortedSet[T]) -> SortedSet[T]` | |
| `is_disjoint` | `fn is_disjoint(self, other: SortedSet[T]) -> bool` | |
| `is_subset` | `fn is_subset(self, other: SortedSet[T]) -> bool` | |
| `is_superset` | `fn is_superset(self, other: SortedSet[T]) -> bool` | |

## Lookup by view

On a `Map`, `Set`, `SortedMap` or `SortedSet` whose key is a `String` or a `Vec[T]`, the lookup methods take the key's view: `Str` for a `String` key, `Slice[T]` for a `Vec[T]` key. The lookup methods are `get`, `get_mut`, `contains`, `contains_key` and `remove`. A lookup with a slice of other text then allocates nothing:

```kara
let n = keywords.get(src[start..end]) ?? 0     // keywords: Map[String, i64]
if seen.contains(cand) { ... }                  // seen: Set[String], cand: Str
```

A `String` or `Vec[T]` argument still works, borrowed, because a `String` passes as `Str` and a `Vec[T]` as `Slice[T]` at a call boundary ([design.md Strings](../design.md#strings)). Every other key type is looked up by `K`, as the tables above show. Methods that store a key (`insert`, `entry`) still take an owned `K`, and `range`, `floor`, `ceiling`, `lower` and `higher` take `K`.

The same holds for the searches of a sequence of `String` or `Vec[T]` elements: `contains` on a `Slice`, `Vec`, `Array` or `VecDeque`, and `binary_search` where it exists, take the element's view, so `["inc", "dec"].contains(cmd)` with `cmd: Str` and `names.contains(s)` on a `Vec[String]` allocate nothing. The literals of such a list stay `String`s; the argument does not change the element type (review-thread ruling 2026-11-08, B-2026-11-08-55).

This works because a view and its owner hash, compare and order identically: `s.as_str()` and `s` give the same `hash`, `==` and `cmp` results against any other key, and so do `v.as_slice()` and `v`. There is no user-facing trait for this (Rust's `Borrow`). A user key type is looked up by the key type itself; see [deferred.md](../deferred.md).

## `VecDeque[T]`

A ring buffer with O(1) push and pop at both ends.

`dq[i]` is the element's place, with index 0 at the front: it reads and writes in place (`dq[i].1 -= 1`, `dq[dq.len() - 1] = x`) and panics when `i` is out of range, as a `Vec`'s does. So there is no `front_mut`, `back_mut` or `get_mut`: `karac fix` rewrites Rust's to the index, guarded by a length test, as it rewrites a `Vec`'s `last_mut`.

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> VecDeque[T]` | Empty deque |
| `with_capacity` | `fn with_capacity(cap: i64) -> VecDeque[T]` | Preallocates `cap` slots. `cap < 0` counts as 0, as for `Vec` |
| `try_with_capacity` | `fn try_with_capacity(cap: i64) -> Result[VecDeque[T], AllocError]` | As `with_capacity`, with allocation failure as an `Err` ([Fallible twins](#fallible-allocation)) |
| `from` | `fn from(v: own Vec[T]) -> VecDeque[T]` | The vector's elements, front to back in the vector's order (B-2026-12-24-2) |
| `push_back` | `fn push_back(mut ref self, val: own T)` | |
| `push_front` | `fn push_front(mut ref self, val: own T)` | |
| `pop_back` | `fn pop_back(mut ref self) -> Option[T]` | |
| `pop_front` | `fn pop_front(mut ref self) -> Option[T]` | |
| `front` | `fn front(self) -> Option[ref T]` | The element `pop_front` would return |
| `back` | `fn back(self) -> Option[ref T]` | The element `pop_back` would return |
| `get` | `fn get(self, idx: i64) -> Option[ref T]` | Index 0 is the front |
| `len` | `fn len(self) -> i64` | |
| `is_empty` | `fn is_empty(self) -> bool` | |
| `clear` | `fn clear(mut ref self)` | Drops every element front to back, in logical order |
| `contains` | `fn contains(self, val: T) -> bool where T: PartialEq` | Linear search |
| `insert` | `fn insert(mut ref self, idx: i64, val: own T)` | Inserts at `idx` (0 is the front), shifting toward the nearer end. Panics if `idx > self.len()` |
| `remove` | `fn remove(mut ref self, idx: i64) -> T` | Removes at `idx`, shifting from the nearer end. Panics if out of bounds |
| `swap` | `fn swap(mut ref self, i: i64, j: i64)` | As `Vec.swap` |
| `retain` | `fn retain(mut ref self, pred: own MutFn(T) -> bool)` | Keeps the elements satisfying `pred`, front to back |
| `truncate` | `fn truncate(mut ref self, len: i64)` | Drops the elements from index `len` to the back, front to back. Does nothing if `len >= self.len()`; `len < 0` counts as 0, so it clears |
| `extend` | `fn extend[I: IntoIterator[Item = T]](mut ref self, items: own I)` | Pushes every item onto the back, in order |

These are the whole surface, with iteration and the traits below. A `VecDeque` is not contiguous, so the methods that need one slice (`sort`, `dedup`, `binary_search`, `reverse`, ranges and `as_slice`) are refused with a diagnostic; collect into a `Vec` for them (`Vec.from_iter(dq.into_iter())`), as Rust's `make_contiguous` would (review-thread ruling 2026-10-26, from the ADR-3 collections audit).

## `PriorityQueue[T]`

A binary heap, `T: Ord`: a `Vec[T]` arranged so that the next element out is at the root. `push` and `pop` are O(log n); `peek`, `len` and `is_empty` are O(1); building from a vector is O(n).

**Direction.** `PriorityQueue.new()` pops the smallest element first, as Java's `PriorityQueue` and Python's `heapq` do. `PriorityQueue.max_first()` pops the largest first. This is the opposite of Rust's `BinaryHeap`. The direction is a field of the queue, not a second type, so a queue can be passed to generic code without its direction entering the signature.

**Not provided:** `decrease_key` (`push` returns no handle) and a cheap `merge`. Both need a Fibonacci or pairing heap. For ordered iteration over the whole collection, use `SortedSet[T]`.

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new() -> PriorityQueue[T]` | Empty, smallest first |
| `max_first` | `fn max_first() -> PriorityQueue[T]` | Empty, largest first |
| `from` | `fn from(v: own Vec[T]) -> PriorityQueue[T]` | O(n) build, smallest first |
| `max_first_from` | `fn max_first_from(v: own Vec[T]) -> PriorityQueue[T]` | O(n) build, largest first |
| `push` | `fn push(mut ref self, x: own T)` | O(log n) |
| `peek` | `fn peek(self) -> Option[ref T]` | The next element, without removing it |
| `pop` | `fn pop(mut ref self) -> Option[T]` | Removes and returns the next element |
| `remove` | `fn remove(mut ref self, x: ref T) -> bool` | Removes one occurrence of the exact value `x`, returning whether one was present. O(n) (B-2026-12-24-3) |
| `len` | `fn len(self) -> i64` | |
| `is_empty` | `fn is_empty(self) -> bool` | |
| `clear` | `fn clear(mut ref self)` | Drops every element, in the order `iter()` visits them |
| `into_sorted_vec` | `fn into_sorted_vec(own self) -> Vec[T]` | Consumes the queue in pop order: ascending for smallest-first, descending for largest-first |
| `iter` | `fn iter(self) -> VecIter[T]` | Every element once, in the queue's own order, not pop order |
| `into_vec` | `fn into_vec(own self) -> Vec[T]` | The backing vector, in `iter`'s order, unsorted |

The queue's own order, which `iter`, `into_iter`, `for` and `Display` follow, is the order of its backing vector, as with Rust's `BinaryHeap::iter`. It is fixed by the pushes, pops and removals that built the queue, so it is the same on every run and every backend, but it is not pop order; `into_sorted_vec` gives that (kata 1086, B-2026-11-09-41).

```kara
let mut pq: PriorityQueue[i64] = PriorityQueue.new();
pq.push(5);
pq.push(1);
pq.push(4);
match pq.peek() { Some(v) => { println(v); } None => {} }  // 1; the queue still holds 3
match pq.pop() { Some(v) => { println(v); } None => {} }   // 1; now it holds 2

let sorted = PriorityQueue.from([9, 7, 8, 1, 3]).into_sorted_vec();   // [1, 3, 7, 8, 9]
```

## Iteration

Every collection works with `for`. A collection is `Iterable`, so `for x in c` borrows `c`; `c.into_iter()` is an `Iterator`, so `for x in c.into_iter()` consumes `c` ([core-semantics.md §4.6](../core-semantics.md#4-parameters-calls-and-patterns)). The iterator methods are:

| Collection | `iter()` item | `iter_mut()` item | `into_iter()` item | Order |
|---|---|---|---|---|
| `Vec[T]`, `Array[T, N]`, `Slice[T]` | `ref T` | `mut ref T` | `T` | Index order |
| `Map[K, V]` | `(ref K, ref V)` | `(ref K, mut ref V)` | `(K, V)` | Unspecified |
| `Set[T]` | `ref T` | none | `T` | Unspecified |
| `VecDeque[T]` | `ref T` | `mut ref T` | `T` | Front to back |
| `SortedMap[K, V]` | `(ref K, ref V)` | `(ref K, mut ref V)` | `(K, V)` | Ascending key |
| `SortedSet[T]` | `ref T` | none | `T` | Ascending |
| `PriorityQueue[T]` | `ref T` | none | `T` | The queue's own order, not pop order |

`Set`, `SortedSet` and `PriorityQueue` have no `iter_mut`, because changing an element in place would break the hash, the ordering or the heap. `iter()` borrows the collection, `iter_mut()` borrows it mutably for the whole iteration, and `into_iter()` consumes it. Each returns `impl Iterator` with the item shown. `into_iter` is each collection's `IntoIterator` impl ([design.md § `Iterator` and `Iterable`](../design.md#iterator-and-iterable)), so a generic `C: IntoIterator[Item = T]` takes any of them, and an iterator or range as well: every `Iterator` is `IntoIterator` of itself. Each collection's `extend` is likewise its `Extend` impl (`std.iter.Extend`, [design.md §9](../design.md#9-traits)), so `fn fill[C: Extend[i64]](c: mut ref C)` takes a `Vec`, `VecDeque`, `Set` or `SortedSet` of `i64`.

## Common traits

`Vec`, `Map`, `Set`, `VecDeque`, `SortedMap`, `SortedSet` and `PriorityQueue` implement `Clone`. Every collection implements `Display` when its elements implement `Display`, and `FromIterator` for its natural element type, so `collect` can build it. `Display` adds only punctuation, never a type name ([design.md §9](../design.md#9-traits)): `Vec`, `Array`, `Slice`, `VecDeque` and `PriorityQueue` (in its own order) render as `[a, b]`, `Map` and `SortedMap` as `{k: v, k2: v2}`, and `Set` and `SortedSet` as `{a, b}`; empty ones render as `[]` or `{}`.

`Vec[T]`, `Array[T, N]`, `Slice[T]` and `VecDeque[T]` implement `PartialEq` (with `Rhs = Self`) when `T: PartialEq`, and `Eq` when `T: Eq`: two sequences are equal when they have the same length and equal elements in order. They implement `PartialOrd` and `Ord` when `T` does, comparing lexicographically. The comparison traits borrow both operands ([design.md §9](../design.md#operator-traits)).

`Map[K, V]` and `SortedMap[K, V]` implement `PartialEq` when `V: PartialEq`, and `Eq` when `V: Eq`: two maps are equal when they hold the same keys and each key's values are equal. `Set[T]` and `SortedSet[T]` implement `PartialEq` and `Eq`: two sets are equal when they hold the same elements. Order plays no part, so a `Map` equals a `Map` built by inserting the same entries in another order, and iteration order (random per process for `Map` and `Set`) never affects the result. A struct holding one of them can derive `PartialEq`. They implement no `PartialOrd`; compare `m.iter()` sequences of a `SortedMap` when an order is meant (review-thread ruling 2026-11-08, from the probe's JSON pass).

## `Arena[T]` and `SlotMap[T]`

Two allocation primitives are library types, not language features:
- **`Arena[T]`** is a bulk allocator with one lifetime. Every item is freed together when the arena drops, which suits cache-friendly batch work such as parse trees and per-frame game data. Items cannot be removed one at a time. `Arena.new()` makes one; `a.push(x)` stores `x` and returns an `ArenaRef[T]`, `a.get(r)` returns `ref T`, and `a.len()` counts the items. `a.high_water_mark()` returns an `ArenaCheckpoint`, and `a.rewind_to(cp)` drops everything pushed after it, which makes any `ArenaRef` from after the checkpoint dangle.
- **`SlotMap[T]`** is a generational-handle allocator with a lifetime per item. Items are inserted and removed one at a time; `slots.insert(x)` returns a `Handle[T]`, and `slots.get(h)` returns `Option[ref T]`, which is `None` when the handle is stale. Use it when items have independent lifetimes and stale-handle detection matters (entities, connection tables), and for self-referential data that is deduplicated rather than shared: a type table holds a `SlotMap[Type]`, and the recursive positions hold `Handle[Type]` ([design.md §11](../design.md#cycles-and-weak)). Not yet implemented. The name `Pool` belongs to the connection pool, in [pool.md](pool.md).

## Fallible allocation

An allocation can fail at run time: the kernel refuses memory, a fixed heap region is full, or a requested capacity is too large to represent. Every collection method that allocates comes in two forms: the plain method, which panics on allocation failure, and a `try_*` twin that returns the failure as a value.

**Default behaviour.** Every allocating method (`Vec.push`, `Vec.insert`, `Vec.extend`, `Vec.reserve`, `Vec.with_capacity`, `String.push`, `String.push_str`, `Map.insert`, `Set.insert` and the rest) panics when the allocation fails ([core-semantics.md §10](../core-semantics.md#10-panics-and-errors-c8)). Most code cannot do anything useful when memory runs out, so this is the default. That panic is covered by the method's `allocates(Heap)` effect, not by a separate `panics` ([design.md §12](../design.md#default-permitted-effects)).

**Fallible twins.** Each panicking method has a `try_*` companion. Operations that report only success or failure return `Result[(), AllocError]` (`try_push`, `try_insert` on a `Vec` or `VecDeque`, `try_reserve`, `try_extend`). A twin whose panicking method returns a value returns that value in the `Ok`: `Map.try_insert(k, v)` is `Result[Option[V], AllocError]`, the displaced value as `insert` returns it, and `Set.try_insert(x)` is `Result[bool, AllocError]`. Constructors and capacity-bearing operations return `Result[T, AllocError]` (`try_with_capacity`, `try_new`).

```kara
// Panics on allocation failure
let mut v: Vec[i64] = Vec.new();
v.push(42);

// Returns the failure as a value
let mut w: Vec[i64] = Vec.try_with_capacity(1024)?;
w.try_push(42)?;
```

The two forms are independent, and the fallible one is always available. A caller that wants explicit handling at one site calls `try_push(x)?` there.

**`AllocError`** is a prelude type:

```kara
enum AllocError {
    OutOfMemory { requested_bytes: i64 },
    CapacityOverflow,
}
```

`OutOfMemory` carries the byte count the allocator could not satisfy, for diagnostics, retrying with a smaller request, or telemetry. `CapacityOverflow` means the requested capacity could not be represented, so the allocator was never asked; it is a logic error that code should catch at its input boundary by validating sizes before allocating. `AllocError` implements `Debug`, `Display`, `Eq` and `Copy`. Its `Display` names the byte count for `OutOfMemory` and prints "capacity overflow" for `CapacityOverflow`. A `Result[T, AllocError]` propagates through `?` like any other `Result`; a function that calls `try_*` methods converts `AllocError` into its own error type with `From`.

**Methods and their twins:**

| Type | Panicking method | Fallible twin |
|---|---|---|
| `Vec[T]` | `new()` | `new()` (does not allocate) |
|  | `with_capacity(n)` | `try_with_capacity(n)` |
|  | `push(x)` | `try_push(x)` |
|  | `insert(i, x)` | `try_insert(i, x)` |
|  | `extend(items)` | `try_extend(items)` |
|  | `extend_from_slice(items)` | `try_extend_from_slice(items)` |
|  | `reserve(n)` | `try_reserve(n)` |
|  | `reserve_exact(n)` | `try_reserve_exact(n)` |
|  | `resize(n, val)` | `try_resize(n, val)` |
|  | `clone()` | `try_clone()` |
|  | `collect()` into a `Vec` | `Vec.try_from_iter(iter)` |
| `String` | `new()` | `new()` (does not allocate) |
|  | `push(c)` | `try_push(c)` |
|  | `push_str(s)` | `try_push_str(s)` |
|  | `with_capacity(n)` | `try_with_capacity(n)` |
|  | `reserve(n)` | `try_reserve(n)` |
|  | `clone()` | `try_clone()` |
| `Map[K, V]`, `Set[T]`, `VecDeque[T]`, `SortedSet[T]` | `new()` | `new()` (does not allocate) |
|  | `with_capacity(n)` (where present) | `try_with_capacity(n)` |
|  | `insert(...)` | `try_insert(...)` |
|  | `reserve(n)` (where present) | `try_reserve(n)` |
|  | `clone()` | `try_clone()` |

**Why two methods, not one return type that depends on configuration.** A return type that changed with project configuration (`fn push(...)` returning `()` in one build and `Result[(), AllocError]` in another) would break generic code: a function calling `v.push(x)` could not compile both ways, and library code would split into two trees. With two methods, the caller picks the form it needs and generic code calls that form: `fn fill[T: Clone](v: mut ref Vec[T], n: i64, val: T) -> Result[(), AllocError]` calls `try_push` and compiles the same everywhere.

A project-wide switch that rejects the panicking forms is part of the systems track ([deferred.md](../deferred.md#systems)).

## Hashing

To key a table by handle identity rather than by value, use `Identity[T]` (`Map[Identity[Node], Node]`, `Set[Identity[Node]]`): see [design.md §11 Identity keys](../design.md#shared-types).

`Map` and `Set` hash their keys through two traits. `Hash` (a type's way of feeding itself to a hasher) and `derive(Hash)` are in [design.md §9](../design.md#9-traits), together with the rule that equal values must feed identical bytes. The other half, in `std.hash`, is the hasher:

```kara
trait Hasher {
    fn write(mut ref self, bytes: Slice[u8]);
    fn finish(self) -> u64;

    // Provided methods that feed fixed-width integers through `write`:
    fn write_u8(mut ref self, n: u8)    { self.write([n]); }
    fn write_u16(mut ref self, n: u16)  { self.write(n.to_ne_bytes()); }
    fn write_u32(mut ref self, n: u32)  { self.write(n.to_ne_bytes()); }
    fn write_u64(mut ref self, n: u64)  { self.write(n.to_ne_bytes()); }
    // and the same for the other integer widths
}

trait BuildHasher {
    type Hasher: Hasher;
    fn build(self) -> Self.Hasher;
}
```

The split lets the hash algorithm be a property of the table, not of the key: `Map[K, V, FxBuildHasher]` and `Map[K, V, SipHash13BuildHasher]` use the same `Hash` impls for `K`. A `BuildHasher` makes a fresh `Hasher` for each hash, so per-hash state (the `Hasher`) stays separate from per-table configuration (the builder).

**Hashers the library provides.**
- `SipHash13BuildHasher` is the default for `Map[K, V]` and `Set[T]`. It is resistant to hash flooding and keyed from a random value chosen once per process: the operating system's random source (`/dev/urandom` on Unix, `random_get` on `wasm_wasi`). An embedded build, which has none, uses a fixed key. The default may change in a future Kāra version if a better algorithm of the same kind becomes standard.
- `FxBuildHasher` is fast and unkeyed. A table that names it gives up the protection against hash flooding.

Both are ordinary `BuildHasher` types: `build()` makes a `SipHash13Hasher` or an `FxHasher` (`std.hash`), whose `finish` digests the bytes written with the same function a table of that hasher uses, and either meets a `B: BuildHasher` bound. A `Map` or `Set` that names one still hashes through a native fast path inside the table rather than through these types; the digests are the same either way (B-2026-10-25-31, B-2026-11-17-66).

**A user hasher** is any type that implements `BuildHasher`, named in the table's last type parameter: `Map[K, V, MyBuildHasher]`, `Set[T, MyBuildHasher]`. The builder must be a struct with no fields, because the table names its builder as a type and constructs it itself; a seed belongs inside `build()`. A field-carrying builder is a compile error.

**Keys use their own impls.** A table hashes each key through the key type's `Hash` impl and compares keys through its `PartialEq` impl (which `Eq` requires), whether derived or written by hand. So an impl that deliberately ignores a field puts two keys that differ only in that field in the same slot. `Hash` decides which bytes a key contributes and the table's `BuildHasher` decides how those bytes become a digest, so a hand-written `Hash` composes with any hasher.

**What the built-in types feed.** The library's `Hash` impls feed these bytes, so a user hasher sees the same input on every backend:
- an integer: its own width through `write_<width>` (`write_i64` for `i64`, `write_u8` for `u8`), native-endian;
- `bool`: `write_u8` of 0 or 1; `char`: `write_u32` of its scalar value;
- `F32` and `F64` ([design.md § Floats](../design.md)): `write_u32` / `write_u64` of the bits, because the wrappers compare by bits, so `-0.0` and `0.0` are different keys and NaN (canonicalized on construction) equals itself. The primitives `f32` and `f64` have no `Hash`, so `Map[f64, V]` is refused; wrap the key in `F64`;
- `String` and `Str`: `write` of the UTF-8 bytes, then `write_u8(0xff)`, so `("ab", "c")` and `("a", "bc")` feed different bytes;
- `Vec`, `Array` and `Slice`: `write_usize` of the length, then each element;
- a tuple, and a `derive(Hash)` struct: each field in order; a `derive(Hash)` enum: `write_u32` of the variant's index, then its payload's fields in order;
- `Option[T]` and `Result[T, E]` as the enums they are.

**Stability policy.** The default hasher's values are not stable across runs, across Kāra versions or across targets. This matches Python and modern Java: the common use is in-memory keying, and the common attack is hash flooding from adversarial input. Iteration order changes with them (see [`Map`](#mapk-v-h)). For testing, the environment variable `KARAC_HASH_SEED` (a decimal or `0x`-hexadecimal `u64`) pins the per-process key so that a run can be reproduced, on `wasm_wasi` too (read from the WASI environment), where a pin gives the order the same pin gives natively; a value that is not one warns on stderr, and that run's key is random. It is a testing aid only: a deployment must not set it, since a known key gives up the protection the default exists for.

**Stable digests use `StableHash`, not `Hash`.** Content addressing, on-disk indexes, snapshot tests and sharding need a digest that never changes. `StableHash` provides explicit, versioned functions for this. They take bytes, name the algorithm in the function name, take the key as an argument, and are versioned separately from the `Hash` trait. `karac explain --concept=stable-hash` points users who reach for `Hash` here.

```kara
import std.hash.{StableHash};

fn content_id(payload: Str) -> u64 {
    StableHash.siphash24(payload.bytes(), 0, 0)
}
```

`StableHash.siphash24(bytes: Slice[u8], k0: u64, k1: u64) -> u64` computes SipHash-2-4 over `bytes` under the caller's 128-bit key and reads no process state. The same bytes under the same key give the same value across runs, versions, targets and machines. It uses 2-4 rounds, the count the SipHash paper specifies, so that it agrees with other languages' `siphash24`. The key is required because changing it changes every stored digest, and that belongs at the call site. `StableHash` is a namespace that is never constructed.

**`StableHash` is not a cryptographic hash.** SipHash is a fast keyed function, not collision-resistant, and unfit for signatures or for deduplication against an adversary. Cryptographic hashing belongs to `std.crypto`: SHA-256 and the other interoperability digests are in `std.crypto.sha2` ([crypto.md](crypto.md)). Its general hash for new designs is BLAKE3, which has not shipped yet ([deferred.md](../deferred.md)).

**There is no `xxh3`.** A fast digest for content addressing is better served by BLAKE3, which is in the same speed class and also collision-resistant. A third stable-hash option that resists neither flooding nor collisions would add a choice every user must get right, for no new capability.
