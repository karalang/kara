//! `std.process` for the MIR backend (B-2026-10-15-6, docs/library/io.md
//! § Processes). A `Stdio`, a child and each pipe taken off it are boxes
//! behind one-word handles, which compiled code drops through the `_free`
//! entries. The reference semantics are the MIR interpreter's
//! `process_method` (`src/mir/interp.rs`), which keeps the same state in
//! tables. Results report as `karac_mir_fs` does ([`crate::mir_io`]).

use std::io::{Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout};

use crate::mir::RawVec;
use crate::mir_io::{io_error_code, push_bytes, string_of};

/// What a `Stdio` connects a stream to. A pipe goes to the first child
/// spawned with it.
enum StdioCfg {
    Inherit,
    Null,
    Piped,
    File(std::fs::File),
    Out(Option<ChildStdout>),
    Err(Option<ChildStderr>),
}

/// Ignores `SIGPIPE`, once, before the first child with a piped stdin
/// starts. A write to that pipe after the child exits then fails with
/// `BrokenPipe`, as it does on the MIR interpreter, where Rust's own start
/// up ignores the signal; a compiled `main` skips that start up, so the
/// write killed the program (exit 141). The child gets the default back
/// (std's `Command` resets it before `exec`).
fn ignore_sigpipe() {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            extern "C" {
                fn signal(sig: i32, handler: usize) -> usize;
            }
            const SIGPIPE: i32 = 13;
            const SIG_IGN: usize = 1;
            // SAFETY: setting a disposition, with no handler to run.
            unsafe {
                signal(SIGPIPE, SIG_IGN);
            }
        });
    }
}

/// A spawned child, and the descriptor its `wait` readiness loop waits on
/// ([`karac_mir_child`] op 8): -2 until asked, -1 when there is none.
/// `child` is `None` once `wait_with_output` took it.
struct Kid {
    child: Option<Child>,
    wait_fd: i32,
}

impl Drop for Kid {
    fn drop(&mut self) {
        #[cfg(all(feature = "net", unix))]
        if self.wait_fd >= 0 {
            crate::mir_sock::close(self.wait_fd);
        }
    }
}

/// A pipe taken off a child. A closed stdin is `In(None)`.
enum Pipe {
    Out(ChildStdout),
    Err(ChildStderr),
    In(Option<ChildStdin>),
}

/// A closed stdin pipe given to a `BufWriter`: every write fails, as a
/// write to the pipe itself does.
struct ClosedPipe;

impl Write for ClosedPipe {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))
    }
}

/// The stream of the pipe at `handle`, which this takes (B-2026-10-15-44:
/// `BufReader.new(child.stdout().unwrap())`): a stdout or stderr pipe as a
/// reader, a stdin pipe as a writer.
///
/// # Safety
/// `handle` came from [`karac_mir_child`] and is not used again.
pub(crate) unsafe fn take_pipe(
    handle: *mut std::ffi::c_void,
) -> Result<Box<dyn Read>, Box<dyn Write>> {
    // SAFETY: the caller's contract.
    match *unsafe { Box::from_raw(handle.cast::<Pipe>()) } {
        Pipe::Out(o) => Ok(waiting(o)),
        Pipe::Err(e) => Ok(waiting(e)),
        Pipe::In(Some(w)) => Err(waiting_out(w)),
        Pipe::In(None) => Err(Box::new(ClosedPipe)),
    }
}

/// The descriptor of the pipe at `handle`, which this takes, for a buffer
/// that parks its task on it (B-2026-11-27-76): a stdout or stderr pipe's
/// for a `BufReader`, an open stdin pipe's for a `BufWriter`. `None`, the
/// pipe left as it was, for a closed stdin. The descriptor stays
/// non-blocking.
///
/// # Safety
/// `handle` came from [`karac_mir_child`]; when this returns `Some`, it is
/// not used again.
#[cfg(all(feature = "net", unix))]
pub(crate) unsafe fn take_pipe_fd(handle: *mut std::ffi::c_void) -> Option<std::os::fd::RawFd> {
    use std::os::fd::IntoRawFd;
    // SAFETY: the caller's contract.
    if matches!(unsafe { &*handle.cast::<Pipe>() }, Pipe::In(None)) {
        return None;
    }
    // SAFETY: the caller's contract.
    Some(match *unsafe { Box::from_raw(handle.cast::<Pipe>()) } {
        Pipe::Out(o) => o.into_raw_fd(),
        Pipe::Err(e) => e.into_raw_fd(),
        Pipe::In(Some(w)) => w.into_raw_fd(),
        Pipe::In(None) => unreachable!("answered above"),
    })
}

/// A read pipe end as a blocking stream: the descriptor is non-blocking
/// (the reactor contract, `mir_task.rs`), so a read that would block
/// waits for it.
fn waiting<T: Read + 'static + WaitFd>(r: T) -> Box<dyn Read> {
    #[cfg(all(feature = "net", unix))]
    return Box::new(crate::mir_sock::Waiting(r));
    #[cfg(not(all(feature = "net", unix)))]
    Box::new(r)
}

/// [`waiting`] for the write end.
fn waiting_out<T: Write + 'static + WaitFd>(w: T) -> Box<dyn Write> {
    #[cfg(all(feature = "net", unix))]
    return Box::new(crate::mir_sock::Waiting(w));
    #[cfg(not(all(feature = "net", unix)))]
    Box::new(w)
}

