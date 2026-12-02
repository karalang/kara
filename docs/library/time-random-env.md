# Time, randomness and the environment

Every source of nondeterminism enters a Kāra program through a named resource: `Clock`, `RandomSource` or `Env`. The principle, how these effects are inferred, and why observability (logging, tracing) is transparent to them are in [design.md §12](../design.md#nondeterminism-resources). This file lists the APIs that read and write these resources.

A private function that calls any of them infers the effect with no annotation; a `pub` function declares it, so its callers can see from the signature that it is nondeterministic.

## `Clock`

In `std.time`:

| Function | Effects | Returns |
|---|---|---|
| `Instant.now()` | `reads(Clock)` | An `Instant`: a reading of the monotonic clock, which never goes backwards |
| `Clock.now()` | `reads(Clock)` | An `i64`: whole seconds since the Unix epoch, read from the wall clock, so it can jump when the system clock is set. It is for protocols that count epoch seconds, such as a JWT `exp` claim |
| `SystemTime.now()` | `reads(Clock)` | A `SystemTime`: the current wall-clock time |
| `sleep(d: Duration)` | `suspends reads(Clock)` | Nothing; parks the calling task for `d`. It suspends, so its thread runs other tasks meanwhile |

`timeout(d: Duration, f: OnceFn() -> T + CrossTask) -> Result[T, TimedOut]` (`suspends reads(Clock)`) runs `f` as a task and returns its value, or cancels it once `d` has passed and returns `Err(TimedOut {})`; the task's drops and `defer`s run at the wait it was cancelled in, before `timeout` returns ([core-semantics.md §11.10](../core-semantics.md#11-concurrency-c9)). `TimedOut` is a unit struct, so it is built and matched as `TimedOut {}`; it implements `Display` (`timed out`) and `Error`, so `timeout(d, f)?` converts into `AnyError`.

Never measure elapsed time with `Clock.now()`: a wall-clock reading can jump, and whole seconds are too coarse. Use `Instant.now()`.

All time sources are one resource, `Clock`: wall and monotonic time differ in the API, not in conflict analysis, and two calls that both read `Clock` do not conflict.

**`Instant`** is a point on the monotonic clock, for measuring elapsed time:
- `later - earlier` is the `Duration` between two instants;
- `i + d` is the `Instant` a `Duration` `d` after `i`;
- instants compare with `==`, `<` and the other comparison operators;
- `i.elapsed()` is the `Duration` from `i` to now. It reads the clock, so it has `reads(Clock)`.

**`SystemTime`** is wall-clock time, which can jump when the system clock is set. `t.since_epoch()` is the `Duration` since the Unix epoch. Use `Instant` to measure how long something takes.

`Duration` is a span of time:

```kara,fragment
impl Duration {
    fn secs(secs: i64) -> Duration
    fn ms(ms: i64) -> Duration
    fn us(us: i64) -> Duration
    fn ns(ns: i64) -> Duration
    fn as_secs(self) -> i64
    fn as_ms(self) -> i64
    fn as_us(self) -> i64
    fn as_ns(self) -> i64
}
```

A `Duration` holds nanoseconds. Two of them add and subtract (`a + b`, `a - b`, which is negative when `b` is longer), and one scales by an `i64` (`d * 2`, `d / 4`, rounded toward zero). Each operator has its compound assignment (`total += d`). Two spans compare with `==`, `<` and the other comparison operators, by their nanoseconds. Each `as_` reader gives the whole units in the span, rounded toward zero, so `Duration.us(1500).as_ms()` is `1`. A span is an `i64` count of nanoseconds, about ±292 years. A constructor, an operator or a compound assignment whose result leaves that range panics, as integer arithmetic does (`Duration.secs(9223372037)`, `Duration.ns(i64.MAX) + Duration.ns(1)`), and `d / 0` panics. Nothing saturates, and there are no `checked_*` forms yet (review-thread ruling 2026-11-16). `sleep(d)` pauses for `d`, to the nanosecond. A `Duration` is `Display`, in Go's `time.Duration` format: under a second the largest of `ns`, `µs` and `ms` with a whole part (`999ns`, `1.5µs`, `250ms`), from a second up hours, minutes and seconds with the leading zero units left out (`1.5s`, `1m30s`, `2h0m0s`); the fraction has no trailing zeros, a negative span starts with `-`, and zero is `0s`. So `println(f"took {t.elapsed()}")` needs no `as_ms()`.

```kara
import std.time.{Duration, Instant, sleep};

fn backoff(attempt: i64) {
    sleep(Duration.ms(100 * attempt));
}

fn timed(work: Fn()) -> Duration {
    let start = Instant.now();
    work();
    start.elapsed()
}
```

## `RandomSource`

| Function | Effects | Returns |
|---|---|---|
| `random.next_u64()` | `writes(RandomSource)` | 64 random bits |
| `uuid.v4()` | `writes(RandomSource)` | A random (version 4) UUID, as a `String` in its 36-character lowercase form (`xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx`) |

The functions are reached through their modules: `import std.random;` then `random.next_u64()`, and `import std.uuid;` then `uuid.v4()` (or import the function itself, `import std.random.{next_u64};`). A call spelled with its full `std.` path is refused.

A draw advances the source, so it writes `RandomSource`: two draws keep their order, and two `par` branches that both draw conflict, which is a compile error. Cryptographic nonces draw too. A pseudo-random generator seeded from a constant does not touch `RandomSource`: it is deterministic, and its state is an ordinary value passed as an argument.

## `Env`

`Env` is the process environment: environment variables, command-line arguments, the working directory, and anything else the OS hands the process at startup or on request. It is reached through the prelude alias `env`.

```kara
fn env.args() -> Vec[String] with reads(Env)
fn env.var(name: Str) -> Result[String, VarError] with reads(Env)
fn env.set(name: Str, value: Str) with writes(Env)
fn env.temp_dir() -> String with reads(Env)
```

`env.args()` returns the command-line arguments, the program name first. `env.set(name, value)` sets a variable for the rest of the process and for the children it starts. A `name` that is empty or contains `=` or NUL, or a `value` that contains NUL, can name no variable: `env.set` panics with `env.set: invalid variable name or value`, as any other panic does (B-2026-11-17-59). An argument that is not valid UTF-8 reaches `env.args()` with each invalid sequence replaced by U+FFFD, under `karac run` as in a built program (B-2026-11-17-60). `env.var(name)` returns `Err(VarError.NotPresent)` when the variable is unset and `Err(VarError.NotUnicode)` when its value is not valid UTF-8. `VarError` and its conversion into `IoError` are in [io.md](io.md#errors).

`env.temp_dir()` is the directory for temporary files: the value of `TMPDIR` when it is set and not empty, otherwise the platform's default, `/tmp` on Unix and what `GetTempPath` returns on Windows. On `wasm_wasi` it is `TMPDIR` when the host passes it and `/tmp` otherwise, whether or not the host has opened a directory there. It does not check that the directory exists or can be written, and a `TMPDIR` that is not valid UTF-8 reads with each invalid sequence replaced by U+FFFD. A test that needs a directory of its own joins a name to it, with the process's id from [`process.id()`](io.md#processes) when parallel runs must not collide (B-2026-11-27-100):

```kara
fn scratch(name: Str) -> String with reads(Env) {
    f"{env.temp_dir()}/{name}-{process.id()}"
}
```

```kara
fn port() -> i64 {
    match env.var("PORT") {
        Ok(s) => i64.parse(s).unwrap_or(8080),
        Err(_) => 8080,
    }
}
```

## Testing with fixed values

`Env`, `Clock` and `RandomSource` are program-rooted resources ([core-semantics §14.7](../core-semantics.md)). Each has a default provider that asks the operating system, and a program replaces it for the extent of a call with `with_provider`. The replacement implements the resource's provider trait, whose methods are the resource's own (`std.time`, `std.random` and `env` are written on them):

```kara
trait EnvProvider {
    fn args(ref self) -> Vec[String]
    fn var(ref self, name: Str) -> Result[String, VarError]
    fn set(mut ref self, name: Str, value: Str)
    fn temp_dir(ref self) -> String
}

trait ClockProvider {
    fn now(ref self) -> i64            // whole seconds since the Unix epoch
    fn monotonic_ns(ref self) -> i64   // from an origin fixed for the process
    fn wall_ns(ref self) -> i64        // since the Unix epoch; may jump
}

trait RandomProvider {
    fn next_u64(mut ref self) -> u64
}
```

Every method has a default body that panics, naming the resource and the method (`Env.var called on a provider that does not implement it`). So a fake states only the methods it uses, a test never reaches the real environment, clock or random source by accident, and a method added to a trait later breaks no existing fake.

A `ClockProvider` fake implements the methods the code under test reaches: `Instant.now()` reads `monotonic_ns`, `SystemTime.now()` reads `wall_ns`, and `Clock.now()` reads `now`. Nothing keeps the three consistent with each other in a fake. That is acceptable, because a method the fake leaves out panics rather than answering.

```kara
import std.env.{EnvProvider};

struct FakeEnv {}

impl EnvProvider for FakeEnv {
    fn args(ref self) -> Vec[String] { ["prog", "--verbose"] }
}

fn main() {
    with_provider[Env](FakeEnv {}, || {
        println(env.args().len());   // 2
    });
}
```

Inside the closure every call on `Env`, including those in the functions it calls, uses the fake, which cannot leave the call. The library declares the defaults as `effect resource Env: EnvProvider = OsEnv {};`, `effect resource Clock: ClockProvider = OsClock {};` and `effect resource RandomSource: RandomProvider = OsRandom {};`. The standard streams are overridden the same way ([io.md](io.md#standard-streams)).
