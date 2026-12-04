# Input and output

**File I/O blocks, and socket waits suspend** ([core semantics §11.8](../core-semantics.md)). A file read or write holds the worker it runs on until it completes, so it has `blocks`. The socket, TLS and WebSocket waits (`accept`, `connect`, `read`, `write`, UDP `send` and `recv`), the HTTP client's requests and the process waits (`Command.status` and `output`, `Child.wait` and `wait_with_output`, a read of a child's output pipe and a write to its stdin, directly or through a `BufReader` or `BufWriter`) have `suspends` instead: a call that would wait suspends its task, and the program's other tasks run until it can go on. Binding a listener, `shutdown_write` and a UDP `connect` wait on no peer, so they have neither verb; a server, which binds and then accepts, has `suspends`. A function that declares `blocks` may call a `suspends` callee, since `blocks` admits `suspends`.

**Effects.** Each function lists its effects ([design.md §12](../design.md#resources)):
- **`FileSystem` and `Network` are capabilities**, not conflict keys: `reads(FileSystem)` means "may read files" and `sends(Network)` "may use the network". Path-taking functions such as `fs.write(path, content)` carry `writes(FileSystem)` (and `blocks`, like all I/O) and do not conflict with each other, so two `par` branches that write the same path by name are not detected.
- **An open file or connection is keyed by its value**: `f.write(buf)` has `writes(f)` and `conn.read(mut buf)` has `receives(conn)`. Operations on two different files or connections do not conflict, and conflicting operations on the same one do ([core-semantics.md §12](../core-semantics.md#12-effects-soundness-defaults-c10), item 5).
- **The standard streams** are the resources `Stdin`, `Stdout` and `Stderr`.

## Standard streams

The streams are reached through the prelude aliases `stdin`, `stdout` and `stderr`, which resolve to the resources `Stdin`, `Stdout` and `Stderr`. A local binding with the same name shadows an alias. There is no `io` module: the functions live on the aliases.

```kara
// stdin
fn stdin.read_line() -> Result[String, IoError] with writes(Stdin) blocks
fn stdin.read_to_string() -> Result[String, IoError] with writes(Stdin) blocks
fn stdin.lines() -> StdinLines with writes(Stdin) blocks

// stdout and stderr
fn stdout.print(s: Str) with writes(Stdout)
fn stdout.println(s: Str) with writes(Stdout)
fn stdout.flush() with writes(Stdout)
fn stderr.print(s: Str) with writes(Stderr)
fn stderr.println(s: Str) with writes(Stderr)
fn stderr.flush() with writes(Stderr)
```

`stdin.read_line()` returns the next line with its `\n`, or the last line without one when the input does not end in a newline; at the end of input it returns `Ok` of an empty string. `stdin.lines()` returns an iterator over the remaining lines of standard input, each a `Result[String, IoError]` without its `\n` or `\r\n`, and it ends at the end of input or after the first `Err` it yields, as `BufReader.lines()` does; a later `stdin.lines()` reads on from there (B-2026-11-17-11). Iterate it with `for line in stdin.lines()`: making it reads nothing, and each turn of the loop reads one line with `writes(Stdin)` and `blocks`: a read advances the stream, so it writes, as a draw writes `RandomSource` ([core-semantics §14.10](../core-semantics.md)). It has no adaptor or terminal methods. The reads share one buffer, so `read_line` followed by `lines()` continues where the first read stopped. The prelude functions `print`, `println`, `eprint` and `eprintln` take any `Display` value and have `writes(Stdout)` or `writes(Stderr)` ([README](README.md#the-prelude)).

**Overriding a stream.** `Stdout`, `Stderr` and `Stdin` are program-rooted resources ([core-semantics §14.10](../core-semantics.md)), and a program replaces one for the extent of a call with `with_provider`, as it does `Env` ([time-random-env.md](time-random-env.md#testing-with-fixed-values)). The replacement implements the stream's provider trait:

```kara
trait StdoutProvider {
    fn write(mut ref self, s: Str)
    fn flush(mut ref self)
}

trait StderrProvider {
    fn write(mut ref self, s: Str)
    fn flush(mut ref self)
}

trait StdinProvider {
    fn read_line(mut ref self) -> Result[String, IoError]       // with its newline; Ok("") at the end
    fn read_to_string(mut ref self) -> Result[String, IoError]
}
```

Every method takes `mut ref self`, because each call advances the stream, and every method has a default body that panics naming the stream and the method, so a fake states only the methods it uses. Inside `with_provider[Stdout](fake, || ..)`, `print`, `println`, `stdout.print` and `stdout.println` in the closure and in every function it calls format their text, the newline included, and pass it to `fake.write`; `stdout.flush()` calls `fake.flush`. Outside an override the printers write to the process's stream directly, with no intermediate `String`. `stdin.lines()` reads the process's stdin only and is refused under a `Stdin` override. The panic path never uses a provider: a panic message, a failed `assert`, `dbg` and the runtime's own warnings go to the process's standard error even under `with_provider[Stderr]`.

```kara
import std.io.{StdoutProvider};

struct Lines { n: i64 }

impl StdoutProvider for Lines {
    fn write(mut ref self, s: Str) {
        self.n = self.n + 1;
        eprintln(f"line {self.n}: {s.trim()}");
    }
}

fn main() {
    with_provider[Stdout](Lines { n: 0 }, || {
        println("hello");   // stderr: line 1: hello
    });
    println("back");        // stdout: back
}
```

**UTF-8 and stdin.** `stdin.read_line` and `stdin.read_to_string` return `Result[String, IoError]`: invalid UTF-8 on stdin is `IoError.InvalidUtf8`, which keeps `String`'s UTF-8 invariant. A bytes-level stdin read is deferred ([deferred.md](../deferred.md)).

**Buffering.** Stdin is line-buffered, and so is stdout when it is a terminal, and always on `wasm_wasi`, where a trap ends the module before anything can write what is held. Stdout on a pipe or a file may hold more than a line, but it is written out before a child process starts, before anything is written to stderr, at `stdout.flush()` and at exit, so its order against those is the program's. File I/O is block-buffered. `stdout.flush()` forces out buffered output, including a partial line, which is needed when a prompt without a newline (`print("Guess: ")`) comes before a stdin read. `stderr.flush()` is the stderr counterpart. Both return `()`, not a `Result`. Typed buffering traits are deferred ([deferred.md](../deferred.md)).

## Files

The `fs` alias reaches the path-based functions:

```kara
fn fs.read_to_string(path: Str) -> Result[String, IoError] with reads(FileSystem) blocks
fn fs.read_lines(path: Str) -> Result[Vec[String], IoError] with reads(FileSystem) blocks
fn fs.write(path: Str, content: Str) -> Result[(), IoError] with writes(FileSystem) blocks

fn fs.exists(path: Str) -> bool with reads(FileSystem) blocks
fn fs.metadata(path: Str) -> Result[Metadata, IoError] with reads(FileSystem) blocks
fn fs.read_dir(path: Str) -> Result[Vec[String], IoError] with reads(FileSystem) blocks

fn fs.create_dir(path: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.create_dir_all(path: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.remove_file(path: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.remove_dir(path: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.remove_dir_all(path: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.rename(from: Str, to: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.copy(from: Str, to: Str) -> Result[i64, IoError] with reads(FileSystem) writes(FileSystem) blocks

fn fs.read_bytes(path: Str) -> Result[Vec[u8], IoError] with reads(FileSystem) blocks
fn fs.write_bytes(path: Str, content: Slice[u8]) -> Result[(), IoError] with writes(FileSystem) blocks

fn fs.symlink(target: Str, link: Str) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.read_link(path: Str) -> Result[String, IoError] with reads(FileSystem) blocks
fn fs.symlink_metadata(path: Str) -> Result[Metadata, IoError] with reads(FileSystem) blocks
fn fs.set_permissions(path: Str, mode: i64) -> Result[(), IoError] with writes(FileSystem) blocks
fn fs.set_modified(path: Str, ms: i64) -> Result[(), IoError] with writes(FileSystem) blocks
```

`read_bytes` and `write_bytes` are the byte forms of `read_to_string` and `write`: the whole file as bytes, with no UTF-8 check.

`read_lines` splits on `\n` and drops the `\r` of a `\r\n` ending. A last line that ends in a lone `\r`, with no `\n` after it, keeps that `\r`, as Rust's `str::lines` does (B-2026-11-17-10).

**`exists` returns `false` on any error**, a permission error included, so it cannot tell "absent" from "cannot look". A tool that must know the difference calls `metadata` and matches `NotFound`.

**`metadata`** follows symbolic links and returns a `Metadata` (in `std.io`, and in the prelude):

```kara
struct Metadata { len: i64, is_file: bool, is_dir: bool, modified_ms: i64, is_symlink: bool, mode: i64 }
```

`len` is the size in bytes and `modified_ms` the last modification time in milliseconds since the Unix epoch (negative before it). `mode` is the permission bits, `0` to `0o7777` (the file-type bits are not included). On Windows, which has no Unix modes, `mode` is made from the read-only flag: `0o666` or `0o444` for a file, `0o777` or `0o555` for a directory. Fields will be added, so build a `Metadata` only by calling `metadata`, and read its fields by name rather than destructuring the whole struct.

**`symlink_metadata`** is `metadata` without following a symbolic link: for a link it describes the link itself, with `is_symlink` true and `is_file` and `is_dir` false. `metadata` follows links, so its `is_symlink` is always false.

**`symlink(target, link)`** creates `link` as a symbolic link to `target`. The target is stored exactly as given, need not exist, and if relative is resolved from the link's directory, not the current one. On Windows, creating a link needs Developer Mode or administrator rights (otherwise `PermissionDenied`), and the link is a directory link if the target is an existing directory. Where the platform has no symbolic links the call fails with `Unsupported`. **`read_link`** returns the stored target; a target that is not valid UTF-8 fails with `InvalidUtf8`.

**`set_permissions(path, mode)`** sets the permission bits; a mode outside `0..=0o7777` fails with `InvalidInput`. On Windows only the owner-write bit (`0o200`) is used: without it the file becomes read-only. **`set_modified(path, ms)`** sets the modification time and leaves the access time unchanged. Both follow symbolic links. `set_modified` opens the file to change it, so on Unix the file must be readable (a directory, listable). A tool that restores an archive therefore sets the time before it removes read permission.

**`read_dir`** returns the names of the entries (not paths), without `.` and `..`, **sorted byte-wise on their UTF-8 names**, so a program lists a directory the same way on every OS. A name that is not valid UTF-8 makes the call fail with `InvalidUtf8`.

`create_dir` fails with `AlreadyExists` if the path exists; `create_dir_all` creates the missing parents and succeeds if the directory is already there. `remove_dir` removes an empty directory only; `remove_dir_all` removes a directory and everything under it, without following symbolic links out of it.

**`rename`** replaces `to` if it exists. On one file system it is atomic, which makes "write a temporary file, then rename it over the target" the way to update a file safely. Across file systems it fails with an `IoError` (`Other`). On Windows it fails if `to` is a directory, and replacing an existing file can fail while another process holds it open. `copy` copies a file's contents and permissions and returns the number of bytes copied. Copying a file onto itself, by the same path or through a link to it, fails with `InvalidInput` and leaves the file as it was (review-thread ruling 2026-11-20, B-2026-11-20-51); Rust's `std::fs::copy` empties it.

**Paths are borrowed.** Every function that takes a path or a name takes it as `Str`, and so do the `File` constructors. Opening a file reads the path and does not consume it, so the caller keeps its `String`.

**`File`** (in `std.io`) is an open file. Dropping it closes it.

| Method | Signature | Notes |
|---|---|---|
| `open` | `fn open(path: Str) -> Result[File, IoError] with reads(FileSystem) blocks` | Opens for reading |
| `create` | `fn create(path: Str) -> Result[File, IoError] with writes(FileSystem) blocks` | Opens for writing, creating the file |
| `append` | `fn append(path: Str) -> Result[File, IoError] with writes(FileSystem) blocks` | Opens for writing at the end |
| `options` | `fn options() -> OpenOptions` | Options for `open`, with nothing set; see below |
| `read` | `fn read(self, buf: mut Slice[u8]) -> Result[i64, IoError] with reads(self) blocks` | Reads into `buf`; returns the byte count |
| `read_exact` | `fn read_exact(self, buf: mut Slice[u8]) -> Result[(), IoError] with reads(self) blocks` | Fills `buf`, reading again after a short read; an early end is `UnexpectedEof` ([Reading an exact count](#networking)) |
| `write` | `fn write(self, buf: Slice[u8]) -> Result[i64, IoError] with writes(self) blocks` | Returns the byte count written |
| `write_all` | `fn write_all(self, buf: Slice[u8]) -> Result[(), IoError] with writes(self) blocks` | Writes every byte, calling `write` again after a short write or `Interrupted`; a write that takes nothing is `Other("failed to write whole buffer")` |
| `flush` | `fn flush(self) -> Result[(), IoError] with writes(self) blocks` | Pushes buffered bytes to the OS |
| `sync_all` | `fn sync_all(self) -> Result[(), IoError] with writes(self) blocks` | Flushes and makes contents and metadata durable |
| `sync_data` | `fn sync_data(self) -> Result[(), IoError] with writes(self) blocks` | As `sync_all`, but may skip metadata |
| `seek` | `fn seek(self, whence: own SeekFrom, offset: i64) -> Result[i64, IoError] with reads(self) blocks` | Moves the cursor; returns the new position from the start. `f.seek(SeekFrom.Current, 0)` is the current position |
| `set_len` | `fn set_len(self, len: i64) -> Result[(), IoError] with writes(self) blocks` | Cuts the file to `len` bytes, or extends it with zero bytes. The cursor does not move |
| `metadata` | `fn metadata(self) -> Result[Metadata, IoError] with reads(self) blocks` | The open file's [`Metadata`](#files), with the fields and meaning `fs.metadata` gives a path. It asks about the handle, not a path, so it still answers after the file is renamed or removed |

```kara
enum SeekFrom { Start, Current, End }
```

`Start` counts from byte 0 and rejects a negative offset with `InvalidInput`; `Current` and `End` accept negative offsets, so `f.seek(SeekFrom.End, -4)` addresses the last four bytes. `flush` does not make data durable: it pushes userspace buffers to the OS, and only `sync_all` or `sync_data` survive a power failure.

`set_len` with a negative `len` is `InvalidInput`. If `set_len` cuts the file below the cursor, the next write of at least one byte fills the gap between the new end and the cursor with zero bytes, as any write past the end does. A write of zero bytes changes nothing, so it leaves no gap, as on POSIX (probe gen11).

**`OpenOptions`** (in `std.io`) is the general way to open a file. `File.options()` starts with nothing set; each method sets or clears one option and returns the options; `open` opens the file. Building the options touches no file, so only `open` has effects.

| Method | Signature | Notes |
|---|---|---|
| `read` | `fn read(own self, on: bool) -> OpenOptions` | Open for reading |
| `write` | `fn write(own self, on: bool) -> OpenOptions` | Open for writing |
| `append` | `fn append(own self, on: bool) -> OpenOptions` | Write at the end of the file; implies `write` |
| `truncate` | `fn truncate(own self, on: bool) -> OpenOptions` | Cut the file to length 0 on opening |
| `create` | `fn create(own self, on: bool) -> OpenOptions` | Create the file if it is absent |
| `create_new` | `fn create_new(own self, on: bool) -> OpenOptions` | Create the file; fail with `AlreadyExists` if it is there |
| `open` | `fn open(self, path: Str) -> Result[File, IoError] with reads(FileSystem) writes(FileSystem) blocks` | Opens `path` with these options |

`open` has both the reading and the writing effect, because which one it uses depends on options set at run time. A combination that opens nothing is `Err(InvalidInput)` from `open`, not a panic: no access mode (none of `read`, `write`, `append`); `truncate`, `create` or `create_new` without `write` or `append`; `create_new` with `truncate`; and `append` with `truncate`.

The constructors above are shorthands:

- `File.open(p)` is `File.options().read(true).open(p)`.
- `File.create(p)` is `File.options().write(true).create(true).truncate(true).open(p)`.
- `File.append(p)` is `File.options().append(true).create(true).open(p)`.

The equivalence is in behaviour, not effects: `File.open` has `reads(FileSystem)` only, and `File.create` and `File.append` have `writes(FileSystem)` only, where `OpenOptions.open` has both because its options are run-time values.

A file updated in place opens with `File.options().read(true).write(true).open(p)`, so a mistyped path is `NotFound` rather than a new empty file; add `.create(true)` to create it when it is absent. A lock file is `File.options().write(true).create_new(true).open(p)`: only one opener can create it. Reads and writes at an offset that leave the cursor alone (`pread` / `pwrite`) and advisory locks are deferred ([deferred.md](../deferred.md#positional-file-io-and-advisory-locking)).

**Buffered I/O** (in `std.io`). `BufReader[R]` and `BufWriter[W]` wrap an open `File`, a child process's pipe (`ChildStdout` or `ChildStderr` for a `BufReader`, `ChildStdin` for a `BufWriter`; [Processes](#processes)), or a connected `TcpStream` or `TlsStream` ([Networking](#networking)), with an in-memory buffer, so that many small reads or writes cost few system calls. Construction touches no file, so the constructors have no effect. Over a socket, a `BufReader`'s reads and a `BufWriter`'s writes and `flush` have the socket's effects and suspend inside a task as the socket's own do (a write that fits in the buffer never waits), and dropping either wrapper drops the stream, closing the connection (a `BufWriter` flushes first). Over a child's pipe, a `BufReader`'s reads and a `BufWriter`'s writes and `flush` suspend inside a task as the pipe's own calls do ([Processes](#processes)). Any other `R` or `W` is refused at check, E0297 (review-thread ruling 2026-11-10, B-2026-11-10-14). A generic function that buffers its type parameter is judged at each call that instantiates it: the call that makes it buffer anything else is refused there, E0297, naming the parameter and the line that buffers it (B-2026-11-10-28). A buffer's errors are `IoError`s: over a socket, a read timeout is `Other("timed out")` and a reset is `Other` with the system's message; over a `TlsStream`, a TLS failure is `Other("TLS: " + what failed)`, `handshake failed` for a peer that speaks no TLS and `connection closed unexpectedly` for one gone without its `close_notify`, whose `read_line` and `lines()` report it after the last whole line. A socket a `Network` provider opened is buffered too: the buffer's reads and writes call the fake's `read_stream` and `write_stream`, run to completion as the socket's own do, and its drop calls `close`. A fake's `NetError` comes back as the matching `IoError` (`TimedOut` as `Other("timed out")`, `ProviderUnavailable` as `ProviderUnavailable`, `Unsupported` as `Unsupported`, `UnexpectedEof` as `UnexpectedEof`, `Other(code)` as `Other` with the system's message for that code).

| Method | Signature |
|---|---|
| `BufReader.new` | `fn new(reader: own R) -> BufReader[R]` |
| `BufReader.with_capacity` | `fn with_capacity(reader: own R, cap: i64) -> BufReader[R]` |
| `read_line` | `fn read_line(self, buf: mut ref String) -> Result[i64, IoError] with reads(self) blocks` |
| `read_to_string` | `fn read_to_string(self, buf: mut ref String) -> Result[i64, IoError] with reads(self) blocks` |
| `read` | `fn read(self, buf: mut Slice[u8]) -> Result[i64, IoError] with reads(self) blocks` |
| `read_exact` | `fn read_exact(self, buf: mut Slice[u8]) -> Result[(), IoError] with reads(self) blocks` |
| `lines` | `fn lines(self) -> LinesIter[R] with reads(self) blocks` |
| `fill_buf` | `fn fill_buf(mut ref self) -> Result[Slice[u8], IoError] with reads(self) blocks` |
| `consume` | `fn consume(mut ref self, n: i64)` |
| `BufWriter.new` | `fn new(writer: own W) -> BufWriter[W]` |
| `BufWriter.with_capacity` | `fn with_capacity(writer: own W, cap: i64) -> BufWriter[W]` |
| `write` | `fn write(self, buf: Slice[u8]) -> Result[i64, IoError] with writes(self) blocks` |
| `write_all` | `fn write_all(self, buf: Slice[u8]) -> Result[(), IoError] with writes(self) blocks` |
| `flush` | `fn flush(self) -> Result[(), IoError] with writes(self) blocks` |

`read_line` and `read_to_string` append to `buf` and return the number of bytes read. `lines` returns an iterator over the remaining lines; making it reads nothing, and its `next` reads from the reader and has `blocks`. **`lines` ends at its first error**: once its `next` has returned `Some(Err(e))`, the next one returns `None`, so a `for` over it stops there. This departs from Rust's `Lines` on purpose: a stream that keeps failing (a TLS stream gone without its `close_notify`, a socket past its read timeout) returns the same error to every read, and a loop that only reports the error would never end (review-thread ruling 2026-11-16). The reader itself is not changed: a `read_line` on it reads again.

`fill_buf` refills the buffer if it is empty and returns the bytes buffered but not yet consumed, without copying them (empty at the end of the input); `consume(n)` marks `n` of them read, and an `n` past the buffered length is clamped. **The slice `fill_buf` returns is a view of the reader's buffer and borrows the reader**, so a `read`, `read_line` or `consume` while the slice is alive is a borrow error; finish with the slice first, as in `let n = { let b = r.fill_buf()?; ...; b.len() }; r.consume(n);`.

**Dropping a `BufWriter` flushes it and ignores any error.** Call `flush()` before the drop to see a write error. The drop has the effects of `flush`, charged to the scope where it runs ([core-semantics.md §12](../core-semantics.md#12-effects-soundness-defaults-c10), item 3).

**Overriding the file system.** `FileSystem` is a program-rooted resource too ([core-semantics §14.11](../core-semantics.md)): inside `with_provider[FileSystem](fake, || ..)` every path operation above calls the fake, in any function the closure calls, and the real file system is back once the call returns. The fake implements `FileSystemProvider`, which has one method per path operation, with the parameters and result of the `fs` function of its name after a `self`: `ref self` for the ones that only look (`read_to_string`, `read_lines`, `exists`, `metadata`, `read_dir`, `read_bytes`, `read_link`, `symlink_metadata`), `mut ref self` for the rest. A method the fake does not implement panics when called, naming it. A fake that keeps files in memory:

```kara
import std.io.{FileSystemProvider};

struct MemFs { files: Map[String, String] }

impl FileSystemProvider for MemFs {
    fn read_to_string(ref self, path: Str) -> Result[String, IoError] {
        match self.files.get(path) {
            Some(s) => Ok(s.clone()),
            None => Err(IoError.NotFound),
        }
    }

    fn write(mut ref self, path: Str, contents: Str) -> Result[(), IoError] {
        self.files.insert(path.to_string(), contents.to_string());
        Ok(())
    }
}

fn main() {
    with_provider[FileSystem](MemFs { files: Map.new() }, || {
        let _ = fs.write("notes.txt", "draft");
        match fs.read_to_string("notes.txt") {
            Ok(s) => println(s),
            Err(e) => println(f"error: {e}"),
        }
    });
}
```

**Files under an override.** `File.open`, `File.create`, `File.append` and `OpenOptions.open` inside the override call the fake's `open(mut ref self, path: Str, opts: ref OpenOptions) -> Result[i64, IoError]`, which names the new file by an `i64` id of the fake's choosing. Reads and writes on that `File`, and on a `BufReader` or `BufWriter` over it, call `read_handle(mut ref self, h: i64, buf: mut Slice[u8]) -> Result[i64, IoError]` and `write_handle(mut ref self, h: i64, buf: Slice[u8]) -> Result[i64, IoError]`, which return the count read or written as `std` does (a short count is fine; a read of `0` is the end of the file), and dropping the file calls `close(mut ref self, h: i64)`. On a fake's file `flush`, `sync_all` and `sync_data` return `Ok(())`, and `seek`, `set_len` and `metadata` return `Err(IoError.Unsupported)`. A file belongs to the override it was opened under: it reaches that fake inside a nested override too, and once the `with_provider` call (or `providers { FileSystem => .. } in { .. }` block) has ended, every operation on it returns `Err(IoError.ProviderUnavailable)` and its drop does nothing. A file opened outside every override is the operating system's and works anywhere. A fake's file cannot become a child process's standard stream (`Stdio.from_file`). In a program that overrides `FileSystem` anywhere, an operation on an open file can reach a provider, so it counts as a write of `FileSystem`: two `par` branches or tasks that both use files conflict the way two writers of any value do. The handle methods run with every other resource at its default, so a fake whose `close` prints is refused where `Stdout` is overridden.

**On `wasm_wasi`.** A program reaches files through the directories its host preopens, and a path is resolved against them. The empty path `""` names no file there either: `exists("")` is `false` and every other operation fails with `NotFound`, as natively (B-2026-11-17-8). `set_permissions` and `symlink` return `Err(IoError.Unsupported)`; `set_modified` works. WASI has no permission bits, so `metadata(path).mode` is synthesized and reads `0o444` even for a file the program can write: do not test it for writability there. An `Other` error carries the host's message, whose `os error` number is WASI's (`Is a directory (os error 31)` where Linux says 21), and a host may report a directory opened as a file as `Bad file descriptor` (B-2026-11-17-9).

## Errors

```kara
enum IoError {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    InvalidInput,
    UnexpectedEof,
    InvalidUtf8,
    Interrupted,
    Unsupported,
    ProviderUnavailable,
    Other(String),
}

enum VarError {
    NotPresent,
    NotUnicode,
}
```

`InvalidInput` is an argument the operation refuses: a negative length or offset, or `OpenOptions` that open nothing. `Unsupported` is an operation this platform does not provide. `ProviderUnavailable` is an operation on a file opened under a `FileSystem` override after that override's `with_provider` call has returned ([Overriding the file system](#files)). `Other` carries the system's message for every other failure.

**Display.** An `IoError` displays as a short lowercase phrase a program's user can read, and `Debug` shows the variant: `not found`, `permission denied`, `already exists`, `invalid input`, `unexpected end of file`, `invalid UTF-8`, `interrupted`, `unsupported`, `provider unavailable`, and `Other`'s message as it is. So `eprintln(f"lgrep: {path}: {e}")` prints `lgrep: nope: not found` (review-thread ruling 2026-11-08). `VarError` displays as `environment variable not found` and `environment variable is not valid unicode`.

**Comparison.** `IoError` implements `PartialEq`, so `e == IoError.NotFound` asks for one kind (B-2026-11-27-94). Rust's `e.kind() == io::ErrorKind::NotFound` is the same test: an `IoError` is its own kind, and `karac fix` drops the `.kind()`.

Both are prelude types. `IoError` covers the standard streams and files; `VarError` covers environment-variable lookup ([time-random-env.md](time-random-env.md#env)). They are kept separate so that each has a tight set of variants: a handler for `env.var` does not have to consider `NotFound` or `PermissionDenied`. The two overlap on one point (`IoError.InvalidUtf8` and `VarError.NotUnicode` describe the same condition from different sources), and the library provides `impl From[VarError] for IoError` (`NotPresent` becomes `NotFound`, `NotUnicode` becomes `InvalidUtf8`), so a function that uses `?` on both can return `IoError` alone.

The library also provides `impl From[NetError] for IoError` (B-2026-11-11-25), so a function that uses `?` on file and socket operations alike can return `IoError` alone, as a Rust program's `io::Result` does. `Interrupted`, `PermissionDenied`, `InvalidInput`, `UnexpectedEof`, `ProviderUnavailable` and `Unsupported` become the `IoError` variant of the same name, and every other `NetError` becomes `Other` with the `NetError`'s display (`timed out`, `connection refused`, `TLS: handshake failed`, `os error 104`). There is no conversion the other way: a socket's error type has no place for a file's failure, so a function that does both returns `IoError` (or `AnyError`).

## Networking

`std.net` has TCP and UDP sockets, a TLS server and a WebSocket server (below). There is an HTTP server, which also serves HTTPS and upgrades to WebSocket, and an HTTP client, which speaks HTTPS.

```kara
import std.net.{TcpListener, TcpStream};

impl TcpListener {
    fn bind(addr: Str) -> Result[TcpListener, NetError] with sends(Network) receives(Network)
    fn accept(self) -> Result[TcpStream, NetError] with receives(self) suspends
    fn local_addr(self) -> Result[String, NetError]
}

impl TcpStream {
    fn connect(addr: Str) -> Result[TcpStream, NetError] with sends(Network) receives(Network) suspends
    fn read(self, buf: mut Slice[u8]) -> Result[i64, NetError] with receives(self) suspends
    fn read_exact(self, buf: mut Slice[u8]) -> Result[(), NetError] with receives(self) suspends
    fn read_to_end(self, buf: mut ref Vec[u8]) -> Result[i64, NetError] with receives(self) suspends
    fn write(self, buf: Slice[u8]) -> Result[i64, NetError] with sends(self) suspends
    fn write_all(self, buf: Slice[u8]) -> Result[i64, NetError] with sends(self) suspends
    fn try_clone(self) -> Result[TcpStream, NetError]
    fn shutdown_write(self) -> Result[(), NetError] with sends(self)
    fn set_read_timeout(self, ms: Option[i64]) -> Result[(), NetError]
}

impl UdpSocket {
    fn bind(addr: Str) -> Result[UdpSocket, NetError] with sends(Network) receives(Network)
    fn send_to(self, buf: Slice[u8], addr: Str) -> Result[i64, NetError] with sends(self) suspends
    fn recv_from(self, buf: mut Slice[u8]) -> Result[(i64, String), NetError] with receives(self) suspends
    fn connect(self, addr: Str) -> Result[(), NetError] with sends(self)
    fn send(self, buf: Slice[u8]) -> Result[i64, NetError] with sends(self) suspends
    fn recv(self, buf: mut Slice[u8]) -> Result[i64, NetError] with receives(self) suspends
    fn local_addr(self) -> Result[String, NetError]
    fn set_read_timeout(self, ms: Option[i64]) -> Result[(), NetError]
    fn try_clone(self) -> Result[UdpSocket, NetError]
}

enum NetError {
    Interrupted,
    AddrInUse,
    ConnectionRefused,
    PermissionDenied,
    TimedOut,
    WouldBlock,
    InvalidInput,
    Tls(TlsFailure),
    Protocol,
    ProviderUnavailable,
    Unsupported,
    UnexpectedEof,
    Other(i32),
}

enum TlsFailure {
    Handshake,
    BadCertificate,
    Protocol,
    UnexpectedClose,
}

type TcpError = NetError;
```

`addr` is an IP address and port, such as `"127.0.0.1:8080"`; port 0 asks the OS for a free port, and `local_addr` returns the address the socket got, as `"ip:port"`. Dropping a socket closes it. `try_clone` returns a second handle to the same socket; since the compiler cannot tell the two handles apart, their operations conflict as if they were one value.

**TCP.** `read` returns the number of bytes read, and 0 at the end of the stream. `write` may write fewer bytes than given; `write_all` keeps writing, retrying on `Interrupted`, until every byte is sent or an error occurs.

**Reading an exact count.** `read_exact` (on `TcpStream`, `TlsStream`, `File`, `ChildStdout`, `ChildStderr` and `BufReader`) reads until `buf` is full: it calls `read` again after a short read and retries a read that fails with `Interrupted`. A read that returns 0 before `buf` is full ends it with `UnexpectedEof` (`NetError.UnexpectedEof` on a socket, `IoError.UnexpectedEof` on a file or pipe), and any other error ends it with that error. A `BufReader`'s takes the bytes it holds first and then reads what it wraps, with that reader's effects; its errors are `IoError`s, as its other reads' are. After an error `buf` holds the bytes read so far at its start; how many is not reported, so a program that needs the count calls `read` itself. An empty `buf` returns `Ok(())` without reading. On a `TlsStream`, a peer that closes with `close_notify` before `buf` is full is `UnexpectedEof`, and one gone without it is `Tls(UnexpectedClose)`, as for `read`. Under a `FileSystem` or `Network` override `read_exact` calls the fake's `read_handle` or `read_stream` until `buf` is full, and a 0 from the fake is the end. A `UdpSocket` has none (a datagram is one `recv`), and neither does `stdin`, whose byte-level read is deferred. It is how a binary protocol's fixed-size header is read: `let mut head = [0u8; 2]; conn.read_exact(mut head)?;`.

**Reading to the end.** `read_to_end` (on `TcpStream` and `TlsStream`, as on `ChildStdout` and `ChildStderr`) appends everything up to the end of the stream to `buf`, calling `read` until it returns 0 and retrying a read that fails with `Interrupted`, and returns the count it appended. Any other error ends it with that error, and `buf` then ends with the bytes read so far. On a `TlsStream` the end is the peer's `close_notify`. It is how a connection that carries one payload and then closes is read, such as an FTP data connection: `let mut got = Vec.new(); data.read_to_end(mut got)?;` (B-2026-11-13-73).

**UDP.** A `UdpSocket` sends and receives datagrams, each one `send_to` or `send` call. UDP does not guarantee delivery or order: a datagram may be lost, duplicated or overtaken by a later one. `recv_from` waits for one datagram, stores it in `buf` and returns the number of bytes stored and the sender's address. A datagram longer than `buf` is cut to fit and the rest is lost, which is not an error, so the count is the bytes stored, not the datagram's size. `connect` sets the peer that `send` sends to, and after it `recv` takes datagrams from that peer only.

**Timeouts.** `set_read_timeout(Some(ms))` makes a later `read`, `recv` or `recv_from` that waits longer than `ms` milliseconds fail with `NetError.TimedOut`; `None` waits for ever, the default. A timeout is how a UDP program avoids waiting for ever on a lost datagram. A timeout below 1 ms fails with `InvalidInput`. Inside a task, a read that waits suspends its task, and the timeout still ends it, so the program's other tasks run until the data or the deadline arrives ([core semantics §11.10](../core-semantics.md)).

**Errors.** `NetError` is the error of every socket operation. `Interrupted` is a call a signal interrupted, which is safe to retry. `TimedOut` is a read timeout expiring. `WouldBlock` is a non-blocking socket with nothing to do; v1 sockets block, so no v1 operation returns it, and it exists so that matches written now stay exhaustive when non-blocking sockets come. `InvalidInput` is an argument the operation refuses: an address that does not parse, a timeout below 1 ms, or a certificate or key that does not parse. `Tls` is a TLS failure on a `TlsStream`, and `Protocol` a WebSocket peer that broke the protocol, or a send after the close. `ProviderUnavailable` is an operation on a socket opened under a `Network` override after that override has ended, and `Unsupported` one a fake's socket does not have (below). `UnexpectedEof` is a stream that ended before `read_exact` filled its buffer; no other operation returns it. `Other` carries the OS error code, or -1 when the OS gave none. `TcpError` is the earlier name of `NetError`, kept until M3.

**Sockets under an override** ([core semantics §14.12](../core-semantics.md)). `Network`'s bound is `NetworkProvider`, whose methods name a socket by an `i64` id of the fake's choosing, each with a default that panics, so a fake states only the ones it uses:

```kara
import std.net.{HttpError, Request, Response};

trait NetworkProvider {
    fn send(mut ref self, req: Request) -> Result[Response, HttpError]
    fn bind(mut ref self, addr: Str) -> Result[i64, NetError]
    fn connect(mut ref self, addr: Str) -> Result[i64, NetError]
    fn accept(mut ref self, listener: i64) -> Result[i64, NetError]
    fn read_stream(mut ref self, h: i64, buf: mut Slice[u8]) -> Result[i64, NetError]
    fn write_stream(mut ref self, h: i64, buf: Slice[u8]) -> Result[i64, NetError]
    fn shutdown(mut ref self, h: i64) -> Result[(), NetError]
    fn close(mut ref self, h: i64)
}
```

Inside `with_provider[Network](fake, || ..)` (or a `providers { Network => fake } in { .. }` block), `TcpListener.bind` and `TcpStream.connect` call the fake's `bind` and `connect`, and the listener or stream they return belongs to the fake: its `accept` calls the fake's `accept` (the accepted stream belongs to the fake too), `read` and `write` (and so `write_all`) call `read_stream` and `write_stream`, `shutdown_write` calls `shutdown`, and dropping it calls `close`. `try_clone` and `local_addr` on a fake's socket return `Err(NetError.Unsupported)`. A fake's methods run to completion: a read of a fake's stream inside a task never suspends it, so a read timeout cannot fire there, and `set_read_timeout` on a fake's socket returns `Ok(())` and changes nothing (a timeout below 1 ms is still `InvalidInput`), so a client that sets one is tested as it ships. As with files, a socket reaches the fake it was opened under inside a nested override too, and once that override has ended every operation on it returns `Err(NetError.ProviderUnavailable)` and its drop does nothing. A socket opened outside every override is the operating system's and works anywhere. In a program that overrides `Network` anywhere, a socket's operations can reach a provider, so they count as writes of `Network`: two `par` branches or tasks that both use sockets conflict there. A program that never overrides `Network` keeps the socket natives and their per-socket effects, and pays nothing for the override. The handle methods run with every other resource at its default, as a file's do. `send` is the HTTP client's ([HTTP client](#http-client)). UDP sockets, TLS, WebSocket and the HTTP servers are not served by a provider: under an override the check refuses them (`E_PROVIDER_UNSUPPORTED`), so a test never reaches the real network by accident. The check names the call and `Network` (E0421), and a handle method that uses a resource overridden where its provider is bound (E0422, as for files).

### TLS server

```kara
import std.net.{TlsListener, TlsStream};

impl TlsListener {
    fn bind_tls(addr: Str, cert_pem: Str, key_pem: Str) -> Result[TlsListener, NetError] with sends(Network) receives(Network)
    fn accept(self) -> Result[TlsStream, NetError] with receives(self) suspends
    fn local_addr(self) -> Result[String, NetError]
}

impl TlsStream {
    fn read(self, buf: mut Slice[u8]) -> Result[i64, NetError] with receives(self) suspends
    fn read_exact(self, buf: mut Slice[u8]) -> Result[(), NetError] with receives(self) suspends
    fn read_to_end(self, buf: mut ref Vec[u8]) -> Result[i64, NetError] with receives(self) suspends
    fn write(self, buf: Slice[u8]) -> Result[i64, NetError] with sends(self) suspends
    fn write_all(self, buf: Slice[u8]) -> Result[i64, NetError] with sends(self) suspends
    fn shutdown_write(self) -> Result[(), NetError] with sends(self)
    fn set_read_timeout(self, ms: Option[i64]) -> Result[(), NetError]
}
```

A `TlsListener` is a TCP listener whose connections speak TLS 1.2 or 1.3. `bind_tls` takes the server's certificate chain and private key as PEM text, not file paths, so a program reads them with `fs.read_to_string` first; the key may be PKCS#8, PKCS#1 or SEC1. A chain or key that does not parse, or a key that does not match the certificate, fails with `InvalidInput`. Client certificates are not asked for.

A `TlsStream` reads and writes plaintext as a `TcpStream` does, and `read` returns 0 once the peer has sent its `close_notify`. The handshake is not part of `accept`: it runs inside the stream's first `read` or `write`, so a slow or hostile client holds up only its own connection. `shutdown_write` sends `close_notify`, and dropping a stream sends it too, as far as the socket takes it, before closing. Inside a task, a read or write that waits suspends its task, the handshake included, and the read timeout ends a read as on a `TcpStream`.

A failed connection fails with `NetError.Tls`, and every later call on it fails the same way. `TlsFailure.Handshake` is a handshake that did not complete: no protocol version, cipher or key in common, or a client that is not speaking TLS at all. `BadCertificate` is a certificate refused, ours by the peer. `Protocol` is the peer breaking the TLS record protocol after the handshake. `UnexpectedClose` is a connection that ended without the peer's `close_notify`, which can hide a truncated message.

### WebSocket

```kara
import std.net.{TcpListener, TlsListener, WebSocket};

impl WebSocket {
    fn accept(listener: TcpListener) -> Result[WebSocket, NetError] with receives(listener) sends(Network) suspends
    fn accept_tls(listener: TlsListener) -> Result[WebSocket, NetError] with receives(listener) sends(Network) suspends
    fn recv(mut ref self) -> Result[WsMessage, NetError] with receives(self) sends(self) suspends
    fn send_text(mut ref self, text: Str) -> Result[(), NetError] with sends(self) suspends
    fn send_binary(mut ref self, data: Slice[u8]) -> Result[(), NetError] with sends(self) suspends
    fn send_ping(mut ref self, data: Slice[u8]) -> Result[(), NetError] with sends(self) suspends
    fn close(mut ref self, code: u16) -> Result[(), NetError] with sends(self) receives(self) suspends
    fn set_read_timeout(self, ms: Option[i64]) -> Result[(), NetError]
}

enum WsMessage {
    Text(String),
    Binary(Vec[u8]),
    Ping(Vec[u8]),
    Pong(Vec[u8]),
    Close(Option[u16]),
}
```

A `WebSocket` is the server end of an RFC 6455 connection. `accept` takes the next connection on a `TcpListener` and runs the opening handshake, and `accept_tls` does the same on a `TlsListener`; a request that is not a WebSocket opening handshake is answered `400 Bad Request` and fails with `Protocol`. An opening handshake is a `GET` with `Upgrade: websocket`, `Upgrade` among the options of its `Connection` header (B-2026-11-21-23), `Sec-WebSocket-Version: 13` and a `Sec-WebSocket-Key` that is the base64 of 16 bytes (RFC 6455 §4.2.1); another version, or none, is answered `426 Upgrade Required` with `Sec-WebSocket-Version: 13` (B-2026-11-17-57). There is no client yet.

`recv` returns the next message. A fragmented message comes whole, and a `Text` message is checked to be UTF-8. A `Ping` is answered with its `Pong` before `recv` returns it, so a program that ignores pings stays connected. `Close` carries the peer's status code, or `None` when its close frame had none. Once the connection has closed, every `recv` returns the same `Close`: after the peer's close frame (which `recv` answers), after `close`, or after the peer dropped the connection without one, which reads as `Close(Some(1006))`. A peer that breaks the protocol is sent a close frame and `recv` fails with `Protocol`; the code is 1002, 1007 for text that is not UTF-8, and 1009 for a message or frame over 16 MiB, the largest a `WebSocket` takes. A close frame is answered only when its code is one a peer may send (1000 to 1003, 1007 to 1014, 3000 to 4999) and its reason is UTF-8: any other code (1005, 1006 and 1015 are never on the wire) breaks the protocol, 1002, and a reason that is not UTF-8 is 1007 (RFC 6455 §7.4, §8.1, B-2026-11-17-57).

The sends write one unfragmented frame each; a server's frames are not masked. A send after the connection has closed fails with `Protocol`. `send_ping` takes at most 125 bytes, and its pong comes back through `recv`. `close(code)` sends the close frame with `code` (1000 is a normal close), then reads until the peer's close frame, dropping any messages before it, or until the peer drops the connection; `set_read_timeout` bounds that wait, as it bounds `recv`. Dropping a `WebSocket` without `close` closes the connection without a close frame.

`recv` and the sends take the `WebSocket` mutably, so one task cannot receive while another sends on the same connection; splitting a connection into its two halves comes later.

### HTTP server

The servers speak HTTP/1.1 with keep-alive (and WebSocket through `serve_ws`); HTTP/2 on the server is deferred ([deferred.md § Server-side HTTP/2](../deferred.md#server-side-http2)).

```kara
import std.net.{HttpError, Request, Response, WebSocket};

impl Server {
    fn serve(addr: own String, handler: Fn(Request) -> Response + CrossTask) -> Result[(), HttpError] with sends(Network) receives(Network) suspends
    fn serve_tls(addr: own String, cert_pem: own String, key_pem: own String, handler: Fn(Request) -> Response + CrossTask) -> Result[(), HttpError] with sends(Network) receives(Network) suspends
    fn serve_ws(addr: own String, handler: Fn(Request) -> Response + CrossTask, ws_handler: Fn(own WebSocket) + CrossTask) -> Result[(), HttpError] with sends(Network) receives(Network) suspends
    fn serve_ws_tls(addr: own String, cert_pem: own String, key_pem: own String, handler: Fn(Request) -> Response + CrossTask, ws_handler: Fn(own WebSocket) + CrossTask) -> Result[(), HttpError] with sends(Network) receives(Network) suspends
}

impl Request {
    fn new(method: own String, url: own String) -> Request
    fn with_header(own self, name: own String, value: own String) -> Request
    fn with_body(own self, b: own String) -> Request
    fn with_bytes(own self, b: own Vec[u8]) -> Request
    fn method(self) -> String
    fn url(self) -> String
    fn path(self) -> String
    fn query(self) -> Vec[(String, String)]
    fn header(self, name: Str) -> Option[String]
    fn headers(self) -> Vec[(String, String)]
    fn body(self) -> String
    fn bytes(self) -> Vec[u8]
}

struct Response { status: i64, body: String }
```

Each server binds `addr` and answers every request with what `handler` returns for it; it returns only when binding fails, with that `HttpError`. A failed `accept` is retried after a short pause, never returned: running out of descriptors (`EMFILE`, `ENFILE`), memory, or a connection the client aborted before it was accepted is a moment's condition, and a server that stopped for good on one would let a burst of half-open connections take a service down (B-2026-11-17-49). It prints nothing of its own: a program learns its port with `local_addr`. A test harness that binds port 0 and cannot ask sets `KARAC_ANNOUNCE_PORT`, and the listener then prints `BOUND_PORT=<n>` on standard error, as `TcpListener.bind` and `TlsListener.bind_tls` do. A program may declare its own `Response` as `struct Response { status: i64, body: String, headers: Vec[(String, String)] }` to send headers. That declaration is the client's `Response` too: `Client.get`, `post` and `RequestBuilder.send` fill its fields by name, `headers` with the response's headers, in whatever order the program declares them. A response whose handler sets no `Content-Type` is sent as `text/plain; charset=utf-8`, since its body is a `String`; a JSON API declares `headers` and sets `Content-Type: application/json` itself (review-thread ruling 2026-11-17, B-2026-11-16-275). A `Response` may instead declare `body: Vec[u8]` (`struct Response { status: i64, body: Vec[u8], headers: Vec[(String, String)] }`): a server sends those bytes as they are, with `Content-Length` their count and `content-type: application/octet-stream` when the handler sets none, and the client fills the field with the body exactly as it came, as `Response.bytes()` returns it. A bencoded tracker reply, a protobuf or CBOR body, a file or an image is a `Vec[u8]` body; a `String` body is text. A body of any other type, a `Slice[u8]` or an `Array[u8, N]` included, is refused at the handler with the two allowed types named: build a `Vec[u8]` with `.to_vec()` (review-thread ruling 2026-11-23, B-2026-11-23-60).

A `Request` is also a value a program builds, so a test calls a handler directly: `handle(Request.new("GET", "/items?id=3").with_header("Accept", "text/plain"))`. `url` is the URL the request was built with, or for a request a server is answering its target, the path and query. `path` and `query` read the target, which for an absolute URL (`http://host/items?id=3`) is its path and query, `/` when it has neither. `query` parses the query as `application/x-www-form-urlencoded`. It splits on `&` and then on the first `=`, turns `+` into a space, and percent-decodes each key and value. An invalid `%` escape is kept as written. A pair with no `=` has an empty value, and an empty pair (`a=1&&b=2`) is skipped. Pairs keep their order, and a repeated key gives a repeated pair. This is Python's `parse_qsl(q, keep_blank_values=True)` (review-thread ruling 2026-12-04, probe gen20). `with_header` adds a header after the others, and `with_body` sets the body. `with_bytes` sets it to bytes sent as they are, and whichever of the two is called last sets it; on such a request `bytes` returns those bytes exactly and `body` returns them decoded, each invalid sequence replaced by U+FFFD, as for a received request (review-thread ruling 2026-11-25, B-2026-11-25-80). A request body that is not UTF-8 reaches `body` decoded, each invalid sequence replaced by U+FFFD, as the client's `Response.body` is (B-2026-11-15-8). `bytes` returns the body exactly as it was sent: a binary upload, a protobuf or CBOR body, or the bytes a webhook's signature is computed over, which must not see a replacement (B-2026-11-15-25). For a request the program builds, it is the `with_body` text's bytes. A response gets `content-type: text/plain; charset=utf-8` when its headers give none (B-2026-11-16-275), and its body's `content-length` in place of any they give. `header` compares names without case. A received header value may hold any byte RFC 9110 §5.5 allows, obs-text (0x80 to 0xFF) included, as older clients and proxies send it (a Latin-1 `Content-Disposition` filename): `header` and `headers` return such a value decoded, each invalid sequence replaced by U+FFFD, as `body` is. A header name, the method and the target are ASCII; a byte outside it there is refused (review-thread ruling 2026-11-26, B-2026-11-26-94). The `Request` a handler is given is a value like one the program builds, so a task the handler spawns reads the same request (B-2026-11-20-54).

Each connection is served by a task of its own, in an isolating group ([core semantics §11.12](../core-semantics.md)), so a client that is slow to send its request, or holds its connection open, holds up no other, and a handler that panics ends only the connection it was answering. The server writes one line to standard error naming the request and the panic (`http server: the handler for GET /items panicked at <location>: <message>`, a newline in the message written `\n`; it goes to the process's standard error as a panic message does, so `serve` has no `writes(Stderr)` and a `Stderr` provider does not see it), answers `500 Internal Server Error` with `connection: close`, since no byte of the response has gone out, and closes the connection. Under `serve_ws`, a `ws_handler` that panics after the upgrade is logged the same way (`the WebSocket session for GET /ws ...`) and its connection closes with no response, since the `101` has gone out (B-2026-11-20-10, review-thread ruling 2026-11-20). A connection is kept for the client's next request until the client closes it or asks to (`Connection: close`, or HTTP/1.0 without `keep-alive`); the response to a request that asks gets `connection: close`, and the response to an HTTP/1.0 request whose connection is kept gets `connection: keep-alive`, since a 1.0 client reads a response without it as the last on its connection (review-thread ruling 2026-11-16). Requests on one connection are answered in the order they came, pipelined ones included. A request the server cannot parse (a malformed request line or header) is answered `400 Bad Request` without calling the handler, and its connection closes. A client that disconnects, with or without a TLS `close_notify`, ends only its own connection: a write to a peer that has gone fails that connection's write with an `IoError`, on every socket and TLS stream, and never ends the program with a signal (a compiled program ignores `SIGPIPE`, as the interpreter does). Standard output and standard error are the exception: a write to a closed pipe there ends the program as `SIGPIPE` would, so `prog | head` stops quietly with status 141.

**What the server refuses, and its limits** (review-thread ruling 2026-11-17, B-2026-11-17-44, -46, -50). The server never passes an ambiguous or malformed request to the handler. It answers `400 Bad Request` and closes the connection when the request line or a header is malformed (no colon, whitespace before the colon, an empty name or one that is not a token, a control character other than a tab inside a value, CR, LF, NUL and DEL among them, a target with a byte outside visible ASCII, a line of spaces or tabs before the request line, where only empty lines are skipped (RFC 9112 §2.2, B-2026-11-27-8); a value's obs-text bytes are not refused, a version that is not `HTTP/` digit `.` digit), when an `HTTP/1.1` request has no `Host` or more than one, and when its framing is ambiguous: both `Content-Length` and `Transfer-Encoding`, two `Content-Length` headers, or a `Content-Length` that is not plain decimal digits. It answers `505 HTTP Version Not Supported` and closes for a major version other than 1; an `HTTP/1.x` request with `x` above 1 is served as HTTP/1.1, and answered as one (RFC 9112 §2.3, review-thread ruling 2026-11-21, B-2026-11-21-54). It answers `414 URI Too Long` and closes when the request line alone exceeds 64 KiB, and `431` when the request line and headers together do, and `413` and closes when a body exceeds 16 MiB. A connection whose request head is not complete 30 s after its first byte is answered `408` and closed; a kept-alive connection that sends no new request for 60 s is closed silently. These limits are fixed in 0.8; a server builder that sets them is planned. On the way out, a handler's header name or value containing CR, LF or NUL is a handler error: the server answers `500` instead of sending it (B-2026-11-17-45), and a response to `HEAD`, and every `1xx`, `204` and `304` response, is sent without a body whatever the handler returned (B-2026-11-17-47). The details (B-2026-11-17-44 to -53): a header name that is not an RFC 9110 token, or a status outside 100 to 999, is a handler error too, answered `500`. A `HEAD` response keeps the `content-length` the body would have; a `1xx`, `204` or `304` has none. The server frames every response itself: a handler's `Transfer-Encoding` is dropped, as its `Content-Length` is, and a handler's `Connection` header is not sent, but one that lists `close` closes the connection after the response; a `1xx` from a handler is no interim response, so its connection closes too. `Connection` is read as a comma-separated list, without case, on requests and responses alike, so `keep-alive, close` closes. A `Transfer-Encoding` whose last coding is not `chunked` is `400`; any coding besides `chunked` is `501 Not Implemented`. A chunk size is hex digits only, any chunk extensions after it follow RFC 9112 §7.1.1 (`;name` or `;name=value`, a token or a quoted string), a chunk's data must be followed by its line end, and each trailer is a field line as a header is, `400` otherwise; a chunked body's lines end in CRLF, so a bare LF there is `400` too, since a peer that ends lines only at CRLF would read the chunks differently (the request head itself may end its lines in a bare LF, RFC 9112 §2.2). Trailers count toward a 64 KiB limit of their own (`431`). An `HTTP/1.0` request with a `Transfer-Encoding` is read as chunked and answered, and its connection then closes whatever its `Connection` says (RFC 9112 §6.1) (B-2026-11-21-22). A `Content-Length` over 16 MiB, or one too large to read, is `413` before the body is read. A body whose next bytes do not come for 60 s is answered `408`, as a head is. A request with `Expect: 100-continue` whose body is still to come is sent `100 Continue` once its head has been read and accepted, before the body is read; one the server refuses gets its refusal instead. A refusal (`400`, `408`, `413`, `414`, `431`, `501`, `505`) has no body and closes the connection.

Since every connection's task calls the handler, the handler must be `CrossTask` ([core semantics §6.3](../core-semantics.md#6-sharing-c7)), and so must everything it captures: state that requests share is a `sync` type, never a `shared` one, even when only one worker runs the tasks. A store the requests change keeps its plain state behind a `Mutex`, and each request holds the lock while it reads or writes:

```kara,norun
import std.net.{Request, Response, Server};
import std.sync.{Mutex};

struct Counts { hits: Map[String, i64] }
sync struct Store { state: Mutex[Counts] }

fn handle(store: Store, req: Request) -> Response {
    let g = store.state.lock();
    let n = g.value.hits.get(req.path()).unwrap_or(0) + 1;
    g.value.hits.insert(req.path(), n);
    Response { status: 200, body: n.to_string() }
}

fn main() {
    let store = Store { state: Mutex.new(Counts { hits: Map.new() }) };
    let _ = Server.serve("127.0.0.1:8080", |req| handle(store, req));
}
```

`serve_tls` serves HTTPS with the certificate chain `cert_pem` and the private key `key_pem`, PEM text as `TlsListener.bind_tls` takes them. A certificate or key that does not parse fails the bind with `invalid input`, and a connection whose handshake fails is dropped.

`serve_ws` adds WebSocket. When `handler` answers status 101 to a request that is a WebSocket opening handshake (a `GET` with `Upgrade: websocket`, `Connection: Upgrade` and a `Sec-WebSocket-Key`), the server sends the handshake's own 101, not the handler's response, and runs `ws_handler` on the upgraded connection, in that connection's task; the bytes the client sent after the request are its first frames. The server goes on serving requests while the sessions run ([core semantics §11.8](../core-semantics.md)). A 101 to a request that asks to upgrade but is not a valid handshake (not a `GET`, no `Upgrade` among its `Connection` options, a version other than 13, a key that is not 16 bytes) is answered `400`, or `426` for the version, as `accept` does, and its connection closes; a 101 to a request that does not ask to upgrade is a handler error, answered `500`, since the client cannot follow a switch it did not ask for; any other status to a handshake is sent normally (B-2026-11-17-57, review-thread ruling 2026-11-17). The connection closes when `ws_handler` drops its `WebSocket`. `serve_ws_tls` is `serve_ws` over TLS, as `serve_tls` is `serve`'s.

### HTTP client

The client negotiates HTTP/2 through ALPN over `https://`, falling back to HTTP/1.1, and speaks HTTP/1.1 over `http://`.

```kara
import std.net.{Client, HttpError, RequestBuilder, Response};

impl Client {
    fn new() -> Client
    fn get(self, url: own String) -> Result[Response, HttpError] with sends(Network) receives(Network) suspends
    fn post(self, url: own String, body: own String) -> Result[Response, HttpError] with sends(Network) receives(Network) suspends
    fn request(self, method: own String, url: own String) -> RequestBuilder
}

impl RequestBuilder {
    fn header(own self, name: own String, value: own String) -> RequestBuilder
    fn body(own self, b: own String) -> RequestBuilder
    fn body_bytes(own self, b: own Vec[u8]) -> RequestBuilder
    fn timeout(own self, ms: i64) -> RequestBuilder
    fn send(self) -> Result[Response, HttpError] with sends(Network) receives(Network) suspends
}

impl Response {
    fn status(self) -> i64
    fn body(self) -> String
    fn bytes(self) -> Vec[u8]
    fn header(self, name: Str) -> Option[String]
    fn headers(self) -> Vec[(String, String)]
}

impl HttpError {
    fn message(self) -> String
    fn status(self) -> Option[i64]
    fn header(self, name: Str) -> Option[String]
    fn body(self) -> Option[String]
    fn headers(self) -> Vec[(String, String)]
}
```

**Inside a task**, `get`, `post` and `send` suspend their task until the answer is in, and the program's other tasks run meanwhile ([core semantics §11.8](../core-semantics.md)). For now each request runs on a helper thread, at most 64 at once; the rest queue, and their tasks stay suspended until a helper is free. A request whose task is cancelled still runs to its end, and its answer is dropped. This is interim: the client will run on the executor's own non-blocking sockets, with no helper.

A URL is `http://` or `https://`. A response is framed as RFC 9112 §6.3 says: an interim `1xx` is skipped, a response to `HEAD` and a `204` or `304` have no body whatever their `Content-Length`, a body with neither `Content-Length` nor `Transfer-Encoding` runs to the connection's close, and one cut short (fewer bytes than its `Content-Length`, a chunked body with no last chunk) or framed ambiguously (two `Content-Length`s that differ, a malformed chunk) is an `Err`; a chunked response's trailers are read and dropped, so `headers` does not list them. A header value folded over several lines (an obsolete line fold, RFC 9112 §5.2) reads as one line, each fold replaced by a single space, so `header` and `headers` see `a b` for `a` folded onto ` b` (B-2026-11-27-12). A response head may carry at most 100 header fields and be at most 408 KiB (8 KiB plus 4 KiB per field, as hyper sets them for HTTP/1.1), over HTTP/1.1 and HTTP/2 alike, so a response does not pass or fail by the protocol the server picked; over HTTP/2 a field counts as its name and value plus 32 bytes, as RFC 9113 §6.5.2 measures a header list. A head over either limit is an `Err` with no response that names the limit, `<url>: response head has more than 100 header fields` or `<url>: response head is larger than 408 KiB` (B-2026-11-27-13, B-2026-11-27-23). An HTTP/2 header list over 1024 KiB, or one HTTP/2 cannot decode, is refused before it is read, as `<url>: the HTTP/2 response head was refused: a malformed header block, or a header list larger than 1024 KiB`. The client follows up to five redirects, and a status outside 2xx is an `Err`. That `HttpError` keeps the response: `status` gives its code, and `header` and `body` read it as `Response`'s do, so a client can branch on a 409 or read a `Retry-After`, and `headers` lists every header as `Response.headers()` does. For a failure with no response (a refused connection, a timeout, a TLS error) `status`, `header` and `body` are `None` and `headers` is empty (B-2026-11-09-44, B-2026-11-17-94). A 3xx the client does not follow (a 300, a 304, or a redirect with no `Location`) is outside 2xx too, so it is an `Err` that keeps that response (B-2026-11-15-134); a cache that revalidates takes a kept 304 back as its answer, rebuilding the `Response` from `status`, `body` and `headers`. A sixth redirect is not followed: the `Err` keeps that last 3xx response, and its message is `<url>: too many redirects`, naming the URL the program asked for (B-2026-11-15-135). A 301, 302 or 303 redirect repeats the request as a `GET` with no body; a 307 or 308 repeats its method and body. A request still unanswered when the builder's `timeout` has passed, redirects included, is an `Err` with the message `<url>: request timed out after <ms> ms`, naming the URL the program asked for. A `timeout` below 1 ms is refused: `send` returns an `Err` with the message `<url>: timeout must be at least 1 ms` and no response, without connecting, as a socket's `set_read_timeout` refuses one; a program that computes the time left before a deadline gets an error, not a wait with no limit (B-2026-11-15-136). A redirect keeps the request's `Authorization` and `Cookie` headers only while it stays on the original request's origin (scheme, host and port); the first hop anywhere else drops both for the rest of the chain, an `https://` to `http://` downgrade included. `header` compares names without case. Both backends send `User-Agent: kara/<version>` unless the request sets its own, and `Accept: */*`. `Content-Length` is the client's: a request's own is not sent, and the body's length goes in its place, so a program that copies a received request's headers onto one it sends cannot mis-frame its body. Exactly one `Host` is sent: the request's own when it sets one (a virtual host reached by its address), else the URL's host, with its port when it is not the scheme's; a redirect off the original origin drops the request's own `Host` as it drops its credentials. Over HTTP/2 the URL's host is the `:authority` and a request's `Host` is not sent (B-2026-11-17-54, review-thread ruling 2026-11-17). A method is sent as given, and one that is not an HTTP token (an empty one included) is an `Err` with the message `<url>: bad method: invalid HTTP method` on both backends (B-2026-11-17-55). A URL's host may be an IPv6 literal in brackets (`http://[::1]:8080/`); a port over 65535 is a bad URL, an `Err` without connecting; an empty path before a query reads as `/` (`http://h:8080?x=1` asks for `/?x=1`); userinfo (`http://user:pw@h/`) is dropped and sends no `Authorization` (B-2026-11-17-56). The client neither asks for nor decodes compression: a body the server compresses anyway reaches the program as sent (B-2026-11-14-49). `body` is the body decoded as UTF-8, each invalid sequence replaced by U+FFFD, so it is always a valid `String`, and `HttpError`'s `body` is decoded the same way; `bytes` returns the body as it was sent, which is how a program reads a binary or compressed body (B-2026-11-15-8). A request body that is bytes (a binary upload, a protobuf or CBOR body, an object for a store) is set with `RequestBuilder.body_bytes`: the bytes go out as they are, `Content-Length` their count, and no `Content-Type` is added. The last of `body` and `body_bytes` called sets the body, a 307 or 308 redirect repeats it as a `body` one is repeated, and under an override the provider's `Request` carries those bytes; `Client.post` takes text only (review-thread ruling 2026-11-25, B-2026-11-25-80).

**Under an override** ([core semantics §14.12](../core-semantics.md)), `Client.get`, `Client.post` and `RequestBuilder.send` call the `Network` provider's `send(mut ref self, req: Request) -> Result[Response, HttpError]` with the `Request` they describe: the method, the absolute URL, the builder's headers in order and the body (a `get` has none). The builder's timeout is not part of the request. The fake's `Response` (`Response { status: 200, body: .. }`) or `HttpError` comes back as the call's result as it is, without the redirects or the status check of the real client, and its `header` and `headers` find none. A fake states `send` only when it serves HTTP: `NetworkProvider`'s default panics, as its socket methods' do (above).

**HTTPS.** An `https://` URL is fetched over TLS, and the server's certificate must chain to a trusted root. The trusted roots are the Mozilla bundle, built into every program so it needs no system CA store, plus the PEM certificates in the file that the environment variable `KARAC_HTTP_EXTRA_CA` names, for a private CA or a test's own. A certificate that does not verify is an `Err` naming the failure in words (`<url>: TLS handshake failed: invalid peer certificate: it expired at 2026-11-21 10:38:23 UTC (the time now is 2026-11-22 10:38:29 UTC)`, `... it is not valid for "good.test"; its subjectAltName lists only DNS name other.test`, `... it does not chain to a trusted root (...)`); there is no way to turn verification off. A host is matched against the certificate's subjectAltName only, never its subject's common name, a wildcard covering exactly one leftmost label; an IP address host is matched against the IP addresses it lists and is sent no SNI. The client speaks TLS 1.2 and 1.3 and nothing older: a server that offers neither is an `Err` saying so. Certificates signed with SHA-1 or MD5, and RSA keys under 2048 bits, are refused. A `KARAC_HTTP_EXTRA_CA` file that cannot be read, that holds a malformed block, or that holds no certificate at all (an empty file, or a key written in its place) makes every request an `Err` naming the variable, rather than trusting nothing extra in silence (B-2026-11-22-46). Over TLS, a body that runs to the connection's close must end with the server's `close_notify`: one whose connection closes without it may have been cut short by whoever closed it, so it is an `Err` saying so (RFC 8446 §6.1); a body framed by `Content-Length` or chunking is complete when its framing says so (B-2026-11-22-45).

**Proxies.** A request goes through the HTTP proxy the environment names for its URL's scheme: `https_proxy` for an `https://` URL, `http_proxy` for an `http://` one, and `all_proxy` for either when that one is unset. Each variable is also read in upper case; the lower-case one wins, and an empty value counts as unset. The variables are read at each request, not once per program. `no_proxy` lists the hosts that go direct, separated by commas: a domain, which covers its subdomains too, with or without a leading `.` or `*.`; an IP address; a CIDR block; or `*` for every host. A port in an entry is ignored. `localhost` and loopback addresses always go direct. A proxy is `http://[user:password@]host[:port]` or a bare `host:port`, port 80 when absent. Any other scheme, such as `socks5://` or `https://`, or a value that is not a proxy URL, makes the request an `Err` naming the variable (never its value, which can hold a password); the request is never sent direct instead. An `http://` URL goes to the proxy in absolute form. An `https://` URL goes through a `CONNECT` tunnel, and the certificate is checked against the target host exactly as without a proxy, `KARAC_HTTP_EXTRA_CA` included. A user and password in the proxy URL are percent-decoded and sent as `Proxy-Authorization: Basic`. A tunnel the proxy refuses is an `Err` carrying the proxy's status, such as `the proxy refused the tunnel: 407 Proxy Authentication Required`, not a `Response`. Choosing the variable by scheme follows curl and Go. There is no API for proxies yet, such as a per-request `no_proxy`.

## Processes

```kara
fn exit(code: i32) -> Never
fn id() -> i64
```

`exit` is imported by name, `import std.process.{exit};`. It flushes standard output and standard error, then ends the process with `code`. On Unix an exit status is one byte, so a `code` outside `0..=255` ends the process with `1`: a failure never wraps round to a success, as `256` would (B-2026-11-17-63). No `Drop` body, `defer` or `errdefer` runs, in any frame. It declares no effects, since ending the process is not a resource access, and it exists on every target. It may be called anywhere, a `Drop` body and the panic handler included.

`id` is the operating system's id for the running process, an `i64` as `Child.id` is. It is written `process.id()`, or imported by name like `exit`. It declares no effects, since the value is fixed for the life of the process. A common use is a name no other running copy of the program will choose, such as a scratch directory under [`env.temp_dir()`](time-random-env.md#env). On `wasm_wasi` there is no process id: WASI preview 1 has no call that names the process, so `process.id()` panics with `process.id: wasm_wasi has no process ids`, as any other panic does (B-2026-11-27-100).

Exit codes and `main`'s return value are in [design.md §10](../design.md#the-main-function-and-exit-codes).

### Running programs

```kara
import std.process.{Child, Command, ExitStatus, Stdio};

impl Command {
    fn new(program: Str) -> Command
    fn arg(own self, a: Str) -> Command
    fn args(own self, a: Slice[Str]) -> Command
    fn env(own self, key: Str, value: Str) -> Command
    fn env_remove(own self, key: Str) -> Command
    fn env_clear(own self) -> Command
    fn current_dir(own self, path: Str) -> Command
    fn stdin(own self, s: own Stdio) -> Command
    fn stdout(own self, s: own Stdio) -> Command
    fn stderr(own self, s: own Stdio) -> Command

    fn spawn(self) -> Result[Child, IoError] with sends(ProcessTable)
    fn status(self) -> Result[ExitStatus, IoError] with sends(ProcessTable) suspends
    fn output(self) -> Result[Output, IoError] with sends(ProcessTable) suspends
}

struct Output { status: ExitStatus, stdout: Vec[u8], stderr: Vec[u8] }
```

A `Command` describes a program to run. Building one touches nothing; `spawn` starts the program and returns a `Child`, `status` runs it to the end, and `output` runs it to the end and collects everything it wrote. There is no shell: each argument reaches the program as it was given, with no splitting, quoting or globbing. A program name without a `/` is looked up on `PATH` when the command starts: the `PATH` the command's own `env` sets, if it sets one, and otherwise the parent's. `current_dir` does not change that lookup (B-2026-11-17-62). An `env` name that is empty or contains `=` or NUL, or a value or argument that contains NUL, cannot reach a program: `spawn`, `status` and `output` return `Err` with kind `InvalidInput` and start nothing (B-2026-11-17-61). The environment is inherited, changed by `env`, `env_remove` and `env_clear` in the order they were called. On Windows, arguments are quoted by the MSVC C runtime's convention, so a program that parses its command line differently may see different arguments.

`args` takes a `Slice[Str]`, such as `["-l", "-a"]`. To pass a `Vec[String]`, call `arg` for each element:

```kara,uses=l-words-vec
let mut cmd = Command.new("echo");
for w in words {
    cmd = cmd.arg(w);
}
```

`spawn` fails with `NotFound` when there is no such program or working directory, `PermissionDenied` when the program cannot be run, and nothing else: on `wasm_wasi`, which cannot start processes, a program that spawns one is refused at compile time ([design.md §16](../design.md#resources-each-target-provides)). `status` and `output` fail the same ways. They never fail because the program did: a non-zero exit is an `Ok` status.

```kara
import std.io.{File};
import std.process.{ChildStderr, ChildStdout, Stdio};

impl Stdio {
    fn inherit() -> Stdio
    fn null() -> Stdio
    fn piped() -> Stdio
    fn from_file(f: own File) -> Stdio
    fn from_stdout(o: own ChildStdout) -> Stdio
    fn from_stderr(e: own ChildStderr) -> Stdio
}
```

`Stdio` says where one of a child's standard streams goes. `inherit` shares the parent's stream, `null` is the null device (reads see end of file, writes are discarded), and `piped` makes a pipe that the parent takes from the `Child`. `from_file` connects the stream to an open file, which is a shell's `<`, `>`, `>>` and `2>`: open the file the way the redirection needs (`File.create`, or `OpenOptions` with `append` for `>>`). `from_stdout` and `from_stderr` connect it to another child's pipe, which is a shell's `|`. A stream that is not set is inherited, except that `output` pipes stdout and stderr and gives stdin the null device. A command can be run more than once, and each run gets its own copy of a file. A pipe can go to only one child, so running a command a second time with a `from_stdout` stream fails with `InvalidInput`.

`Stdio` is a type with constructors rather than an enum, so it can gain kinds later without breaking a `match`. Before, it was an enum: `karac fix` rewrites `Stdio.Inherit`, `Stdio.Null` and `Stdio.Piped` to the constructors.

```kara
import std.process.{ChildStderr, ChildStdin, ChildStdout, ExitStatus};

impl Child {
    fn id(self) -> i64
    fn wait(self) -> Result[ExitStatus, IoError] with sends(ProcessTable) suspends
    fn try_wait(self) -> Result[Option[ExitStatus], IoError] with sends(ProcessTable)
    fn kill(self) -> Result[(), IoError] with sends(ProcessTable)
    fn wait_with_output(own self) -> Result[Output, IoError] with sends(ProcessTable) suspends
    fn stdin(self) -> Option[ChildStdin]
    fn stdout(self) -> Option[ChildStdout]
    fn stderr(self) -> Option[ChildStderr]
}
```

`wait` blocks until the child ends; inside a task it suspends the task instead, so the program's other tasks run meanwhile (measured with one worker thread, 2026-11-16). `status`, `output` and `wait_with_output` do the same: inside a task, `wait_with_output` (and so `output`) waits and reads on a helper thread, and the task suspends until it has the whole output (B-2026-11-27-75). If the parent has not taken a piped stdin, `wait` closes it first, so a child that reads until end of file can finish. Once the child has ended, waiting again returns the same status. `try_wait` returns `None` while the child runs. `kill` ends the child (`SIGKILL` on Unix, `TerminateProcess` on Windows), and the child must still be waited for. `wait_with_output` waits and collects the stdout and stderr pipes the parent has not taken. It reads both at once, so a child that fills one pipe while the parent reads the other cannot deadlock. `stdin`, `stdout` and `stderr` hand over a piped stream's handle the first time they are called, and return `None` after that or when the stream was not piped.

Dropping a `Child` neither kills nor waits for it: the process keeps running, and on Unix it stays in the process table until the parent exits. Wait for every child you start. The pipes that were not taken close when the `Child` is dropped.

```kara
impl ChildStdout {        // ChildStderr has the same methods
    fn read(self, buf: mut Slice[u8]) -> Result[i64, IoError] with receives(self) suspends
    fn read_exact(self, buf: mut Slice[u8]) -> Result[(), IoError] with receives(self) suspends
    fn read_to_end(self, buf: mut ref Vec[u8]) -> Result[i64, IoError] with receives(self) suspends
    fn read_to_string(self, buf: mut ref String) -> Result[i64, IoError] with receives(self) suspends
}

impl ChildStdin {
    fn write(self, buf: Slice[u8]) -> Result[i64, IoError] with sends(self) suspends
    fn write_all(self, buf: Slice[u8]) -> Result[(), IoError] with sends(self) suspends
    fn flush(self) -> Result[(), IoError] with sends(self) blocks
    fn close(self) -> Result[(), IoError] with sends(self)
}
```

The pipe handles read and write bytes as `File` does, and a `BufReader` or `BufWriter` takes one as it takes a `File`: `BufReader.new(child.stdout().unwrap()).lines()` reads a child's output line by line. `read` waits for at least one byte and returns 0 when the child has closed its end. `read_to_end` and `read_to_string` append everything up to end of file and return the count. `read_to_string` fails with `InvalidUtf8` when the bytes are not UTF-8, and leaves `buf` unchanged when it does. Inside a task, a `read` with nothing to read suspends its task until the child writes or closes its end, and `read_to_end` and `read_to_string` suspend it until end of file, taking in what arrives meanwhile. A `write` to a full pipe suspends its task until the child reads, and `write_all` suspends it at each write that finds the pipe full. A `BufReader` or `BufWriter` over a pipe does the same (B-2026-11-27-76): a buffered read suspends its task until the pipe holds what it needs (some bytes, a line, or the end), and a buffered write or `flush` that has to write to a full pipe suspends it until the child reads. A write that fits in the buffer writes nothing to the pipe and never waits. Each pipe is its own resource, so reading one child's stdout does not conflict with writing another child's stdin. A pipe's effects are rooted at it ([Value-rooted resources](../design.md#value-rooted-resources)): a function that reads a pipe it was passed as `p` declares `receives(p)`, and one that reads the stdout of a child it spawned itself declares no pipe effect, only `sends(ProcessTable)` and `suspends`. A function type's clause, whose parameters have no names, writes some pipe as `ChildPipe`, a prelude resource (`Fn(ref ChildStdout) -> String with receives(ChildPipe) suspends`), as it writes some channel as `Channel`. Dropping a `ChildStdin` closes the pipe, which the child reads as end of file. `close` does the same thing explicitly. Closing twice is `Ok`, and a write after closing fails with `InvalidInput`.

A child that writes more than a pipe holds (64 KiB on Linux) blocks until the parent reads. A parent that writes to a child's stdin and only then reads its stdout can deadlock with it. Use `output` or `wait_with_output` to read both streams of a child together, or write and read from separate tasks.

```kara
impl ExitStatus {
    fn success(self) -> bool
    fn code(self) -> Option[i32]
    fn signal(self) -> Option[i32]
}
```

`success` is true when the child exited with code 0. `code` is the exit code, or `None` when a signal ended the child. `signal` is that signal on Unix, and is always `None` on Windows. A shell's `$?` is `code`, or 128 plus `signal`. `ExitStatus` is `Copy`. Its fields are not part of the API: the earlier `code` and `success` fields are now methods, and `karac check` says so where one is read.

The shell pipeline `ls | wc -l`:

```kara
import std.process.{Command, Stdio};

fn count_entries() -> Result[String, IoError] {
    let ls = Command.new("ls").stdout(Stdio.piped()).spawn()?;
    let wc = Command.new("wc").arg("-l")
        .stdin(Stdio.from_stdout(ls.stdout().unwrap()))
        .stdout(Stdio.piped())
        .spawn()?;
    let out = wc.wait_with_output()?;
    ls.wait()?;
    Ok(String.from_utf8(out.stdout).unwrap_or(String.new()))
}
```

Signals other than `kill`, process groups, pseudo-terminals, detached daemons, a free-standing pipe pair, and non-UTF-8 arguments and environment are not in v1; see [deferred.md](../deferred.md#processes-beyond-v1).

## Examples

A guessing-game skeleton:

```kara
fn main() -> Result[(), IoError] {
    print("Guess: ");
    stdout.flush();
    let line = stdin.read_line()?;
    match i64.parse(line.trim()) {
        Ok(guess) => println(f"You guessed {guess}"),
        Err(_) => println("not a number"),
    }
    Ok(())
}
```

Its inferred effects are `allocates(Heap), writes(Stdin), writes(Stdout), blocks`. Like any private function, `main` has its effects inferred ([design.md §12](../design.md#12-effects)). It has no `panics`: `parse` returns a `Result` that the `match` handles, and `?` propagates rather than panicking. `blocks` comes from the stdin read, which parks the thread until input or end of file arrives, and `allocates(Heap)` from the line read and the formatted reply (default-permitted, so a declaration need not name it).

A command-line tool skeleton:

```kara,exit=1
fn main() -> Result[(), IoError] {
    let args = env.args();
    if args.len() < 2 {
        eprintln("usage: tool <path>");
        return Err(IoError.Other("missing argument"));
    }
    let content = fs.read_to_string(args[1])?;
    println(content);
    Ok(())
}
```

Its inferred effects are `allocates(Heap), reads(Env), reads(FileSystem), writes(Stdout), writes(Stderr), blocks, panics`. The `blocks` comes from the file read, the `allocates(Heap)` from the arguments and the file's text, and the `panics` from the `args[1]` index.