/// A pipe end with a descriptor to wait on, where there is a reactor.
#[cfg(all(feature = "net", unix))]
trait WaitFd: std::os::fd::AsFd {}
#[cfg(all(feature = "net", unix))]
impl<T: std::os::fd::AsFd> WaitFd for T {}
#[cfg(not(all(feature = "net", unix)))]
trait WaitFd {}
#[cfg(not(all(feature = "net", unix)))]
impl<T> WaitFd for T {}

/// Makes a spawned child's pipe ends non-blocking, as the reactor
/// contract has every descriptor the natives hand out.
#[cfg(all(feature = "net", unix))]
fn nonblocking_pipes(c: &Child) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fds = [
        c.stdin.as_ref().map(|p| p.as_raw_fd()),
        c.stdout.as_ref().map(|p| p.as_raw_fd()),
        c.stderr.as_ref().map(|p| p.as_raw_fd()),
    ];
    for fd in fds.into_iter().flatten() {
        crate::mir_sock::set_blocking(fd, false)?;
    }
    Ok(())
}

/// Makes a child's pipe ends blocking again, for std's own reads.
#[cfg(all(feature = "net", unix))]
fn blocking_pipes(c: &Child) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fds = [
        c.stdout.as_ref().map(|p| p.as_raw_fd()),
        c.stderr.as_ref().map(|p| p.as_raw_fd()),
    ];
    for fd in fds.into_iter().flatten() {
        crate::mir_sock::set_blocking(fd, true)?;
    }
    Ok(())
}

/// A pipe given to another child as its stream blocks again: the two
/// ends share one open file description, and the child expects a
/// blocking one.
#[cfg(all(feature = "net", unix))]
fn blocking<T: std::os::fd::AsRawFd>(p: T) -> std::io::Result<T> {
    crate::mir_sock::set_blocking(p.as_raw_fd(), true)?;
    Ok(p)
}
#[cfg(not(all(feature = "net", unix)))]
fn blocking<T>(p: T) -> std::io::Result<T> {
    Ok(p)
}

/// An `EnvVar` as compiled code lays it out: `op` 0 sets `key`, 1 removes
/// it, 2 clears the environment.
#[repr(C)]
pub struct EnvVar {
    key: RawVec,
    value: RawVec,
    op: i64,
}

/// The text of a `String`.
///
/// # Safety
/// `s` is a live `String`.
unsafe fn text(s: *const RawVec) -> String {
    // SAFETY: the caller's contract.
    let s = unsafe { &*s };
    if s.ptr.is_null() || s.len == 0 {
        return String::new();
    }
    // SAFETY: a live `String` holds `len` bytes.
    let b = unsafe { std::slice::from_raw_parts(s.ptr, s.len) };
    String::from_utf8_lossy(b).into_owned()
}

/// `ExitStatus` packed into a word: `(code << 16) | (signal << 2) |
/// (exited << 1)`, the low bit left for `try_wait`'s "present".
fn pack(s: std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    let (exited, code, signal) = {
        use std::os::unix::process::ExitStatusExt;
        match s.code() {
            Some(c) => (1, i64::from(c), 0),
            None => (0, -1, i64::from(s.signal().unwrap_or(0))),
        }
    };
    #[cfg(not(unix))]
    let (exited, code, signal) = (1, i64::from(s.code().unwrap_or(-1)), 0);
    (code << 16) | ((signal & 0x3fff) << 2) | (exited << 1)
}

/// The result of `f`: success writes its value and returns -1.
///
/// # Safety
/// `value` is writable for an `i64` and `msg` for a `String`.
unsafe fn report(r: std::io::Result<i64>, value: *mut i64, msg: *mut RawVec) -> i32 {
    match r {
        Ok(v) => {
            // SAFETY: the caller's contract.
            unsafe { value.write(v) };
            -1
        }
        // SAFETY: the caller's contract.
        Err(e) => unsafe { io_error_code(&e, msg) },
    }
}

/// A new `Stdio`: `kind` 0 inherit, 1 null, 2 piped, 3 the `File` at
/// `handle`, 4 the `ChildStdout` or `ChildStderr` pipe at `handle`. It
/// takes the handle.
///
/// # Safety
/// `handle` is a live handle of the kind's type for kinds 3 and 4.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_stdio(
    kind: i32,
    handle: *mut std::ffi::c_void,
) -> *mut std::ffi::c_void {
    let cfg = match kind {
        0 => StdioCfg::Inherit,
        1 => StdioCfg::Null,
        2 => StdioCfg::Piped,
        // A file a `FileSystem` provider opened has no descriptor for the
        // child (core semantics §14.11).
        3 if crate::fs_provider::is_provided(handle.cast()) => {
            crate::fatal::write_stderr(
                b"error: Stdio.from_file of a file a FileSystem provider opened; \
                  a child process can only use a file the OS opened\n",
            );
            std::process::exit(101);
        }
        // SAFETY: the caller's contract.
        3 => StdioCfg::File(unsafe { crate::file::take_file(handle.cast()) }),
        // SAFETY: the caller's contract.
        _ => match *unsafe { Box::from_raw(handle.cast::<Pipe>()) } {
            Pipe::Out(o) => StdioCfg::Out(Some(o)),
            Pipe::Err(e) => StdioCfg::Err(Some(e)),
            Pipe::In(_) => StdioCfg::Null,
        },
    };
    Box::into_raw(Box::new(cfg)).cast()
}

