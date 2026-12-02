# Concurrency

This file specifies the concurrency APIs in `std.sync`: channels, `TaskGroup`, `Mutex` and atomics. The language side (`par {}`, `par for`, what may enter a task, which branches conflict, `sync` types, and what happens when a branch fails) is [design.md §13](../design.md#13-concurrency), with the rules in [core-semantics.md §9.5 and §11](../core-semantics.md#11-concurrency-c9).

Tasks start only in `par {}`, `par for` and `TaskGroup.spawn`. There is no free `spawn` function.

## Channels

```kara
import std.sync.{Receiver, Sender};

fn channel[T: CrossTask](cap: i64) -> (Sender[T], Receiver[T])
```

`channel` creates a bounded channel that holds at most `cap` messages, and returns its two ends: `Sender[T]` writes and `Receiver[T]` reads. `cap` must be at least 1; `channel(0)` is a compile error. For a one-shot notification, use capacity 1. `T` must be able to cross between tasks (`CrossTask`, [design.md §9](../design.md#crosstask)); in particular a view cannot go into a channel ([core-semantics.md §5.7](../core-semantics.md#5-references-and-views-c5)).

The element type comes from how the ends are used, or from an annotation, since calls take no type arguments:

```kara,uses=c-job
let (tx, rx): (Sender[Job], Receiver[Job]) = channel(64);
```

**Operations.**

```kara
import std.sync.{SendError, Sender};

impl[T: CrossTask] Sender[T] {
    fn send(self, value: own T) -> Result[(), SendError[T]] with sends(self) suspends
    fn try_send(self, value: own T) -> Result[(), SendError[T]] with sends(self)
    fn clone(self) -> Sender[T]
}

impl[T] Receiver[T] {
    fn recv(self) -> Option[T] with receives(self) suspends
    fn try_recv(self) -> Option[T] with receives(self)
}

enum SendError[T] {
    Full(T),     // the channel is at capacity (from try_send only)
    Closed(T),   // no Receiver remains
}
```

- `send` moves `value` into the channel, waiting while the channel is full. If no `Receiver` remains, it returns `Err(SendError.Closed(value))`, handing the value back.
- `recv` waits while the channel is empty and returns the next message. It returns `None` once every `Sender` has dropped and the buffered messages are drained.
- `try_send` never waits: it returns `Err(SendError.Full(value))` when the channel is full and `Err(SendError.Closed(value))` when no `Receiver` remains.
- `try_recv` never waits: it returns `None` when no message is available.
- `Receiver[T]` implements `IntoIterator` with item `T`, so `for msg in rx.into_iter() { ... }` receives until the channel is closed and drained.

Sending returns a `Result` instead of panicking because a panic ends the whole process ([core-semantics.md §10](../core-semantics.md#10-panics-and-errors-c8)), while a send to a departed receiver is an ordinary condition that the caller may want to handle; the error carries the unsent value so nothing is lost.

**Multiple senders.** `Sender[T]` implements `Clone`, and every clone sends into the same channel. `Receiver[T]` does not implement `Clone`.

**Closing.** The channel closes when the last `Sender` drops: `recv` then drains the buffered messages and returns `None`. When the `Receiver` drops, the messages still buffered drop with it, since nothing can receive them any more, and every later `send`, and any `send` waiting on a full channel, returns `Err(SendError.Closed(value))`.

**Effects.** `tx.send(v)` has `sends(tx)` and `rx.recv()` has `receives(rx)`, keyed by the channel value ([core-semantics.md §12](../core-semantics.md#12-effects-soundness-defaults-c10), item 5), so two channels are two resources. Clones of one `Sender` name the same channel. A function type, whose parameters have no names, writes `sends(Channel)` or `receives(Channel)`, which conflicts with every channel ([design.md](../design.md#value-rooted-resources)). Which `par` branches may use one channel together is [core-semantics.md §11.2](../core-semantics.md#11-concurrency-c9). `send` and `recv` also have `suspends`, because they may wait: a waiting call suspends its task, and the worker runs other tasks meanwhile ([core-semantics.md §11.8](../core-semantics.md#11-concurrency-c9)). A function that declares `blocks` may still call them, since `blocks` admits `suspends`. On `wasm_wasi`, where tasks run one at a time, a waiting `recv` yields to the other tasks; if no task can run, the program panics with a deadlock message ([design.md §16](../design.md#concurrency-across-targets)).

**Fan-in.** Two `par` branches that send on clones of one `Sender` conflict, because sends on one channel keep their order ([core-semantics.md §11.2](../core-semantics.md#11-concurrency-c9)). To fan in from concurrent producers, run each producer, with its own clone, as a `TaskGroup` task: tasks are not checked for effect conflicts, and their messages arrive in no fixed order ([`TaskGroup`](#taskgroup)). `par` stays deterministic.

**Moving the ends.** `Sender[T]` and `Receiver[T]` are ordinary owned values. They can be moved into tasks, passed to functions and returned.

**`select`.** A `select` waits on several channel operations at once and runs the first one that can complete ([core-semantics.md §11.11](../core-semantics.md#11-concurrency-c9)):

```kara,uses=c-select-values
select {
    msg = requests.recv()       => handle(msg),   // msg: Option[Job]
    r = results.send(done)      => log(r),        // r: Result[(), SendError[Report]]
    _ = after(Duration.ms(30))  => tick(),
    default                     => idle(),        // optional
}
```

- Each arm is `pattern = op => body`, where the op is `<receiver>.recv()`, `<sender>.send(value)` or `after(duration)`. The pattern binds the op's own result, as `let` does, so it must be irrefutable: write a name and `match` on it in the body.
- The channels, the values to send and the durations are evaluated once, in source order, when the `select` starts, and each `after` counts from then.
- When several arms are ready, the first in source order wins. The arm that runs is the only one whose operation happened: a send arm that loses still owns its value, which drops when the `select` ends.
- A closed channel makes its arm ready: `recv` gives `None` and `send` gives `Err(SendError.Closed(v))`.
- With no `default`, the `select` waits until an arm is ready. While it waits, the other tasks run. A `select` that nothing can ever make ready (no other task, no `after`) is a deadlock.
- The block's value is the chosen arm's value, and the bodies run outside the wait, so `break` and `continue` in a body mean the loop around the `select`.

**Timeouts.** `recv_timeout` and `send_timeout` behave as a two-arm `select` of the channel operation and `after(d)`:

```kara,fragment
impl[T] Receiver[T] {
    fn recv_timeout(self, d: Duration) -> Result[T, RecvTimeoutError] with receives(self) reads(Clock) suspends
}

impl[T: CrossTask] Sender[T] {
    fn send_timeout(self, value: own T, d: Duration) -> Result[(), SendTimeoutError[T]] with sends(self) reads(Clock) suspends
}

enum RecvTimeoutError {
    Closed,      // every Sender is gone and the channel is drained
    TimedOut,    // d passed first
}

enum SendTimeoutError[T] {
    Closed(T),   // no Receiver remains
    TimedOut(T), // d passed first
}
```

Both errors tell a closed channel from a timeout, and `send_timeout` hands the value back either way. `SendError`, `RecvTimeoutError` and `SendTimeoutError` implement `Display` and `Error`, so `?` converts them into `AnyError`; their text is `channel full`, `channel closed` or `timed out`. They take a `std.time` `Duration`, so a program that calls one imports it.

**Deferred.** Unbounded channels and fan-out or fan-in combinators come with the services track (M4a); see [deferred.md](../deferred.md#m4a-services).

```kara,uses=c-handle-request
import std.sync.{channel, Sender, Receiver, SendError};

enum Request { GoTo(i64), Stop }

fn producer(tx: own Sender[Request]) -> Result[(), SendError[Request]] {
    tx.send(Request.GoTo(5))?;
    tx.send(Request.GoTo(3))?;
    tx.send(Request.Stop)?;
    Ok(())
}   // tx drops here, which closes the channel

fn controller(rx: own Receiver[Request]) {
    for req in rx.into_iter() {   // ends once the channel is closed and drained
        handle(req);
    }
}

fn run() -> Result[(), SendError[Request]] {
    let (tx, rx) = channel(8);
    let (sent, _) = par { producer(tx), controller(rx) };
    sent
}
```

The two branches do not conflict: one only sends on the channel and the other only receives from it.

## `TaskGroup`

A `TaskGroup` runs a dynamic number of tasks, such as one per accepted connection, and joins them all when it drops.

```kara
import std.sync.{TaskGroup, TaskHandle};

impl TaskGroup {
    fn new(; limit: i64 = i64.MAX) -> TaskGroup
    fn spawn[T: CrossTask](self, f: own OnceFn() -> T) -> TaskHandle[T] with suspends
}

impl[T] TaskHandle[T] {
    fn join(own self) -> T with suspends
}
```

- **`new`** makes an empty group. `TaskGroup.new(limit: n)` lets at most `n` of its tasks run at once. Without `limit` the group is unbounded: the default, `i64.MAX`, is never reached.
- **`spawn`** starts `f` as a task that runs concurrently with the caller, and waits first while the group already runs `limit` tasks; that wait is its `suspends`, since a slot frees only when a sibling task finishes. Its receiver is a borrowed `self`, so the functions and tasks that spawn into a group, such as a server's request handlers, take it as an ordinary borrowed parameter; spawns on one group are synchronized. `f` is not escaping: its captures are inferred place by place, so a task may borrow from the enclosing scope, and the group holds those borrows until it drops. The borrowing rules, including what a task spawned from inside another task may capture, are [core-semantics.md §9.5](../core-semantics.md#9-closures).
- **Dropping a group joins every task it started**, so every task finishes before the scope that owns the group ends, and the drop waits as a join does (`suspends`).
- **`TaskHandle[T]`** owns its task's result and borrows nothing, so it may outlive its group. `join` waits for the task and returns its result; the wait suspends the caller's task (`suspends`). After the group has dropped, every task is done, and `join` returns the stored result at once. A result that is never joined drops with its handle, or with the group if the handle dropped first.
- **Tasks are not checked against each other for effect conflicts.** The borrow rules and `CrossTask` keep them from racing on memory, but two tasks may both print, or both write to one database, and their order is not fixed ([design.md §13](../design.md#taskgroup)). `par {}` and `par for` are the deterministic constructs.
- **Failure.** A task that returns `Err` does not affect its siblings; the error reaches whoever joins its handle. A panic in any task ends the process ([core-semantics.md §11.4](../core-semantics.md#11-concurrency-c9)), except in an isolating group (below).
- **Cancellation** ([core-semantics.md §11.9–§11.10](../core-semantics.md#11-concurrency-c9)):
  - `fn cancel(self)` cancels every unfinished task. A task suspended at a wait is torn down there at once, and the running task at the next wait it suspends in; a task past its last wait completes and keeps its result. A torn-down task leaves as by an error exit from every frame on its chain, innermost first: each frame's drops, `defer`s and `errdefer`s run (an `errdefer(e)` has no error to name, and is skipped), and the call it waited in is never made. The groups a cancelled task made are cancelled before it.
  - `fn with_deadline(own self, d: Duration) -> TaskGroup` cancels the group once `d` has passed.
  - `TaskHandle.try_join(own self) -> Result[T, TaskFailed]` returns `Err(TaskFailed.Cancelled)` for a cancelled task; plain `join` on one panics, since it has no value to return.
- **Function values that suspend.** A function or closure that suspends may be stored or passed as a function value (a field typed `Fn(Request) -> Response with suspends`, a closure an iterator adapter holds), and a call through the value suspends the calling task while it waits, as a direct call would. The call starts the function in a frame of its own on the heap. Handing such a function to a library method that calls it synchronously is refused by `karac check` (E0426), at the call: `Vec`'s `sort_by`, `sort_by_key`, `sorted_by`, `sorted_by_key`, `retain` and `from_fn`, `OnceCell` and `OnceLock`'s `get_or_init`, and a `Map` or `SortedMap` entry's `or_insert_with` and `and_modify` run the function to its end inside the call, where it cannot wait. Do the waiting outside the call: take the lock or receive the values first, collect what the function needs, then sort or filter with a function that does not wait. Library methods written in Kāra, such as `Option.map`, the iterator adapters, and `VecDeque` and `String`'s `retain`, run a function that suspends. Letting the others do so is [deferred](../deferred.md#full-hybrid-state-machine-transform-arbitrary-suspends-functions).
- **Isolating groups** ([core-semantics.md §11.12](../core-semantics.md#11-concurrency-c9)): `TaskGroup.isolating(; limit: i64 = i64.MAX) -> IsolatingGroup` contains its tasks' panics. It has `spawn`, `cancel` and `with_deadline`, and its tasks borrow as a `TaskGroup`'s do.
  - Its `spawn` returns `TaskHandle[Result[T, TaskFailed]]`: `Ok` of the task's value (a `return` or `?` in the task leaves with its own value, so in `Ok`), or `Err`. `TaskFailed` is `Panicked { message, location }` or `Cancelled`, so `join` on a cancelled task of the group returns `Err(Cancelled)` rather than panicking. It implements `Display` (`task panicked at <location>: <message>`, or `task cancelled`) and `Error`, so `join()?` and `try_join()?` convert into `AnyError`.
  - A task that panics is torn down as a cancelled task is: its drops, `defer`s and `errdefer`s run (an `errdefer(e)` is skipped), and the groups it made are cancelled. Nothing is printed; the handle carries the message and the place, `file:line:column`. The group's other tasks run on.
  - Only the group's own tasks are isolated. A panic in `main`, in an ordinary group's task or in a `par` branch, a task of an isolating group's task included, ends the process.
  - On every backend: the MIR interpreter, `karac run` and built binaries (M4 item 9, core-semantics §11.12). `spawn` takes a closure or a function value, as `TaskGroup.spawn` does.

An accept loop, one task per connection, at most 1000 at a time:

```kara,uses=c-handle-client
import std.net.{TcpStream};
import std.net.{TcpListener, NetError};
import std.sync.{TaskGroup};

fn serve(listener: TcpListener) -> Result[(), NetError] {
    let tasks = TaskGroup.new(limit: 1000);
    loop {
        let conn = listener.accept()?;
        tasks.spawn(|| handle_client(conn));   // waits while 1000 handlers run
    }
}   // on an accept error, tasks drops and joins every running handler
```

The closure moves `conn` into its task, because `handle_client` takes it `own`. The handle `spawn` returns is dropped at once, so each handler's result drops when the group joins it.

**Collecting every result.** Keep the handles and join them one by one. Every task runs to completion whatever the others return, so for tasks that return `Result` this collects every result and every error:

```kara,uses=c-fetch-page
import std.sync.{TaskGroup};

fn fetch_all(urls: Slice[String]) -> Vec[Result[Page, FetchError]] {
    let group = TaskGroup.new();
    let mut handles = Vec.new();
    for url in urls {
        handles.push(group.spawn(|| fetch(url)));
    }
    let mut results = Vec.new();
    for h in handles.into_iter() {
        results.push(h.join());
    }
    results
}
```

Each task borrows its `url` from `urls`, which outlives the group. For a collection known up front, `par for` gives the same `Vec` more simply ([design.md §13](../design.md#par-for)).

## `Mutex[T]`

```kara
import std.sync.{Mutex};

impl[T] Mutex[T] {
    fn new(value: own T) -> Mutex[T]
    fn lock(self) -> MutexGuard[T] with suspends
    fn try_lock(self) -> Option[MutexGuard[T]]
    fn into_inner(own self) -> T
}

struct MutexGuard[T] {
    pub value: mut ref T,
    // private: the mutex it releases when it drops
}
```

`lock` waits until no other task holds the mutex, then returns a guard. The guard's `value` field is a `mut ref` to the protected value, so access is written through it: `g.value.count += 1`. Method lookup does not pass through the guard ([design.md §9](../design.md#method-resolution)), so a method of the protected value is called as `g.value.m()`. The guard releases the mutex when it drops at the end of its scope ([core-semantics.md §7](../core-semantics.md#7-destruction-c6-supersedes-the-drop-judgment-0)):

```kara
import std.sync.{Mutex};

struct Totals { count: i64, sum: i64 }

sync struct Stats {
    name: String,
    totals: Mutex[Totals],
}

impl Stats {
    fn record(self, n: i64) {
        let g = self.totals.lock();
        g.value.count += 1;
        g.value.sum += n;
    }   // g drops here, releasing the lock
}
```

- **The guard is a view** of the mutex: it cannot outlive the mutex, and it cannot be stored in a field of a `shared`, `sync` or `frozen` type, a global or a channel ([core-semantics.md §5.7](../core-semantics.md#5-references-and-views-c5)).
- **`try_lock`** never waits: it returns the guard when no task holds the mutex, and `None` when one does, the task that calls it included. It is how a task that already holds one lock tries a second and backs off instead of waiting, as Rust's `Mutex::try_lock`, Go's `TryLock` and Java's `tryLock` do: `if let Some(right) = forks[r].try_lock() { .. }`, else drop the first guard and start again. It adds no effect (B-2026-11-19-30).
- **`into_inner`** consumes the mutex and returns its value, as Rust's does, once the tasks that shared it are done (after their group has dropped): `let totals = stats.into_inner();`. There is no poisoning, so it returns the value itself, not a `Result` (B-2026-11-15-35).
- **No poisoning.** A panic ends the process, so a lock is never left held by a failed task.
- **Effect-transparent.** Code run while holding the lock has its ordinary effects, counted as if there were no lock; `lock` itself adds only `suspends`: a lock that waits suspends its task. The effect system orders access to whole resources at compile time, and a `Mutex` orders access within one resource at run time.

A `sync` type holds its mutable state in `Mutex[T]` and `Atomic[T]` fields. Their methods take a borrowed `self`, so those fields are never written `mut` ([design.md §11](../design.md#sync-types)). A `Mutex` can also be used on its own.

## `Semaphore`

```kara
import std.sync.{Semaphore, SemaphoreError};

impl Semaphore {
    fn new(permits: i64) -> Semaphore
    fn acquire(ref self, timeout: i64) -> Result[(), SemaphoreError]
    fn release(ref self)
}

enum SemaphoreError { Timeout }
```

`Semaphore` and `SemaphoreError` are items of `std.sync`, so a program imports them (`import std.sync.{Semaphore, SemaphoreError};`) before it names them. A counting semaphore: `new` starts it with `permits` free (a negative count is 0). `acquire` takes a free permit. With none free, the task waits until another task's `release` frees one, or until `timeout` milliseconds have passed, when it returns `Err(SemaphoreError.Timeout)`. Outside a task no other task can release a permit, so an `acquire` on an exhausted semaphore there waits its whole timeout and fails. `release` frees a permit and wakes a waiting `acquire`. It is not capped at the starting count, so a semaphore made with `Semaphore.new(0)` signals between tasks, as Python's `threading.Semaphore` and POSIX `sem_post` do (B-2026-11-11-34):

```kara
import std.sync.{Semaphore};

sync struct FooBar {
    n: i64,
    foo_sem: Semaphore,   // Semaphore.new(1): foo goes first
    bar_sem: Semaphore,   // Semaphore.new(0): bar waits for foo's release
}

impl FooBar {
    fn foo(self, print_foo: Fn()) {
        for _ in 0..self.n {
            let _ = self.foo_sem.acquire(60000);
            print_foo();
            self.bar_sem.release();
        }
    }
}
```

The canonical bounded use is gating a fan-out: acquire before starting a piece of work and release when it ends, so no more than `permits` run at once.

## Atomics

`Atomic[T]` exists for `T` = `bool`, `i32`, `i64`, `u32` and `u64`:

```kara
import std.sync.{Atomic};

impl[T] Atomic[T] {
    fn new(value: T) -> Atomic[T]
    fn load(self) -> T
    fn store(self, value: T)
    fn swap(self, value: T) -> T
    fn compare_exchange(self, current: T, new: T) -> Result[T, T]
    fn fetch_add(self, n: T) -> T     // integer T only
    fn fetch_sub(self, n: T) -> T     // integer T only
    fn fetch_and(self, v: T) -> T     // integer T or bool
    fn fetch_or(self, v: T) -> T      // integer T or bool
    fn fetch_xor(self, v: T) -> T     // integer T or bool
}
```

- `load` reads the value and `store` replaces it.
- `swap` stores `value` and returns the previous value.
- `compare_exchange` stores `new` only if the value equals `current`. It returns `Ok(previous)` when it stored and `Err(actual)` when it did not.
- `fetch_add` and `fetch_sub` add or subtract `n` and return the previous value. They wrap on overflow, and never panic.
- `fetch_and`, `fetch_or` and `fetch_xor` replace the value with its bitwise `&`, `|` or `^` with `v` (logical on `bool`) and return the previous value: `Atomic.new(12).fetch_and(10)` returns `12` and leaves `8`.
- `Atomic.new(v)` takes `T` from `v`, or from where the atomic goes; `Atomic[u64].new(5)` names it at the call, as `Mutex[T].new(x)` does for a mutex and `Vec[T].new()` for a vector.

**Every operation is sequentially consistent**, as in Go: all tasks observe all atomic operations in one order, which agrees with each task's program order. There is no ordering argument. A trailing `MemoryOrdering` argument (`c.fetch_add(1, MemoryOrdering.SeqCst)`) is a deprecated form that is still accepted; `karac fix` deletes it, and deleting any ordering only strengthens it.

A counter in a `sync` type, and a signal flag:

```kara
import std.sync.{Atomic};

sync struct Metrics {
    requests: Atomic[u64],
    bytes: Atomic[u64],
}

impl Metrics {
    fn record(self, n: u64) {
        self.requests.fetch_add(1);
        self.bytes.fetch_add(n);
    }
}

fn publish(ready: Atomic[bool]) {
    ready.store(true);
}

fn is_ready(ready: Atomic[bool]) -> bool {
    ready.load()
}
```

A flag is for checking, not for waiting. A loop such as `while not ready.load() {}` never suspends, so its siblings are not guaranteed to run and it may never end ([core-semantics.md §11.1](../core-semantics.md#11-concurrency-c9)). To wait for another task, receive on a channel or join it.

**Atomics are effect-free.** Atomic operations contribute nothing to a function's effects. A function's effects come from the data the atomic guards, not from the atomic. Which task's operation comes first is not fixed ([design.md §13](../design.md#determinism-contract)); to order two updates across tasks, use a `Mutex` or a channel.

Fences and weaker orderings are part of the systems track ([deferred.md](../deferred.md#systems)). The fence intrinsic the standard library uses is its own: a program that calls `fence` is refused, `E_INTRINSIC_STDLIB_ONLY` ([design.md § Intrinsics](../design.md#intrinsics)).
