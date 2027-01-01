# Core types: `Option`, `Result`, `Ordering` and numbers

The types themselves are in [design.md §5](../design.md#5-types): what `Option[T]` and `Result[T, E]` are, the numeric types and their arithmetic. The operators `?` and `??` are in [design.md §6](../design.md#6-expressions-and-statements) and [design.md §10](../design.md#10-errors-and-panics), which also covers `Error` and `AnyError`. This file lists the methods.

Methods that can panic (`unwrap`, `expect`, `unwrap_err`) report the caller's source location ([design.md §10](../design.md#10-errors-and-panics)).

A method or operator that runs a trait on the value an `Option` or `Result` holds (`==`, the ordering operators, `clone()`, `cloned`, `unwrap_or_default`, `Display`) has the effects of that trait's impl for the held type ([collections.md](collections.md), Element traits).

## `Option[T]`

**Ordering.** Where `T` is ordered, `None` is less than every `Some(x)`, and two `Some`s compare by their values, so `sort()` puts `None` first. Where the types are comparable, `Ok(x)` is less than every `Err(e)`, and two `Ok`s or two `Err`s compare by their values. This is the order Rust, Haskell and OCaml give (review-thread ruling 2026-11-08; 0.8.1 and earlier put `None` last, B-2026-11-08-24).

| Method | Signature | Notes |
|---|---|---|
| `is_some` | `fn is_some(self) -> bool` | |
| `is_none` | `fn is_none(self) -> bool` | |
| `is_some_and` | `fn is_some_and(self, pred: own OnceFn(T) -> bool) -> bool` | `true` if `Some` and the value passes |
| `is_none_or` | `fn is_none_or(self, pred: own OnceFn(T) -> bool) -> bool` | `true` if `None`, or if `Some` and the value passes: `prev.is_none_or(\|p\| v > p)` |
| `unwrap` | `fn unwrap(own self) -> T` | Panics on `None` |
| `expect` | `fn expect(own self, msg: Str) -> T` | Panics on `None` with `msg` |
| `unwrap_or` | `fn unwrap_or(own self, default: own T) -> T` | Like `opt ?? default`, except that `default` is evaluated before the call; `??` evaluates its right side only on `None` |
| `unwrap_or_else` | `fn unwrap_or_else(own self, f: own OnceFn() -> T) -> T` | `f` runs only on `None` |
| `unwrap_or_default` | `fn unwrap_or_default(own self) -> T where T: Default` | |
| `map` | `fn map[U](own self, f: own OnceFn(own T) -> U) -> Option[U]` | |
| `map_or` | `fn map_or[U](own self, default: own U, f: own OnceFn(own T) -> U) -> U` | |
| `map_or_else` | `fn map_or_else[U](own self, default: own OnceFn() -> U, f: own OnceFn(own T) -> U) -> U` | `default` runs only on `None` |
| `and_then` | `fn and_then[U](own self, f: own OnceFn(own T) -> Option[U]) -> Option[U]` | |
| `and` | `fn and[U](own self, other: own Option[U]) -> Option[U]` | `None` if `self` is; otherwise `other`. `self`'s value drops |
| `or` | `fn or(own self, other: own Option[T]) -> Option[T]` | |
| `or_else` | `fn or_else(own self, f: own OnceFn() -> Option[T]) -> Option[T]` | |
| `filter` | `fn filter(own self, pred: own OnceFn(T) -> bool) -> Option[T]` | `None` unless the value passes |
| `ok_or` | `fn ok_or[E](own self, err: own E) -> Result[T, E]` | |
| `ok_or_else` | `fn ok_or_else[E](own self, f: own OnceFn() -> E) -> Result[T, E]` | `f` runs only on `None` |
| `zip` | `fn zip[U](own self, other: own Option[U]) -> Option[(T, U)]` | `Some` only if both are |
| `take` | `fn take(mut ref self) -> Option[T]` | Moves the value out and leaves `None` |
| `replace` | `fn replace(mut ref self, value: own T) -> Option[T]` | Stores `value` and returns the old contents |
| `get_or_insert` | `fn get_or_insert(mut ref self, value: own T) -> mut ref T` | Fills a `None` with `value`, then returns a reference to the value; `value` drops if `self` was `Some` |
| `get_or_insert_with` | `fn get_or_insert_with(mut ref self, f: own OnceFn() -> T) -> mut ref T` | Fills a `None` with `f()`, then returns a reference to the value |
| `as_ref` | `fn as_ref(self) -> Option[ref T]` | A view of the value, without moving it |
| `as_mut` | `fn as_mut(mut ref self) -> Option[mut ref T]` | A mutable view of the value, without moving it: `if let Some(x) = o.as_mut() { *x += 1; }` |
| `as_deref` | `fn as_deref(self) -> Option[Str]` on `Option[String]`, and `-> Option[Slice[T]]` on `Option[Vec[T]]` | A view of an owned string or vector, without moving or allocating: `req.header("X-Token").as_deref() == Some(TOKEN)` with `TOKEN: Str`. An `Option[String]` never compares with an `Option[Str]` directly, because comparison looks through each operand but not inside type arguments ([design.md](../design.md)). `karac fix` inserts `.as_deref()` on the owned side (review-thread ruling 2026-11-10, B-2026-11-09-97) |
| `cloned` | `fn cloned(own self) -> Option[T]` on `Option[ref T]`, `where T: Clone` | An owned copy of a viewed value: `m.get(k).cloned() ?? d` gives a default for a non-`Copy` value |
| `flatten` | `fn flatten(own self) -> Option[T]` on `Option[Option[T]]` | |
| `iter` | `fn iter(self) -> impl Iterator[Item = ref T]` | A view of the value as zero or one item: `opt.iter().count()` is 0 or 1 |
| `into_iter` | `fn into_iter(own self) -> impl Iterator[Item = T]` | The value, moved out, as zero or one item: `root.into_iter().collect()` is an empty or one-element `Vec`. From `impl[T] IntoIterator for Option[T]`, so an `Option` goes where an `IntoIterator` does |

An `Option` iterates as zero or one item, but it is not itself an iterator: `.flatten()` over `Option` items is refused, and its fix keeps the values with `.filter_map(|v| v)`, or `.flat_map(|o| o.into_iter())` reads the same (review-thread ruling 2026-11-18, B-2026-11-18-11, B-2026-11-16-40).

`is_ok` and `is_err` are `Result` methods. On an `Option` they are deprecated spellings of `is_some` and `is_none`: `karac check` warns and `karac fix` rewrites them. They become an error at the next minor release, as `vec!` and `mut` on a plain field do (review-thread ruling 2026-11-09, B-2026-11-09-21).

## `Result[T, E]`

| Method | Signature | Notes |
|---|---|---|
| `is_ok` | `fn is_ok(self) -> bool` | |
| `is_err` | `fn is_err(self) -> bool` | |
| `ok` | `fn ok(own self) -> Option[T]` | Drops an error |
| `err` | `fn err(own self) -> Option[E]` | Drops a value |
| `map` | `fn map[U](own self, f: own OnceFn(own T) -> U) -> Result[U, E]` | |
| `map_err` | `fn map_err[F](own self, f: own OnceFn(own E) -> F) -> Result[T, F]` | |
| `map_or` | `fn map_or[U](own self, default: own U, f: own OnceFn(own T) -> U) -> U` | |
| `map_or_else` | `fn map_or_else[U](own self, default: own OnceFn(own E) -> U, f: own OnceFn(own T) -> U) -> U` | `default` runs only on `Err`, given the error |
| `and_then` | `fn and_then[U](own self, f: own OnceFn(own T) -> Result[U, E]) -> Result[U, E]` | |
| `or_else` | `fn or_else[F](own self, f: own OnceFn(own E) -> Result[T, F]) -> Result[T, F]` | |
| `unwrap` | `fn unwrap(own self) -> T` | Panics on `Err` |
| `expect` | `fn expect(own self, msg: Str) -> T` | Panics on `Err` with `msg` |
| `unwrap_err` | `fn unwrap_err(own self) -> E` | Panics on `Ok` |
| `expect_err` | `fn expect_err(own self, msg: Str) -> E` | Panics on `Ok` with `msg` |
| `unwrap_or` | `fn unwrap_or(own self, default: own T) -> T` | |
| `unwrap_or_else` | `fn unwrap_or_else(own self, f: own OnceFn(own E) -> T) -> T` | |
| `unwrap_or_default` | `fn unwrap_or_default(own self) -> T where T: Default` | The error is dropped |

`.context(msg)`, which turns an error into an `AnyError` with a context message, is in [design.md §10](../design.md#error-and-anyerror).

## `Ordering`

`Ord.cmp` returns an `Ordering`: `Less`, `Equal` or `Greater` ([design.md §5](../design.md#5-types)). Besides the predicates `is_lt`, `is_le`, `is_gt`, `is_ge` and `is_eq`, it has three methods for building comparisons:

| Method | Signature | Notes |
|---|---|---|
| `reverse` | `fn reverse(self) -> Ordering` | Swaps `Less` and `Greater`, so a comparator ending in `.reverse()` sorts descending |
| `then` | `fn then(self, other: Ordering) -> Ordering` | `self` unless it is `Equal`, otherwise `other` |
| `then_with` | `fn then_with(self, f: Fn() -> Ordering) -> Ordering` | Like `then`, but calls `f` only when `self` is `Equal` |

To sort by two keys, compare by the first and chain the second with `then`. This sorts by score, highest first, and breaks ties by name:

```kara
struct Player { name: String, score: i64 }

let mut ps: Vec[Player] = [
    Player { name: "cleo", score: 7 },
    Player { name: "ana", score: 9 },
    Player { name: "bo", score: 7 },
];
ps.sort_by(|a, b| a.score.cmp(b.score).reverse().then(a.name.cmp(b.name)));
// ana 9, bo 7, cleo 7
```

Use `then_with` when the second key is costly to compute: `a.len().cmp(b.len()).then_with(|| expensive(a).cmp(expensive(b)))`.

### `min`, `max` and `clamp`

The prelude's free functions compare two or three values of one type and return one of them:

| Function | Signature | Notes |
|---|---|---|
| `min` | `fn min[T: PartialOrd](a: own T, b: own T) -> T` | `b` when `a > b`, otherwise `a` |
| `max` | `fn max[T: PartialOrd](a: own T, b: own T) -> T` | `b` when `a < b`, otherwise `a` |
| `clamp` | `fn clamp[T: Ord](value: own T, low: own T, high: own T) -> T` | `low` below it, `high` above it, otherwise `value`; `low` wins when `low > high` |

A tie returns the first argument, for `min` and `max` alike. An unordered pair also returns the first argument. Two floats follow IEEE 754 `minNum` and `maxNum`, as the methods `f64.min` and `f64.max` do: a NaN argument yields the other one, so `min(gap, 360.0 - gap)` and `gap.min(360.0 - gap)` agree, and `min(nan, 1.0)` is `1.0` (review-thread ruling 2026-11-25, B-2026-11-24-48). `0.0` and `-0.0` compare equal, so they are a tie: `max(-0.0, 0.0)` and `(-0.0).max(0.0)` are `-0.0`, and `0.0.min(-0.0)` is `0.0`. The function returns its first argument and the method returns `self`, on every backend and at every optimization level, so a lowering that leaves the sign of a zero to the target (LLVM's `minnum` and `maxnum`) does not meet this (review-thread ruling 2026-12-03, B-2026-12-03-27). `clamp` takes `Ord`, so on floats it is the method `x.clamp(lo, hi)`.

### `Reverse`

`std.cmp.Reverse[T]` reverses the order of one key inside a larger one, where a comparator cannot reach: a heap's item, or a `sort_by_key` / `max_by_key` key. It is declared `struct Reverse[T] { pub value: T }` and imported with `import std.cmp.Reverse;`.

`Reverse[T]` implements `PartialEq`, `Eq`, `PartialOrd` and `Ord` when `T` does, by `T`'s order reversed, and `Hash`, `Clone`, `Copy`, `Debug` and `Display` when `T` does. It is built and matched as a struct: `pq.push((Reverse { value: score }, name))`, `let (Reverse { value: s }, n) = pq.pop().unwrap();`, `v.sort_by_key(|p| (Reverse { value: p.score }, p.name.clone()))`. There is no other constructor. Kāra has no tuple structs, so Rust's `Reverse(x)` is written `Reverse { value: x }` and its `r.0` is `r.value`. `karac fix` makes those three rewrites, and `Reverse<T>` to `Reverse[T]`, keeping Rust's `use std::cmp::Reverse` as the import (review-thread ruling 2026-11-11, B-2026-11-10-41).

## Numbers

**Overflow method families.** Every integer type has four families of named arithmetic methods, for each of `add`, `sub`, `mul`, `div`, `rem`, `neg`, `shl`, `shr` and `pow`, with the same meaning as Rust's methods of those names. `saturating_` has only `add`, `sub`, `mul`, `div`, `pow` and, on signed types, `neg`, since a remainder or a shift has no bound to clamp to. Every other operand is of type `Self`, except a shift amount or a `pow` exponent, which is a `u32`. A zero divisor panics in every family but `checked_`, which gives `None`:

| Family | Returns | On overflow or out-of-range |
|---|---|---|
| `checked_add(y)`, `checked_div(y)`, `checked_pow(e)`, ... | `Option[Self]` | `None` |
| `wrapping_add(y)`, `wrapping_neg()`, ... | `Self` | Two's-complement wrap; a shift amount is taken modulo the bit width, so `x.wrapping_shl(n)` equals `x.wrapping_shl(n % bits)` |
| `saturating_add(y)`, ... | `Self` | Clamps to the type's minimum or maximum |
| `overflowing_add(y)`, ... | `(Self, bool)` | The wrapped result and whether it overflowed; a shift overflows when its amount is at least the bit width |

**Absolute value.** As Rust's, on the signed integer types only: `checked_abs()`, `wrapping_abs()`, `saturating_abs()` and `overflowing_abs()` are the four families above for `abs`, whose one overflow is `MIN`. So `i8.MIN.checked_abs()` is `None`, `wrapping_abs()` gives `MIN` back, `saturating_abs()` gives `MAX`, and `overflowing_abs()` gives `(MIN, true)`. `x.unsigned_abs()` is the magnitude in the unsigned type of the same width, which never overflows (`i8.MIN.unsigned_abs() == 128u8`). (B-2026-11-25-47.)

**Bit counts.** `count_ones()`, `count_zeros()`, `leading_zeros()`, `trailing_zeros()`, `leading_ones()` and `trailing_ones()` exist on every integer type and return `i64`, as every count does in Kāra ([design.md §5](../design.md#5-types)), not Rust's `u32`. So `x.count_ones() == k` and `total += x.count_ones()` need no cast with `k` and `total` of type `i64`. A shift amount or a `pow` exponent stays `u32` (above). (Review-thread ruling 2026-10-30, B-2026-10-29-19.) Each integer type's width is `<int>.BITS`, an `i64` for the same reason (`i32.BITS == 32`, `usize.BITS` 32 on wasm32), so `i32.BITS - x.leading_zeros()` is the length of `x` in bits. (B-2026-11-18-9.)

**Byte order.** As Rust's: `x.to_ne_bytes()`, `x.to_le_bytes()` and `x.to_be_bytes()` give an integer's bytes as an `Array[u8, N]`, `N` its byte width, in native, little-endian or big-endian order, and `<int>.from_ne_bytes(b)`, `from_le_bytes(b)` and `from_be_bytes(b)` read one back from an `Array[u8, N]` of that width. A wire format names its order: a SOCKS5 or IP port is `port.to_be_bytes()` and `u16.from_be_bytes([hi, lo])`. (B-2026-11-10-45.)

**Euclidean division and distance.** As Rust's, on every integer type: `x.div_euclid(n)` is the quotient rounded so that the remainder is never negative, and `x.rem_euclid(n)` is that remainder, in `0..|n|` (`(-7).rem_euclid(3) == 2`, `(-7).div_euclid(3) == -3`). On an unsigned type they are `/` and `%`. Both are `Self` and panic as `/` and `%` do: on a zero divisor, and `div_euclid` on `MIN.div_euclid(-1)`, whose `rem_euclid` is 0. `f32` and `f64` have both too, `rem_euclid` in `[0, |n|)`. `x.div_ceil(n)` is the quotient rounded up, toward positive infinity, on every integer type, as Rust's (stable there on the unsigned types): `7.div_ceil(2) == 4`, `(-7).div_ceil(2) == -3`, `(-7).div_ceil(-2) == 4`. It is `Self`, panics as `/` does, and has no float form, where `(x / n).ceil()` is the spelling. (B-2026-11-21-56.) `x.abs_diff(y)` is the distance `|x - y|` without overflow, in the unsigned type of the same width (`i8` gives `u8`). (B-2026-11-13-5.)

**Greatest common divisor.** `x.gcd(y)` (B-2026-12-21-3) on every integer type takes a second value of the same type and returns the non-negative greatest common divisor in `Self`. Signs do not affect the result, `gcd(0, 0)` is 0, and a signed result outside the type's range panics with integer overflow (for example, `i8.MIN.gcd(0)`); `i8.MIN.gcd(1)` is 1. Unsigned results always fit. `x.lcm(y)` is the non-negative least common multiple (`lcm(0, y)` is 0, overflow panics) and `x.is_coprime(y)` tests whether the mathematical gcd is 1, even when the gcd itself would not fit in `Self` (B-2026-12-25-10).

**Binomial coefficient.** `n.comb(k)` (B-2026-12-25-10) on every integer type returns the binomial coefficient in `Self`. Negative signed `n` or `k`, or `k > n`, returns zero; `n.comb(0)` is one for non-negative `n`. An unrepresentable result panics with integer overflow.

**Fraction.** `Fraction.new(num, den)` (B-2026-12-25-10) normalizes sign to numerator, reduces by gcd, denominator positive; zero denominator or unrepresentable i64 result panics.

**Divisors.** `n.divisors()` on `i64` (B-2026-12-25-10) returns the positive divisors of `n` as a `Vec[i64]` in ascending order. A negative `n` gives the divisors of its absolute value; `0.divisors()` is empty, since every integer divides zero. `i64.MIN.divisors()` panics with integer overflow, because its largest divisor 2^63 does not fit an `i64`. The candidate scan takes O(sqrt(abs(n))) time and O(number of divisors) storage.

**Bitmask iteration.** `mask.bits()` on `i64` (B-2026-12-25-12) lazily yields the indices of the set bits, ascending: `10.bits()` collects to `[1, 3]` and `0.bits()` is empty. `mask.submasks()` lazily yields every submask, descending from `mask` to `0`: `5.submasks()` collects to `[5, 4, 1, 0]` and `0.submasks()` to `[0]`. There are `2^mask.count_ones()` submasks, so taking a few from a wide mask costs only those. A mask is read as its 64-bit pattern, so a negative value has its high bits set: `(-1).bits().count()` is 64 and `i64.MIN.bits()` collects to `[63]`. Submask order is descending by that unsigned pattern, so a negative mask's submasks read as negative `i64` values until the high bit clears: `(i64.MIN + 1).submasks()` collects to `[i64.MIN + 1, i64.MIN, 1, 0]`.

**Modular inverse.** `a.mod_inverse(m)` (B-2026-12-25-10) on every integer type returns the inverse of `a` modulo positive `m` in `[0,m)` in `Self`. Negative signed bases are reduced modulo `m`. A zero or negative modulus, or a non-coprime base and modulus, panics with integer overflow. Modulus one returns zero. This is not a constant-time cryptographic operation.

**Modular exponentiation.** `x.pow_mod(exponent, modulus)` (B-2026-12-24-11) on every integer type takes a `u64` exponent and a strictly positive modulus of type `Self`. It returns the non-negative remainder of `x` raised to `exponent`, in `Self`, without overflowing the intermediate products. Negative signed bases are reduced modulo the positive modulus. An exponent of zero gives `1 % modulus` (including `0.pow_mod(0, m)`); a modulus of one gives zero. A zero or negative modulus panics. The exponent is unsigned, so negative exponents and modular inverses are not part of this operation. This is not a constant-time cryptographic operation.

**Integer square root.** As Rust's: `x.isqrt()` is the floor of the square root of `x`, of `x`'s type (`10.isqrt() == 3`), on every integer type up to 64 bits; a negative signed value panics. A 128-bit `isqrt` is refused for now. (B-2026-11-20-44.)

**Integer logarithms.** As Rust's, on every integer type: `x.ilog2()`, `x.ilog10()` and `x.ilog(base)` are the floor of the logarithm, the number of times `x` divides by the base before the quotient falls below it (`1000.ilog10() == 3`, `999.ilog10() == 2`), so `x.ilog10() + 1` is the count of `x`'s decimal digits. Each returns `i64`, as every count does (the bit counts above), not Rust's `u32`. The base is `x`'s type. A value not positive panics (`argument of integer logarithm must be positive`), and so does a base below 2 (`base of integer logarithm must be at least 2`); `checked_ilog2()`, `checked_ilog10()` and `checked_ilog(base)` give an `Option[i64]`, `None` in those cases instead. (B-2026-11-21-58.) `x.bit_length()` is the bits to write `|x|` in binary: `0` for `0`, `1` for `1` and `-1`, `8` for `255`, `9` for `256` (B-2026-12-24-9).

What the plain operators do on overflow, and the other numeric rules, are in [design.md §5](../design.md#numeric-semantics).

**Char repeat.** `c.repeat(n) -> String` is the char repeated `n` times; `n <= 0` gives the empty string, matching `String.repeat`.

**Char digits.** As Rust's: `c.to_digit(radix) -> Option[u32]` is the digit `c` stands for below the radix, `c.is_digit(radix) -> bool` whether it stands for one, and `char.from_digit(num: u32, radix: u32) -> Option[char]` the inverse, `0`..`9` then `a`..`z` for a `num` below the radix and `None` from the radix up. A radix outside 2..=36 panics in all three.

**ASCII case.** As Rust's: `a.eq_ignore_ascii_case(b) -> bool` on two `char`s or two `u8`s is whether they are equal once each is put in ASCII lower case, so `'a'` and `'A'` are, and `'é'` and `'É'` are not. Rust takes `&Self`; the scalar is passed here. `b.to_ascii_lowercase()` and `b.to_ascii_uppercase()` map a `u8` as they map a `char`, and return a `u8`.

**Unicode case of a `char`.** `c.to_uppercase()` and `c.to_lowercase()` return a `char`, not Rust's iterator. The full Unicode case mapping applies when it gives exactly one scalar (`'é'.to_uppercase() == 'É'`, `'Σ'.to_lowercase() == 'σ'`). A scalar whose mapping expands to more than one is returned unchanged: `'ß'.to_uppercase()` is `'ß'` and `'İ'.to_lowercase()` is `'İ'`. `String.to_uppercase()` and `String.to_lowercase()` apply the full mapping, expansions included, so `"ß".to_uppercase() == "SS"`. (B-2026-08-12-25.)

**Float methods.** `f32` and `f64` have these methods, each returning `Self` unless noted. Kāra's power method is `pow`, not Rust's `powf`.

| Group | Methods |
|---|---|
| Rounding | `floor()`, `ceil()`, `round()`, `trunc()`, `fract()` |
| Sign and size | `abs()`, `signum()`, `copysign(y)`, `min(y)`, `max(y)`, `clamp(lo, hi)`, `recip()` |
| Euclidean division | `div_euclid(y)`, `rem_euclid(y)` (above) |
| Powers and roots | `pow(y)`, `powi(n: i32)`, `sqrt()`, `cbrt()`, `hypot(y)` |
| Exponentials and logarithms | `exp()`, `exp2()`, `exp_m1()`, `ln()`, `ln_1p()`, `log2()`, `log10()` |
| Trigonometry | `sin()`, `cos()`, `tan()`, `asin()`, `acos()`, `atan()`, `atan2(x)`, `sinh()`, `cosh()`, `tanh()`, `asinh()`, `acosh()`, `atanh()`, `to_degrees()`, `to_radians()` |
| Bits and text | `to_bits()` (the `u64` pattern of the value as an `f64`, at both widths), `to_bits32()` (the `u32` pattern of the value rounded to `f32`), `to_string()`. The inverses are the integer methods `bits_as_f64()` and `bits_as_f32()` |

**Float to integer.** There are two forms ([design.md §5](../design.md#float-to-integer-conversion)):
- `f as iN` saturates: an out-of-range value gives the nearest end of the range, and NaN gives 0.
- `iN.checked_from(f: f64) -> Option[iN]` returns `None` for NaN or an out-of-range value, and otherwise `Some` of the value truncated toward zero. It exists on every integer type; an `f32` argument widens to `f64` losslessly.

**`total_cmp`.** `f32` and `f64` have `fn total_cmp(self, other: Self) -> Ordering`, called as `x.total_cmp(y)` or passed as `f64.total_cmp`. It is IEEE 754 `totalOrder` with NaN canonicalized as `F64` does it ([design.md §5](../design.md#5-types)): every NaN equals every other NaN and sorts after every other value, whatever its sign and payload, so `(-NaN).total_cmp(-inf)` is `Greater`. Raw `totalOrder` would let a NaN's sign decide the order, and that sign differs between a runtime and a constant-folded `z / z`. It orders every value, NaN included, so it can sort floats directly:

```kara
let mut w: Vec[f64] = [2.5, -1.0, 0.25];
w.sort_by(f64.total_cmp);
```

For floats as `Map` keys or in `Ord` contexts, use the total-order types `F32` and `F64` ([design.md §5](../design.md#5-types)).

### Parsing

Each integer and float type has `fn parse(s: Str) -> Result[Self, ParseError]`. It is called on the target type, since calls take no type arguments:

```kara,uses=l-line
match i64.parse(line.trim()) {
    Ok(n) => println(f"You guessed {n}"),
    Err(e) => println(f"not a number: {e}"),
}
```

`.ok()` turns the result into an `Option` when the error is not needed.

`parse` ignores whitespace before and after the number, so `i64.parse(" 5\n")` is `Ok(5)` and a line read with its newline parses as it is. A sign may come only first: `"+5"` parses, `"-"` and `"1-2"` fail with `InvalidDigit`, and a negative number for an unsigned type fails with `Underflow`. A minus zero is zero, not negative: `u8.parse("-0")` is `Ok(0)`, as `i64.parse("-0")` is (review-thread ruling 2026-11-16).

A float `parse` also accepts the special values `inf`, `infinity` and `nan` in any letter case and with an optional sign, so `"NaN"`, `"-inf"` and `"+Infinity"` parse; a sign on `nan` is accepted and does not change the result (B-2026-11-16-325).

Every `parse` returns the one error type, a prelude enum:

```kara
enum ParseError {
    Empty,          // the input is empty
    InvalidDigit,   // the input holds a character that cannot appear in a number of this type
    Overflow,       // the value is above the type's maximum
    Underflow,      // the value is below the type's minimum
    Invalid,        // any other malformed input (a float's answer; an integer reports InvalidDigit)
}
```

`ParseError` implements `Error` and `Display`. So `?` converts it into `AnyError` ([design.md §10](../design.md#error-and-anyerror)), and into the caller's own error type through a `From` impl.

### Printing

`Display` for `f32` and `f64` prints the shortest digits that read back as the same value, so float output round-trips:
- **Always a `.` or an exponent**, so a float never reads as an integer: `println(1.0)` prints `1.0`, `println(0.1)` prints `0.1`, and `println([1.0, 2.5])` prints `[1.0, 2.5]`.
- **Exponent form when the decimal exponent is below −4 or at least 16**, as Python's `repr` does: `1e16` prints `1e+16`, and `0.00001` prints `1e-05`. Otherwise plain decimal: `0.0001` prints `0.0001`.
- **A tie goes to the even last digit**, as Python's `repr` does. When two equally short decimals both read back and are equally near the value, the one whose last digit is even is printed: `-75455689800034.625` prints `-75455689800034.62`, not `.63`. Ties occur only where the value has few fraction bits (B-2026-10-23-4, decided 2026-10-26).
- **The special values** print `NaN`, `inf` and `-inf`.

`to_string()` and f-string interpolation use the same rendering.