/// Drops a `Stdio`.
///
/// # Safety
/// `handle` came from [`karac_mir_stdio`] and is dropped once.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_stdio_free(handle: *mut std::ffi::c_void) {
    if !handle.is_null() {
        // SAFETY: the caller's contract.
        drop(unsafe { Box::from_raw(handle.cast::<StdioCfg>()) });
    }
}

/// The `std::process::Stdio` the `Stdio` at `handle` stands for.
///
/// # Safety
/// `handle` is a live `Stdio`.
unsafe fn to_std(handle: *mut std::ffi::c_void) -> std::io::Result<std::process::Stdio> {
    use std::process::Stdio;
    let given = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "this pipe was already given to a child",
        )
    };
    // SAFETY: the caller's contract.
    Ok(match unsafe { &mut *handle.cast::<StdioCfg>() } {
        StdioCfg::Inherit => Stdio::inherit(),
        StdioCfg::Null => Stdio::null(),
        StdioCfg::Piped => Stdio::piped(),
        StdioCfg::File(f) => Stdio::from(f.try_clone()?),
        StdioCfg::Out(o) => Stdio::from(blocking(o.take().ok_or_else(given)?)?),
        StdioCfg::Err(e) => Stdio::from(blocking(e.take().ok_or_else(given)?)?),
    })
}

/// `Command.spawn` (`output` 0) and `Command.output` (1): the program, its
/// `args_len` arguments at `args`, its `env_len` environment changes at
/// `env`, its working directory (`dir`, null for the parent's) and the
/// `Stdio` of each stream (null when unset: inherited for `spawn`; for
/// `output`, stdout and stderr piped and stdin the null device). `spawn`
/// leaves the child's handle in `*value`; `output` leaves the packed status
/// there and the bytes the child wrote at `out` and `err`.
///
/// # Safety
/// Each pointer is valid for what it holds; `out` and `err` are writable
/// for a `String` each when `output` is 1; `value` and `msg` as
/// `karac_mir_fs` has them.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_command(
    prog: *const RawVec,
    args: *const RawVec,
    args_len: i64,
    env: *const EnvVar,
    env_len: i64,
    dir: *const RawVec,
    stdio: *const *mut std::ffi::c_void,
    output: i32,
    value: *mut i64,
    out: *mut RawVec,
    err: *mut RawVec,
    msg: *mut RawVec,
) -> i32 {
    // SAFETY: the caller's contract.
    let mut cmd = std::process::Command::new(unsafe { text(prog) });
    for i in 0..usize::try_from(args_len).unwrap_or(0) {
        // SAFETY: `args` holds `args_len` `String`s.
        cmd.arg(unsafe { text(args.add(i)) });
    }
    for i in 0..usize::try_from(env_len).unwrap_or(0) {
        // SAFETY: `env` holds `env_len` `EnvVar`s.
        let e = unsafe { &*env.add(i) };
        // SAFETY: an `EnvVar`'s fields are live `String`s.
        let (k, v) = unsafe { (text(&e.key), text(&e.value)) };
        // A name or value no environment can hold starts nothing (io.md §
        // Running programs, B-2026-11-17-61): Rust's `Command` passed `A=B`
        // and an empty name on, corrupted.
        if e.op == 0 && (k.is_empty() || k.contains(['=', '\0']) || v.contains('\0')) {
            let e = std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an environment name is empty or holds `=` or NUL, or a value holds NUL",
            );
            // SAFETY: the caller's contract.
            return unsafe { io_error_code(&e, msg) };
        }
        match e.op {
            0 => cmd.env(k, v),
            1 => cmd.env_remove(k),
            _ => cmd.env_clear(),
        };
    }
    if !dir.is_null() {
        // SAFETY: the caller's contract.
        cmd.current_dir(unsafe { text(dir) });
    }
    let mut stdin_piped = false;
    for i in 0..3 {
        // SAFETY: `stdio` holds three handles.
        let h = unsafe { *stdio.add(i) };
        // SAFETY: a non-null entry is a live `Stdio`.
        let piped = !h.is_null() && matches!(unsafe { &*h.cast::<StdioCfg>() }, StdioCfg::Piped);
        let cfg = if !h.is_null() {
            // SAFETY: a non-null entry is a live `Stdio`.
            match unsafe { to_std(h) } {
                Ok(s) => s,
                // SAFETY: the caller's contract.
                Err(e) => return unsafe { io_error_code(&e, msg) },
            }
        } else if output == 0 {
            continue;
        } else if i == 0 {
            std::process::Stdio::null()
        } else {
            std::process::Stdio::piped()
        };
        stdin_piped |= i == 0 && piped;
        match i {
            0 => cmd.stdin(cfg),
            1 => cmd.stdout(cfg),
            _ => cmd.stderr(cfg),
        };
    }
    // The child writes to the same streams, so what the program printed
    // before it goes out first (docs/library/io.md § Buffering).
    crate::mir::out_flush();
    if stdin_piped {
        ignore_sigpipe();
    }
    let res = spawn_checked(&mut cmd).and_then(|child| {
        // `spawn` (0), and `output`'s own spawn (2), which hands the child
        // to its `wait_with_output`.
        if output != 1 {
            #[cfg(all(feature = "net", unix))]
            nonblocking_pipes(&child)?;
            let kid = Kid {
                child: Some(child),
                wait_fd: -2,
            };
            return Ok(Box::into_raw(Box::new(kid)) as i64);
        }
        let o = child.wait_with_output()?;
        // SAFETY: the caller's contract.
        unsafe {
            string_of(out, &o.stdout);
            string_of(err, &o.stderr);
        }
        Ok(pack(o.status))
    });
    // SAFETY: the caller's contract.
    unsafe { report(res, value, msg) }
}

