# Collections

## Sequence literals

The bare form `[1, 2, 3]` creates a `Vec` — growable, heap-allocated, pushed into, returned from functions:

```kara
let names = ["Alice", "Bob", "Charlie"];   // Vec[String]
let numbers = [1, 2, 3];                   // Vec[i64]
```

When you want a different collection, say so with the type the literal is expected to have; the same brackets build it. A `[k: v]` literal is a `Map`:

```kara
let xs: Array[i64, 3] = [1, 2, 3];  // Array[i64, 3] — fixed-size, stack-allocated
let s: Set[i64] = [1, 2, 3];        // Set[i64]
let m = ["a": 1, "b": 2];           // Map[String, i64]
```

An argument or a return value is expected to have its parameter's or the function's type, so the bare literal builds that collection there too. Where nothing says which collection, use a `from` constructor: `Set.from([1, 2, 3])`.

Older code writes the collection's name as a prefix (`Set[1, 2, 3]`, `Map["a": 1]`, `Array[0; 4]`). That spelling is deprecated: `karac check` warns on it and `karac fix` rewrites it to the forms above.

## Which collections need an import

The everyday collections are in the prelude, so a program uses them with no `import`: `Vec`, `Array`, `Slice`, `Map`, `Set`, `SortedMap`, `SortedSet`, `VecDeque`, `PriorityQueue` and `Entry`, along with `String` and `Str`.

```kara,run
fn main() {
    let mut queue: VecDeque[i64] = VecDeque.new();
    queue.push_back(1);
    let mut heap: PriorityQueue[i64] = PriorityQueue.new();
    heap.push(2);
    let sorted: SortedMap[String, i64] = ["b": 2, "a": 1];
    println(f"{queue.len()} {heap.len()} {sorted.len()}");   // 1 1 2
}
```

