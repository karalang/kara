# Connection pools: `Pool`

`Pool[T, E]` keeps a bounded set of reusable values, usually connections to a database or another service, and lends them out one at a time. Opening a connection is slow and a server limits how many it accepts, so a program opens a few, reuses them, and waits when all are in use. Database drivers, HTTP clients and other resource pools build on it. The items are in `std.pool`, which a program imports. (The generational-handle allocator is a different type, `SlotMap[T]`; see [collections.md](collections.md).)

```kara
import std.pool.{Pool, PoolError};
import std.time.{Duration};

struct Conn { id: i64 }

enum ConnectError { Refused, AuthFailed }

fn connect() -> Result[Conn, ConnectError] { Ok(Conn { id: 1 }) }

fn main() {
    let pool: Pool[Conn, ConnectError] = Pool.new(connect, 8, 16);
    match pool.acquire(Duration.ms(500)) {
        Ok(conn) => println(f"using {conn.val.id}"),
        Err(PoolError.Timeout) => println("timed out"),
        Err(PoolError.Busy) => println("busy"),
        Err(PoolError.CreateFailed(e)) => println("could not connect"),
        Err(PoolError.PoolClosed) => println("shutting down"),
        Err(_) => println("could not acquire"), // `PoolError` is `#[non_exhaustive]`
    }
}
```

## Types

| Type | Meaning |
|---|---|
| `Pool[T, E]` | The pool of `T` values, made by a factory that fails with `E`. It has one owner and no `clone`; share it by reference. |
| `PooledConnection[T]` | One value lent out by the pool. Its field `val: T` is the value itself. Dropping it gives the value back. |
| `PoolError[E]` | Why `acquire` failed: `Timeout`, `Busy`, `PoolClosed` or `CreateFailed(E)`. When `E: Display` it implements `Display` and `Error`, so `?` converts it into `AnyError`; its text is `timed out waiting for a pooled value`, `too many callers already waiting`, `pool closed`, or `could not create a pooled value: ` and the factory's error. |

## `Pool[T, E]`

| Method | Signature | Notes |
|---|---|---|
| `new` | `fn new(create_fn: escaping Fn() -> Result[T, E] + CrossTask, max_connections: i64, max_waiters: i64) -> Pool[T, E]` | An empty pool. `create_fn` makes a value when the pool needs a new one; at most `max_connections` exist at once; at most `max_waiters` callers wait in `acquire` at once. `create_fn` may wait: it opens a connection or takes a lock (see [The factory may wait](#the-factory-may-wait)). |
| `acquire` | `fn acquire(ref self, timeout: Duration) -> Result[PooledConnection[T], PoolError[E]]` | Lends out a value. It reuses an idle one first; otherwise, below `max_connections`, it calls `create_fn`, and an `Err(e)` from it is `CreateFailed(e)`; otherwise it waits up to `timeout` for a value to come back, and fails with `Timeout`. When `max_waiters` callers are already waiting, it fails with `Busy` at once. While `create_fn` waits, `acquire` suspends the calling task. |
| `release` | `fn release(ref self, conn: own PooledConnection[T])` | Gives `conn` back now rather than when it drops. A value lent out by a different pool is dropped, not added to this one, and no longer counts toward its own pool's `max_connections`. |
| `with_health_check` | `fn with_health_check(own self, check: escaping Fn(T) -> bool + CrossTask) -> Pool[T, E]` | Registers a check that `acquire` runs on each idle value before reusing it, and returns the pool. A value that fails is dropped and no longer counts toward `max_connections`, and `acquire` makes a new one. Values `create_fn` has just made are not checked. The check's parameter borrows the value, so it cannot keep or consume it. Chain it off `new`: `Pool.new(connect, 8, 16).with_health_check(\|c\| c.ping())`. |
| `close` | `fn close(ref self)` | Shuts the pool down. Its idle values drop at once, each loan's value drops when it comes back, and every later `acquire` fails with `PoolClosed`. |

## The factory and the check cross tasks

A pool is there to be shared by the tasks that acquire from it, and whichever task acquires calls the factory or the health check. So both are `+ CrossTask` ([core semantics §6.3](../core-semantics.md#6-sharing-c7)): what a closure captures must be able to cross a task boundary, and `Pool.new` or `with_health_check` refuses one that captures a `shared` value with `E_NOT_CROSS_TASK`, even when the pool never meets a task. Capture a plain value the factory needs (a copy of a field, a configuration string), or keep shared state in a `sync` type with a `Mutex[T]` or `Atomic[T]` inside. A named function (`Pool.new(connect, 8, 16)`) captures nothing and is always accepted.

## The factory may wait

Opening a connection is where a pool waits, so `create_fn` may do anything a function may do while it waits: connect a `TcpStream`, take a `Mutex` lock, receive on a channel. `acquire` calls it as any call is made, so while the factory waits, `acquire` suspends the calling task and the other tasks run. The `timeout` bounds only the wait for a value to come back; it does not cut a factory short.

```kara
import std.pool.{Pool};
import std.net.{TcpStream, NetError};
import std.time.{Duration};

fn main() {
    let pool: Pool[TcpStream, NetError] = Pool.new(|| TcpStream.connect("127.0.0.1:5432"), 8, 16);
    match pool.acquire(Duration.ms(500)) {
        Ok(conn) => println("connected"),
        Err(e) => println(f"no connection: {e}"),
    }
}
```

The new value counts toward `max_connections` from the moment `acquire` decides to make it, so two callers cannot both pass the bound while their factories wait. When the factory fails, or the task is cancelled while the factory waits, the place is given back: the pool keeps nothing from the attempt.

## Giving values back

A `PooledConnection` goes back to its pool when it drops, so most code never calls `release`. A value goes back once per loan: calling `release` and then letting the same loan drop does not add a second idle value. `PooledConnection` is `#[must_use]`, because discarding the result of `acquire` gives the value straight back, unused.

When the `Pool` itself drops, its idle values drop. A loan that outlives its pool keeps its value until the loan drops, and the value drops then.

## Errors

`Timeout` means the caller waited the whole `timeout` and no value came back, which usually points at a slow backend or loans that are never given back. `Busy` means `max_waiters` callers were already waiting, so the caller was turned away without waiting: it is load shedding, the case a service answers with a 503. `PoolClosed` means `close` was called and the pool lends nothing more. `CreateFailed(e)` carries the error `create_fn` returned; the pool keeps nothing from the failed attempt, so the attempt does not count toward `max_connections`.

## Not yet implemented

- Waiting is between tasks. A full pool's `acquire` parks its task until a loan comes back or the timeout passes. Outside any task nothing can give a value back meanwhile, so it waits the whole timeout and fails with `Timeout`. The same happens to an `acquire` called through a function value inside a task, which cannot suspend yet (M4 item 4): it blocks the thread for the timeout.