/// `cmd.spawn()`, failing as io.md § Running programs names it
/// ([`spawn_error`]), and on macOS refusing first a program the kernel
/// cannot exec ([`unrunnable_program`]).
fn spawn_checked(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    #[cfg(unix)]
    if cfg!(target_os = "macos") && unrunnable_program(cmd) {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    cmd.spawn().map_err(spawn_error)
}

/// Whether `cmd`'s program is a file the kernel cannot exec: one whose
/// first bytes are neither `#!` nor a Mach-O magic ([`runnable_head`]).
/// macOS's `posix_spawnp`, which `std::process::Command` uses there, runs
/// such a file (`ENOEXEC`) as a `/bin/sh` script, as `execvp` does, so a
/// program that cannot be run started a shell (exit 127) where io.md says
/// `spawn` fails with `PermissionDenied` (B-2026-11-17-61). Linux's
/// `posix_spawn` reports `ENOEXEC` itself, so this is asked on macOS only.
/// The program is found as `spawn` finds it: a name with a `/` as written,
/// any other on the `PATH` the command's own `env` sets, or else the
/// parent's (B-2026-11-17-62); one not found is left to `spawn`. Its twin
/// is in `src/mir/interp.rs`.
#[cfg(unix)]
fn unrunnable_program(cmd: &std::process::Command) -> bool {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let prog = cmd.get_program();
    let path = if prog.as_bytes().contains(&b'/') {
        Some(std::path::PathBuf::from(prog))
    } else {
        let mut search = std::env::var_os("PATH");
        for (k, v) in cmd.get_envs() {
            if k == "PATH" {
                search = v.map(|v| v.to_os_string());
            }
        }
        search.and_then(|p| {
            std::env::split_paths(&p).map(|d| d.join(prog)).find(|c| {
                std::fs::metadata(c)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        })
    };
    let Some(path) = path else {
        return false;
    };
    let Ok(mut f) = std::fs::File::open(&path) else {
        return false;
    };
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut head = [0u8; 4];
    let mut n = 0;
    while let Some(rest) = head.get_mut(n..).filter(|r| !r.is_empty()) {
        match f.read(rest) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    !runnable_head(head.get(..n).unwrap_or_default())
}

/// Whether a file starting with `head` (its first four bytes, or fewer
/// when it is shorter) is one macOS's kernel can exec: a `#!` script, or a
/// Mach-O image, thin (`MH_MAGIC` / `MH_MAGIC_64`, in either byte order) or
/// universal (`FAT_MAGIC` / `FAT_MAGIC_64`, as `/usr/bin`'s tools are).
#[cfg(unix)]
fn runnable_head(head: &[u8]) -> bool {
    const MACHO: [[u8; 4]; 6] = [
        [0xfe, 0xed, 0xfa, 0xce],
        [0xce, 0xfa, 0xed, 0xfe],
        [0xfe, 0xed, 0xfa, 0xcf],
        [0xcf, 0xfa, 0xed, 0xfe],
        [0xca, 0xfe, 0xba, 0xbe],
        [0xca, 0xfe, 0xba, 0xbf],
    ];
    head.starts_with(b"#!") || MACHO.iter().any(|m| head == m)
}

/// A failed `spawn` as io.md § Running programs names it: a program the
/// system cannot run (`ENOEXEC`) is `PermissionDenied`, and a working
/// directory that is not a directory (`ENOTDIR`) is `NotFound`, where both
/// were `Other` (B-2026-11-17-61).
fn spawn_error(e: std::io::Error) -> std::io::Error {
    // ENOEXEC and ENOTDIR are 8 and 20 on Linux and macOS alike; Windows
    // numbers its errors otherwise.
    match e.raw_os_error() {
        Some(8) if cfg!(unix) => std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        Some(20) if cfg!(unix) => std::io::Error::from(std::io::ErrorKind::NotFound),
        _ => e,
    }
}

/// A `Child`'s methods on the child at `handle`: `wait` (op 0) and
/// `try_wait` (1), the status packed into `*value` (for `try_wait`, with
/// its low bit set when the child has ended); `kill` (2);
/// `wait_with_output` (3), as `output` in [`karac_mir_command`]; `id` (4);
/// taking its stdin (5), stdout (6) or stderr (7) pipe, a handle in
/// `*value` or 0; and the descriptor `wait`'s readiness loop waits
/// readable on (8, -1 for none). Armed (`mir_sock.rs`), `wait` answers
/// `IO_NOT_READY` while the child runs.
///
/// # Safety
/// `handle` is a live child; `out` and `err` as in [`karac_mir_command`]
/// for op 3; `value` and `msg` as `karac_mir_fs` has them.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_child(
    op: i32,
    handle: *mut std::ffi::c_void,
    value: *mut i64,
    out: *mut RawVec,
    err: *mut RawVec,
    msg: *mut RawVec,
) -> i32 {
    // SAFETY: the caller's contract.
    let kid = unsafe { &mut *handle.cast::<Kid>() };
    #[cfg(all(feature = "net", unix))]
    let armed = crate::mir_sock::take_armed();
    #[cfg(not(all(feature = "net", unix)))]
    let armed = false;
    #[cfg(all(feature = "net", unix))]
    let output = if op == 3 {
        output_wait::take_answer()
    } else {
        None
    };
    #[cfg(not(all(feature = "net", unix)))]
    let output: Option<std::io::Result<std::process::Output>> = None;
    let slot = &mut kid.child;
    // `wait_with_output` whose `__ready` handed the child to a helper
    // ([`output_wait`]): what that came to.
    if let Some(got) = output {
        let res = got.map(|o| {
            // SAFETY: the caller's contract.
            unsafe {
                string_of(out, &o.stdout);
                string_of(err, &o.stderr);
            }
            pack(o.status)
        });
        // SAFETY: the caller's contract.
        return unsafe { report(res, value, msg) };
    }
    let Some(child) = slot.as_mut() else {
        let gone = std::io::Error::other("the child was already waited for with its output");
        // SAFETY: the caller's contract.
        return unsafe { io_error_code(&gone, msg) };
    };
    let pipe = |p: Option<Pipe>| -> i64 { p.map_or(0, |p| Box::into_raw(Box::new(p)) as i64) };
    let res = match op {
        0 => {
            // A held stdin closes first, so the child can see the end of
            // its input.
            child.stdin = None;
            if armed {
                match child.try_wait() {
                    Ok(None) => {
                        // SAFETY: the caller's contract.
                        unsafe { *value = 0 };
                        crate::mir_task::set_again();
                        return NOT_READY;
                    }
                    r => r.map(|s| pack(s.expect("matched above"))),
                }
            } else {
                child.wait().map(pack)
            }
        }
        1 => child.try_wait().map(|s| s.map_or(0, |s| pack(s) | 1)),
        2 => child.kill().map(|()| 0),
        3 => {
            // std reads a lone pipe with a plain `read_to_end`, which a
            // non-blocking end would fail with `WouldBlock`.
            #[cfg(all(feature = "net", unix))]
            if let Err(e) = blocking_pipes(child) {
                // SAFETY: the caller's contract.
                return unsafe { io_error_code(&e, msg) };
            }
            let child = slot.take().expect("checked above");
            child.wait_with_output().map(|o| {
                // SAFETY: the caller's contract.
                unsafe {
                    string_of(out, &o.stdout);
                    string_of(err, &o.stderr);
                }
                pack(o.status)
            })
        }
        4 => Ok(i64::from(child.id())),
        5 => Ok(pipe(child.stdin.take().map(|p| Pipe::In(Some(p))))),
        6 => Ok(pipe(child.stdout.take().map(Pipe::Out))),
        7 => Ok(pipe(child.stderr.take().map(Pipe::Err))),
        _ => Ok(wait_fd(kid)),
    };
    // SAFETY: the caller's contract.
    unsafe { report(res, value, msg) }
}

/// The descriptor that turns readable once `kid` exits, opened on first
/// ask: -1 when there is none, or once `wait_with_output` took the child.
fn wait_fd(kid: &mut Kid) -> i64 {
    if kid.wait_fd == -2 {
        #[cfg(all(feature = "net", unix))]
        let fd = kid
            .child
            .as_ref()
            .map_or(-1, |c| crate::mir_sock::child_wait_fd(c.id()));
        #[cfg(not(all(feature = "net", unix)))]
        let fd = -1;
        kid.wait_fd = fd;
    }
    i64::from(kid.wait_fd)
}

/// `Child.wait`'s readiness: the descriptor of [`karac_mir_child`]'s op 8,
/// for `__ready` to wait readable on.
///
/// # Safety
/// `handle` is a live child.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_child_wait_fd(handle: *mut std::ffi::c_void) -> i64 {
    // SAFETY: the caller's contract.
    let kid = unsafe { &mut *handle.cast::<Kid>() };
    // The `wait` this guards closes a held stdin first; so does its
    // readiness, or a child reading to the end of its input never exits.
    if let Some(c) = kid.child.as_mut() {
        c.stdin = None;
    }
    wait_fd(kid)
}

/// Drops a child: it neither waits for nor kills the process, and closes
/// the pipes not taken off it.
///
/// # Safety
/// `handle` came from [`karac_mir_command`] and is dropped once.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_child_free(handle: *mut std::ffi::c_void) {
    if !handle.is_null() {
        // SAFETY: the caller's contract.
        drop(unsafe { Box::from_raw(handle.cast::<Kid>()) });
    }
}

/// A pipe's methods on the pipe at `handle`: `read` (op 0) into
/// `ptr[..len]`; `read_to_end` (1) and `read_to_string` (2), appending to
/// the `Vec[u8]` or `String` at `ptr` (nothing, for text that is not
/// UTF-8); `write` (3) and `write_all` (4) of `ptr[..len]`; `flush` (5);
/// `close` (6). A count lands in `*value`.
///
/// # Safety
/// `handle` is a live pipe; `ptr` holds what its op reads or writes;
/// `value` and `msg` as `karac_mir_fs` has them.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_pipe(
    op: i32,
    handle: *mut std::ffi::c_void,
    ptr: *mut u8,
    len: i64,
    value: *mut i64,
    msg: *mut RawVec,
) -> i32 {
    // SAFETY: the caller's contract.
    let pipe = unsafe { &mut *handle.cast::<Pipe>() };
    let n = usize::try_from(len).unwrap_or(0);
    // What a waiting `read_to_end`'s readiness already read comes first.
    let mut ahead = if op == 1 || op == 2 {
        take_drained(handle)
    } else {
        Vec::new()
    };
    #[cfg(all(feature = "net", unix))]
    {
        // SAFETY: the caller's contract.
        if let Some(code) = unsafe { pipe_unix(pipe, op, ptr, n, &mut ahead, value, msg) } {
            return code;
        }
    }
    let res: std::io::Result<i64> = match pipe {
        // SAFETY: the caller's contract.
        Pipe::Out(o) if op <= 2 => unsafe { read_op(o, op, ptr, n, &mut ahead) },
        // SAFETY: the caller's contract.
        Pipe::Err(e) if op <= 2 => unsafe { read_op(e, op, ptr, n, &mut ahead) },
        Pipe::In(w) if op == 6 => {
            *w = None;
            Ok(0)
        }
        Pipe::In(w) if (3..=5).contains(&op) => match w.as_mut() {
            None => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
            Some(w) if op == 5 => w.flush().map(|()| 0),
            Some(w) => {
                let b = if ptr.is_null() || n == 0 {
                    &[][..]
                } else {
                    // SAFETY: the caller's contract.
                    unsafe { std::slice::from_raw_parts(ptr, n) }
                };
                if op == 3 {
                    w.write(b).map(|k| k as i64)
                } else {
                    w.write_all(b).map(|()| 0)
                }
            }
        },
        _ => Err(std::io::Error::other("a pipe of the other direction")),
    };
    // SAFETY: the caller's contract.
    unsafe { report(res, value, msg) }
}