The specialised ones live in a `std` module and are imported first: `Arena` from `std.arena`, `Symbol` and `Interner` from `std.intern`, and the hasher types (`FxBuildHasher`, `SipHash13BuildHasher`) from `std.hash`. Using one without its import is an error that names the module, and `karac fix` adds the import. [Chapter 13](ch13-modules.md#the-prelude) lists the whole prelude.

## Vec

The growable array. The most common collection:

```kara
let mut numbers = Vec.new();
numbers.push(1);
numbers.push(2);
numbers.push(3);

// Or initialize with values:
let names = ["Alice", "Bob", "Charlie"];

for name in names {
    println(name);
}

println(names[0]);          // "Alice"
println(names.len());       // 3
```

### Capacity — when you know the size, reserve it

A `Vec.new()` starts empty and **grows by reallocation** as you push: capacity
goes `0 → 1 → 2 → 4 → 8 → …`, and each doubling copies every element it already
holds to a fresh, larger buffer. On allocation-bound code that builds a
bounded-size `Vec`, that grow chain is the dominant cost.

When you already know how many elements you'll add, reserve the space up front
with `Vec.with_capacity(n)`. It allocates once; the first `n` pushes land in the
reserved slots without a single reallocation:

```kara,uses=b-compute
let mut out = Vec.with_capacity(n + 1);   // one allocation, no grow chain
let mut i = 0;
while i < n {
    out.push(compute(i));
    i = i + 1;
}
```

`with_capacity` is only a *hint* — the `Vec` still grows if you exceed `n`, so an
imperfect estimate can never change your program's output, only its memory use.
Reach for it whenever you're **building a bounded-size collection in a hand-written
loop** and the bound is known before the loop starts.

The payoff is real: building a bounded `Vec` with `Vec.new()` + a `push` loop, then
switching that same loop to `Vec.with_capacity(n)`, roughly **halved** the build
time on an allocation-bound benchmark — the whole difference was the
grow-from-empty tax, not the work itself.

**You often don't have to write it, though.** Two things already handle the common
cases for you:

- A **simple counted push loop** — `while i < n { v.push(..) }` with a known bound
  and an unconditional push — is pre-sized automatically; the compiler reserves the
  trip count for you, so the hand-written form above is only needed when the count
  isn't a clean loop bound.
- The **`collect` idiom** doesn't need it either. `src.iter().map(..).collect()` and
  `src.iter().filter(..).collect()` build their result with a tight grow loop that
  has no per-element bounds check, so they already run within a hair of a
  hand-tuned `with_capacity` — reaching for a manual reservation there buys nothing
  (and can even cost you, since a fixed up-front allocation interacts worse with the
  cache when the source elements are large).

So the rule of thumb is narrow: **use `Vec.with_capacity` for a hand-written loop
whose element count you know but that isn't a plain counted `push`.** For counted
loops and for `collect`, write the natural code — it's already fast.

## Arrays

Fixed-size, stack-allocated. Size is part of the type — `Array[i64, 4]` and `Array[i64, 5]` are different types.

```kara
let scores = [0; 4];                     // Array[i64, 4] — four zeros via the repeat form

// A list literal builds an array where one is expected:
let data: Array[i64, 4] = [10, 40, 20, 30];

let mut buf: Array[u8, 256] = [0; 256];  // annotation propagates u8 into elements
buf[0] = 100;
buf[1] = 85;
```

## Map

Key-value pairs:

```kara
let mut ages = Map.new();
ages.insert("Alice", 30);
ages.insert("Bob", 25);

// Or initialize with values:
let scores = ["Alice": 10, "Bob": 7];

match ages.get("Alice") {
    Some(age) => println(f"Alice is {age}"),
    None => println("Not found"),
}
```

## Set

Unique values:

```kara
let mut seen = Set.new();
seen.insert("hello");
seen.insert("world");
seen.insert("hello");    // no effect, already present

// Or initialize with values:
let colors = Set.from(["red", "green", "blue"]);

println(seen.len());     // 2
```

## Tuples

Fixed-size, mixed-type groups:

```kara
let pair = (42, "hello");
let (number, text) = pair;

fn min_max(items: Vec[i64]) -> (i64, i64) {
    // return both at once
    (items.iter().min().unwrap(), items.iter().max().unwrap())   // min and max return Option: None for an empty Vec
}
```

## Nested collections — grids

Collections nest. The workhorse 2D structure is a `Vec[Vec[i64]]` — a vector of
rows, each a vector of cells. Build one by pushing row literals:

```kara,name=b-grid
let mut grid: Vec[Vec[i64]] = Vec.new();
grid.push([1, 2, 3]);
grid.push([4, 5, 6]);

println(grid.len());        // 2 — number of rows
println(grid[0].len());    // 3 — number of columns
println(grid[1][2]);       // 6 — row 1, column 2
```

`grid[i][j]` reads a cell; the same place assigns to one:

```kara,uses=b-grid
grid[0][1] = 20;           // mutate one cell in place
```

For a grid sized at runtime — the usual starting point for a dynamic-programming
table — fill it with zeros up front. `Vec.filled(n, value)` builds an `n`-element
vector, and nesting it gives an `r × c` grid:

```kara,uses=b-rows-cols
let mut dp: Vec[Vec[i64]] = Vec.filled(rows, Vec.filled(cols, 0));
```

Each row is an **independent** copy — writing `dp[0][0] = 9` leaves `dp[1][0]`
untouched. (Collections have value semantics; the inner `Vec.filled` is copied
into each slot, not shared.)

Traverse a grid by index. Borrow each row with `let row = ref g[i]`, then walk
its cells — exactly the shape the inner loop wants. The `ref` matters: `g[i]`
is a borrow of a row that the grid still owns, so binding it by value would
mean moving a row out of `g`, which a container has no way to represent.
Borrowing costs nothing and reads the row in place:

```kara
fn cell_sum(g: Vec[Vec[i64]]) -> i64 {
    let rows = g.len();
    let mut total = 0;
    let mut i = 0;
    while i < rows {
        let row = ref g[i];
        let cols = row.len();
        let mut j = 0;
        while j < cols {
            total = total + row[j];
            j = j + 1;
        }
        i = i + 1;
    }
    total
}
```

The bare parameter `g: Vec[Vec[i64]]` borrows the grid for reading, so the
caller keeps ownership. To mutate cells through a parameter, take `mut ref
Vec[Vec[i64]]` (see [Ownership](./ch12-ownership.md)).

Rows need not be the same length — a `Vec[Vec[i64]]` is naturally jagged, which
is what you want for adjacency lists and triangular tables.