/// [`karac_mir_pipe`]'s calls on a non-blocking pipe end, under the
/// reactor contract (`mir_sock.rs`): `read` (0) and `write` (3) answer
/// `IO_NOT_READY` when armed and they would block, and every other call
/// waits for the descriptor as it must. `None` leaves a closed stdin and
/// `close` to the caller.
///
/// # Safety
/// As [`karac_mir_pipe`].
#[cfg(all(feature = "net", unix))]
unsafe fn pipe_unix(
    pipe: &mut Pipe,
    op: i32,
    ptr: *mut u8,
    n: usize,
    ahead: &mut Vec<u8>,
    value: *mut i64,
    msg: *mut RawVec,
) -> Option<i32> {
    use crate::mir_sock::{self as sock, Got, Waiting};
    use std::os::fd::AsRawFd;
    let armed = sock::take_armed();
    // SAFETY: the caller's contract.
    let buf = || unsafe {
        if ptr.is_null() || n == 0 {
            &mut [][..]
        } else {
            std::slice::from_raw_parts_mut(ptr, n)
        }
    };
    let got = match pipe {
        Pipe::Out(o) if op == 0 => sock::drive_for(o.as_raw_fd(), false, armed, -1, || {
            o.read(buf()).map(|k| k as i64)
        }),
        Pipe::Err(e) if op == 0 => sock::drive_for(e.as_raw_fd(), false, armed, -1, || {
            e.read(buf()).map(|k| k as i64)
        }),
        // SAFETY: the caller's contract.
        Pipe::Out(o) if op <= 2 => match unsafe { read_op(&mut Waiting(o), op, ptr, n, ahead) } {
            Ok(k) => Got::Done(k),
            Err(e) => Got::Fail(e),
        },
        // SAFETY: the caller's contract.
        Pipe::Err(e) if op <= 2 => match unsafe { read_op(&mut Waiting(e), op, ptr, n, ahead) } {
            Ok(k) => Got::Done(k),
            Err(e) => Got::Fail(e),
        },
        Pipe::In(Some(w)) if op == 3 => sock::drive_for(w.as_raw_fd(), true, armed, -1, || {
            w.write(buf()).map(|k| k as i64)
        }),
        Pipe::In(Some(w)) if op == 4 => match Waiting(w).write_all(buf()) {
            Ok(()) => Got::Done(0),
            Err(e) => Got::Fail(e),
        },
        _ => return None,
    };
    let res = match got {
        Got::Done(k) => Ok(k),
        Got::NotReady => {
            // SAFETY: the caller's contract.
            unsafe { *value = 0 };
            return Some(NOT_READY);
        }
        Got::Fail(e) => Err(e),
    };
    // SAFETY: the caller's contract.
    Some(unsafe { report(res, value, msg) })
}

/// What a waiting `read_to_end`'s `__ready` drained off a pipe, by the
/// pipe's handle, which that `read_to_end` returns ahead of the rest.
static DRAINED: std::sync::Mutex<Vec<(usize, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());

/// The bytes [`karac_mir_ready_pipe`] drained off the pipe at `handle`.
fn take_drained(handle: *mut std::ffi::c_void) -> Vec<u8> {
    let mut d = DRAINED.lock().unwrap_or_else(|e| e.into_inner());
    match d.iter().position(|(h, _)| *h == handle as usize) {
        Some(i) => d.swap_remove(i).1,
        None => Vec::new(),
    }
}

/// `__ready` of a pipe's `read` (`drain` 0): whether it has bytes or its
/// end to read, as `karac_mir_ready_fd` asks. Of its `read_to_end` /
/// `read_to_string` (`drain` 1): whether it reached its end, reading what
/// comes before it into [`DRAINED`] as it arrives. Of a stdin pipe's
/// `write`: whether it has room. Off the reactor every call is ready.
///
/// # Safety
/// `handle` is a live pipe.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_ready_pipe(handle: *mut std::ffi::c_void, drain: u8) -> u8 {
    #[cfg(all(feature = "net", unix))]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the caller's contract.
        let pipe = unsafe { &mut *handle.cast::<Pipe>() };
        let fd = match pipe {
            Pipe::Out(o) => o.as_raw_fd(),
            Pipe::Err(e) => e.as_raw_fd(),
            // A stdin pipe waits for room, as a socket's write does; a
            // closed one is ready, for its write to fail.
            Pipe::In(Some(w)) => {
                return crate::mir_task::karac_mir_ready_fd(i64::from(w.as_raw_fd()), 1)
            }
            Pipe::In(None) => return crate::mir_task::karac_mir_ready(1),
        };
        loop {
            let ready = crate::mir_task::karac_mir_ready_fd(i64::from(fd), 0);
            if ready == 0 || drain == 0 {
                return ready;
            }
            let mut chunk = [0u8; 64 * 1024];
            // SAFETY: as above; the descriptor is non-blocking.
            let pipe = unsafe { &mut *handle.cast::<Pipe>() };
            let got = match pipe {
                Pipe::Out(o) => o.read(&mut chunk),
                Pipe::Err(e) => e.read(&mut chunk),
                Pipe::In(_) => unreachable!("answered above"),
            };
            match got {
                Ok(n) if n > 0 => {
                    let mut d = DRAINED.lock().unwrap_or_else(|e| e.into_inner());
                    match d.iter_mut().find(|(h, _)| *h == handle as usize) {
                        Some((_, b)) => b.extend_from_slice(&chunk[..n]),
                        None => d.push((handle as usize, chunk[..n].to_vec())),
                    }
                }
                // Off the reactor every answer is ready, so nothing to read
                // yet leaves the wait to the call itself.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                _ => return ready,
            }
        }
    }
    #[cfg(not(all(feature = "net", unix)))]
    {
        let _ = (handle, drain);
        crate::mir_task::karac_mir_ready(1)
    }
}

/// `__ready` of `Child.wait_with_output`: inside a task, the child goes to
/// a helper thread (`src/work_pool.rs`) that waits for it and reads both
/// its pipes as std's `wait_with_output` does, and the task parks until
/// the helper is done, so the worker runs other tasks meanwhile
/// (design.md §11.8). The call after it takes what the helper came to.
/// Off the executor, or once the child is gone, it is ready at once and
/// the call waits itself.
///
/// # Safety
/// `handle` is a live child.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_ready_output(handle: *mut std::ffi::c_void) -> u8 {
    #[cfg(all(feature = "net", unix))]
    {
        // SAFETY: the caller's contract.
        output_wait::ready(unsafe { &mut *handle.cast::<Kid>() })
    }
    #[cfg(not(all(feature = "net", unix)))]
    {
        let _ = handle;
        crate::mir_task::karac_mir_ready(1)
    }
}

/// The helper-thread `wait_with_output` of [`karac_mir_ready_output`],
/// keyed by task as the HTTP client's requests are (`mir_http.rs`).
///
/// **Interim**, as `work_pool` says: the end state reads the two pipes
/// and waits for the child on the executor's reactor.
#[cfg(all(feature = "net", unix))]
mod output_wait {
    use super::Kid;
    use crate::work_pool;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    type Answer = std::io::Result<std::process::Output>;

    /// A task, by the thread whose executor runs it (none under the pool)
    /// and its id there.
    type TaskKey = (Option<std::thread::ThreadId>, u64);

    fn key(task: u64) -> TaskKey {
        let thread = (!crate::mir_task::pooled()).then(|| std::thread::current().id());
        (thread, task)
    }

    /// A task's child on a helper, and the end of the socket pair the
    /// helper writes a byte to once it is done.
    struct Inflight {
        task: TaskKey,
        ticket: work_pool::Ticket<Answer>,
        wake: Arc<UnixStream>,
    }

    static INFLIGHT: Mutex<Vec<Inflight>> = Mutex::new(Vec::new());

    fn inflight() -> std::sync::MutexGuard<'static, Vec<Inflight>> {
        INFLIGHT.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drops task `task`'s wait when it ends with one in flight (a cancel):
    /// the helper still reaps the child, and what it read is dropped.
    fn forget(task: u64) {
        let task = key(task);
        inflight().retain(|e| e.task != task);
    }

    pub(super) fn ready(kid: &mut Kid) -> u8 {
        let Some(task) = crate::mir_task::current_task().map(key) else {
            return crate::mir_task::karac_mir_ready(1);
        };
        thread_local! {
            static HOOKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if !HOOKED.with(|h| h.replace(true)) {
            crate::mir_task::on_task_end(forget);
        }
        let fd = {
            let v = inflight();
            match v.iter().find(|e| e.task == task) {
                Some(e) if e.ticket.done() => return crate::mir_task::karac_mir_ready(1),
                Some(e) => Some(e.wake.as_raw_fd()),
                None => None,
            }
        };
        let fd = match fd {
            Some(fd) => fd,
            None => {
                let Some(child) = kid.child.as_ref() else {
                    return crate::mir_task::karac_mir_ready(1);
                };
                // std reads a lone pipe with a plain `read_to_end`, which a
                // non-blocking end would fail with `WouldBlock`.
                if super::blocking_pipes(child).is_err() {
                    return crate::mir_task::karac_mir_ready(1);
                }
                let Ok((mine, mut theirs)) = UnixStream::pair() else {
                    return crate::mir_task::karac_mir_ready(1);
                };
                let _ = mine.set_nonblocking(true);
                let child = kid.child.take().expect("checked above");
                // The helper keeps the reading end open until it has
                // written, so a task that ends first never makes that write
                // a SIGPIPE.
                let mine = Arc::new(mine);
                let keep = Arc::clone(&mine);
                let ticket = work_pool::submit(
                    move || child.wait_with_output(),
                    move || {
                        let _ = theirs.write_all(&[1]);
                        drop(keep);
                    },
                );
                let fd = mine.as_raw_fd();
                inflight().push(Inflight {
                    task,
                    ticket,
                    wake: mine,
                });
                fd
            }
        };
        crate::mir_task::karac_mir_ready_fd(i64::from(fd), 0)
    }

    /// What the running task's child came to, when its `__ready` handed it
    /// to a helper.
    pub(super) fn take_answer() -> Option<Answer> {
        let task = key(crate::mir_task::current_task()?);
        let e = {
            let mut v = inflight();
            let i = v.iter().position(|e| e.task == task)?;
            v.swap_remove(i)
        };
        // Its readiness saw the helper's byte, which comes after the answer.
        while !e.ticket.done() {
            std::thread::yield_now();
        }
        Some(
            e.ticket
                .take()
                .unwrap_or_else(|| Err(std::io::Error::other("the wait for the child failed"))),
        )
    }
}

/// The status of a call that would block, armed: `IO_NOT_READY`.
#[cfg(all(feature = "net", unix))]
const NOT_READY: i32 = crate::mir_sock::IO_NOT_READY;
#[cfg(not(all(feature = "net", unix)))]
const NOT_READY: i32 = 100;

/// A read pipe's `read` (op 0), `read_to_end` (1) or `read_to_string` (2),
/// as [`karac_mir_pipe`] has them.
///
/// # Safety
/// As [`karac_mir_pipe`].
unsafe fn read_op(
    r: &mut dyn Read,
    op: i32,
    ptr: *mut u8,
    n: usize,
    ahead: &mut Vec<u8>,
) -> std::io::Result<i64> {
    if op == 0 {
        if ptr.is_null() || n == 0 {
            return r.read(&mut []).map(|k| k as i64);
        }
        // SAFETY: the caller's contract.
        return r
            .read(unsafe { std::slice::from_raw_parts_mut(ptr, n) })
            .map(|k| k as i64);
    }
    let mut b = std::mem::take(ahead);
    let k = b.len() + r.read_to_end(&mut b)?;
    if op == 2 {
        std::str::from_utf8(&b)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    }
    // SAFETY: the caller's contract.
    unsafe { push_bytes(ptr.cast(), &b) };
    Ok(k as i64)
}

/// Drops a pipe, closing it.
///
/// # Safety
/// `handle` came from [`karac_mir_child`] and is dropped once.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_pipe_free(handle: *mut std::ffi::c_void) {
    if !handle.is_null() {
        drop(take_drained(handle));
        // SAFETY: the caller's contract.
        drop(unsafe { Box::from_raw(handle.cast::<Pipe>()) });
    }
}

#[cfg(all(test, unix))]
mod spawn_check_tests {
    use super::runnable_head;

    #[test]
    fn every_mach_o_magic_and_a_script_are_runnable() {
        for head in [
            &[0xfe, 0xed, 0xfa, 0xce][..],
            &[0xce, 0xfa, 0xed, 0xfe],
            &[0xfe, 0xed, 0xfa, 0xcf],
            &[0xcf, 0xfa, 0xed, 0xfe],
            &[0xca, 0xfe, 0xba, 0xbe],
            &[0xca, 0xfe, 0xba, 0xbf],
            b"#!/b",
            b"#!",
        ] {
            assert!(runnable_head(head), "{head:x?}");
        }
    }

    #[test]
    fn an_elf_text_or_empty_file_is_not_runnable_on_macos() {
        for head in [&b"\x7fELF"[..], b"echo", b"", b"#", b"\xca\xfe\xba"] {
            assert!(!runnable_head(head), "{head:x?}");
        }
    }
}
