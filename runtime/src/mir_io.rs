//! The MIR backend's I/O entry points: each wraps the runtime's blocking
//! implementation (`file.rs`, ...) and reports the way `karac_mir_fs` does.
//! A negative return is success, its payload in `*value`; `0..=6` is the
//! failure's `IoError` variant (`NotFound`, `PermissionDenied`,
//! `AlreadyExists`, `UnexpectedEof`, `InvalidUtf8`, `Interrupted`, `Other`),
//! and an `Other` leaves its message as a fresh `String` at `msg`.

use crate::alloc::karac_realloc_or_panic;
use crate::file::{KaracFile, KaracIoResult};
use crate::mir::RawVec;

#[cfg(feature = "tls")]
extern "C" {
    fn free(p: *mut std::ffi::c_void);
}

/// Writes a fresh `String` holding `b` at `out`.
///
/// # Safety
/// `out` is writable for a `String`.
pub(crate) unsafe fn string_of(out: *mut RawVec, b: &[u8]) {
    let ptr = if b.is_empty() {
        std::ptr::null_mut()
    } else {
        let p = karac_realloc_or_panic(std::ptr::null_mut(), b.len());
        // SAFETY: `p` has room for `b.len()` bytes.
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len()) };
        p
    };
    // SAFETY: the caller's contract.
    unsafe { out.write(RawVec::new(ptr, b.len(), b.len())) };
}

/// The code for a `file.rs` result, its value written to `value`. An
/// `Other` message moves into a `String` at `msg`, and `file.rs`'s copy of
/// it is freed.
///
/// # Safety
/// `value` is writable for an `i64` and `msg` for a `String`.
unsafe fn io_code(r: &KaracIoResult, value: *mut i64, msg: *mut RawVec) -> i32 {
    match r.error_kind {
        // A `String` payload rides the message fields (`ok_string`).
        0 if !r.error_msg_ptr.is_null() => {
            let len = usize::try_from(r.error_msg_len).unwrap_or(0);
            // SAFETY: as for an `Other` message below.
            unsafe {
                string_of(msg, std::slice::from_raw_parts(r.error_msg_ptr, len));
                std::alloc::dealloc(
                    r.error_msg_ptr,
                    std::alloc::Layout::array::<u8>(len).expect("io payload layout"),
                );
            }
            -1
        }
        0 => {
            // SAFETY: the caller's contract.
            unsafe { value.write(r.value) };
            -1
        }
        7 if r._pad == 1 || r._pad == 2 => {
            // `InvalidInput` / `Unsupported`, which `file::err` folds into
            // `Other` for the legacy backends: no message.
            let len = usize::try_from(r.error_msg_len).unwrap_or(0);
            if !r.error_msg_ptr.is_null() && len > 0 {
                // SAFETY: as for an `Other` message below.
                unsafe {
                    std::alloc::dealloc(
                        r.error_msg_ptr,
                        std::alloc::Layout::array::<u8>(len).expect("io error msg layout"),
                    );
                }
            }
            6 + r._pad
        }
        7 => {
            let len = usize::try_from(r.error_msg_len).unwrap_or(0);
            if r.error_msg_ptr.is_null() || len == 0 {
                // SAFETY: the caller's contract.
                unsafe { string_of(msg, b"") };
            } else {
                // SAFETY: `file.rs` allocated `len` bytes at the pointer as
                // a `u8` array, and nothing else holds it.
                unsafe {
                    string_of(msg, std::slice::from_raw_parts(r.error_msg_ptr, len));
                    std::alloc::dealloc(
                        r.error_msg_ptr,
                        std::alloc::Layout::array::<u8>(len).expect("io error msg layout"),
                    );
                }
            }
            6
        }
        k => k - 1,
    }
}

/// An empty result, for a callee to fill.
fn blank() -> KaracIoResult {
    KaracIoResult {
        value: 0,
        error_kind: 0,
        _pad: 0,
        error_msg_ptr: std::ptr::null_mut(),
        error_msg_len: 0,
    }
}

/// `File.open` / `create` / `append` (op 0-2, the path at `ptr[..len]`),
/// `read` / `write` (3-4, the buffer at `ptr[..len]`), `flush`, `sync_all`,
/// `sync_data` (5-7), `seek` (8, `n` the whence and `len` the offset) and
/// `set_len` (9, `len` the length), on the handle `handle` for every op
/// past `append`; `OpenOptions.open` (10, `n` the options' bits, the path at
/// `ptr[..len]`); `metadata` (11, the handle's, as `fs.metadata` gives a
/// path's, its six words at `value[0..6]`).
///
/// # Safety
/// `ptr` is valid for `len` bytes (written by `read`); `handle` is a live
/// file handle for ops 3-9 and 11; `value` and `msg` as [`io_code`] has
/// them, and `value` holds six words for op 11.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_file(
    op: i32,
    handle: *mut KaracFile,
    ptr: *mut u8,
    len: i64,
    n: i64,
    value: *mut i64,
    msg: *mut RawVec,
) -> i32 {
    use crate::file as f;
    use crate::fs_provider as fp;
    // A file a `FileSystem` provider opened (core semantics §14.11): a read
    // or write goes to the provider, a flush or sync does nothing and a
    // seek, `set_len` or `metadata` is `Unsupported`, while the provider's
    // call runs; everything is `ProviderUnavailable` after.
    if ((3..=9).contains(&op) || op == 11) && fp::is_provided(handle.cast()) {
        return match op {
            // SAFETY: the caller's contract.
            3 | 4 => unsafe { fp::read_write(handle.cast(), op == 4, ptr, len, value, msg) },
            _ if !fp::live(handle.cast()) => fp::PROVIDER_UNAVAILABLE,
            5..=7 => -1,
            _ => 8,
        };
    }
    if op == 11 {
        // `File.metadata` (B-2026-11-27-99): the open handle's, by fstat,
        // so a file renamed or unlinked since it was opened still answers.
        // SAFETY: the caller's contract: a live handle.
        let file = unsafe { &*handle };
        return match file
            .with(|f| f.metadata())
            .and_then(|m| crate::mir::fs_metadata_words(&m))
        {
            Ok(w) => {
                for (i, x) in w.iter().enumerate() {
                    // SAFETY: the caller's contract: six words at `value`.
                    unsafe { value.add(i).write(*x) };
                }
                -1
            }
            // SAFETY: the caller's contract.
            Err(e) => unsafe { io_error_code(&e, msg) },
        };
    }
    let mut r = blank();
    if op == 8 && n == 0 && len < 0 {
        // `SeekFrom.Start` of a negative offset, refused before the OS
        // sees it, as the interpreter refuses it (`file.rs` hands it on
        // as a huge unsigned position): `InvalidInput`.
        return 7;
    }
    if op == 9 || op == 10 {
        // `set_len` (B-2026-10-15-28): `len` the new length, which is
        // `InvalidInput` when negative, on the file at `handle`.
        // `OpenOptions.open`: `n` the options' bits, the path at
        // `ptr[..len]`.
        let res = if op == 9 {
            if len < 0 {
                return 7;
            }
            // SAFETY: the caller's contract: a live handle.
            let file = unsafe { &*handle };
            file.with(|f| f.set_len(len as u64)).map(|()| 0)
        } else {
            // SAFETY: the caller's contract.
            let path = String::from_utf8_lossy(unsafe {
                std::slice::from_raw_parts(ptr, usize::try_from(len).unwrap_or(0))
            })
            .into_owned();
            // "" names no file on any target (B-2026-11-17-8).
            open_options(n)
                .and_then(|o| {
                    if path.is_empty() {
                        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                    } else {
                        o.open(path)
                    }
                })
                .map(|f| Box::into_raw(Box::new(KaracFile::new(f))) as i64)
        };
        return match res {
            Ok(v) => {
                // SAFETY: the caller's contract.
                unsafe { value.write(v) };
                -1
            }
            // SAFETY: the caller's contract.
            Err(e) => unsafe { io_error_code(&e, msg) },
        };
    }
    // SAFETY: the caller's contract, which is each callee's.
    unsafe {
        match op {
            0 => f::karac_runtime_file_open(&mut r, ptr, len),
            1 => f::karac_runtime_file_create(&mut r, ptr, len),
            2 => f::karac_runtime_file_append(&mut r, ptr, len),
            3 => f::karac_runtime_file_read(&mut r, handle, ptr, len),
            4 => f::karac_runtime_file_write(&mut r, handle, ptr, len),
            5 => f::karac_runtime_file_flush(&mut r, handle),
            6 => f::karac_runtime_file_sync_all(&mut r, handle),
            7 => f::karac_runtime_file_sync_data(&mut r, handle),
            _ => f::karac_runtime_file_seek(&mut r, handle, n as u8, len),
        }
        io_code(&r, value, msg)
    }
}

/// The `std::fs::OpenOptions` for `OpenOptions.open`'s bits, or
/// `InvalidInput` for a combination that opens nothing. The interpreter's
/// `mir::fs::open_options` is the same function (B-2026-10-15-28).
fn open_options(flags: i64) -> std::io::Result<std::fs::OpenOptions> {
    let bit = |b: i64| flags & b != 0;
    let (read, write, append) = (bit(1), bit(2), bit(4));
    let (truncate, create, create_new) = (bit(8), bit(16), bit(32));
    let writes = write || append;
    if !(read || writes)
        || ((truncate || create || create_new) && !writes)
        || (create_new && truncate)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "these options open nothing",
        ));
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(read)
        .write(write)
        .append(append)
        .truncate(truncate)
        .create(create)
        .create_new(create_new);
    Ok(o)
}

/// A `BufReader` or `BufWriter` over the `File` or the child's pipe its
/// constructor took.
pub enum KaracBuf {
    Reader(std::io::BufReader<Box<dyn std::io::Read>>),
    Writer(std::io::BufWriter<Box<dyn std::io::Write>>),
    /// A reader over a connection, with the state its readiness reads
    /// (`mir_bufsock.rs`, B-2026-11-10-14).
    SockReader(
        std::io::BufReader<Box<dyn std::io::Read>>,
        std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ),
    /// A writer over a child's stdin pipe or a connection, plain or TLS,
    /// which parks its task while the pipe or the send buffer is full
    /// (`mir_bufsock.rs`, B-2026-11-27-76, B-2026-12-02-238, B-2026-12-02-239).
    #[cfg(all(feature = "net", unix))]
    FdWriter(crate::mir_bufsock::FdWriter),
}

/// Appends `b` to the `String` at `s`, growing its buffer into a fresh
/// allocation when it is full (a `String`'s bytes can be a constant's,
/// which no `realloc` may touch).
///
/// # Safety
/// `s` is a live `String`.
pub(crate) unsafe fn push_bytes(s: *mut RawVec, b: &[u8]) {
    if b.is_empty() {
        return;
    }
    // SAFETY: the caller's contract.
    let s = unsafe { &mut *s };
    // A constant's bytes have `cap == 0` and `len > 0`: `cap - len` would
    // wrap, read as room to spare, and write into the literal's static data
    // (B-2026-11-07-19), so compare the sum.
    if s.cap < s.len + b.len() {
        let cap = (s.len + b.len()).max(s.cap * 2);
        let p = karac_realloc_or_panic(std::ptr::null_mut(), cap);
        if s.len > 0 {
            // SAFETY: the old buffer holds `len` bytes; `p` has room.
            unsafe { std::ptr::copy_nonoverlapping(s.ptr, p, s.len) };
        }
        if s.cap != 0 {
            extern "C" {
                fn free(ptr: *mut std::ffi::c_void);
            }
            // SAFETY: a `String` with capacity owns its malloc'd buffer.
            unsafe { free(s.ptr.cast()) };
        }
        s.ptr = p;
        s.cap = cap;
    }
    // SAFETY: room for `b.len()` more bytes past `len`.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), s.ptr.add(s.len), b.len()) };
    s.len += b.len();
}

/// The code for a failed `std::io` call, as [`io_code`] reports one.
///
/// # Safety
/// `msg` is writable for a `String`.
pub(crate) unsafe fn io_error_code(e: &std::io::Error, msg: *mut RawVec) -> i32 {
    use std::io::ErrorKind as K;
    // A provider's own `IoError`, through a buffer over its file.
    if let Some(p) = e
        .get_ref()
        .and_then(|x| x.downcast_ref::<crate::fs_provider::ProvidedError>())
    {
        if p.code == 6 {
            // SAFETY: the caller's contract.
            unsafe { string_of(msg, p.text.as_bytes()) };
        }
        return p.code;
    }
    match e.kind() {
        K::NotFound => 0,
        K::PermissionDenied => 1,
        K::AlreadyExists => 2,
        K::UnexpectedEof => 3,
        K::InvalidData => 4,
        K::Interrupted => 5,
        K::InvalidInput => 7,
        K::Unsupported => 8,
        _ => {
            // SAFETY: the caller's contract.
            unsafe { string_of(msg, e.to_string().as_bytes()) };
            6
        }
    }
}

/// `BufReader.new` / `with_capacity` (op 0) and `BufWriter.new` /
/// `with_capacity` (op 1) over the `File` at `handle`, which they take
/// (`len` the capacity, `<= 0` for the default), and the two over a child's
/// pipe (ops 10 and 11, B-2026-10-15-44); then, on the buffered
/// handle at `handle`: `read_line` (2) and `read_to_string` (3), appending
/// to the `String` at `ptr`; `read` (4) into `ptr[..len]`; a `LinesIter`'s
/// `next` (5), the line without its `\n` / `\r\n` as a fresh `String` at
/// `msg`, or `-2` at the end; `write` (6) and `write_all` (7) of
/// `ptr[..len]`; `flush` (8); `consume` (9) of `len` bytes; `fill_buf`
/// (12), a view of the reader's buffer as a pointer and a length at
/// `value[0..2]` (B-2026-10-14-72), which stays valid until the next call
/// on the handle. Ops 13 and 14 are `BufReader.new` / `BufWriter.new` over
/// a connection, whose descriptor `handle` carries (B-2026-11-10-14): a
/// `TcpStream`, a `TlsStream` or a socket a `Network` provider opened
/// (B-2026-11-10-28).
///
/// # Safety
/// `handle` is a live file handle for ops 0-1 and a live buffered handle
/// otherwise; `ptr` holds what its op reads or writes; `value` and `msg` as
/// [`io_code`] has them, with `value` writable for two `i64`s for op 12.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_buf(
    op: i32,
    handle: *mut std::ffi::c_void,
    ptr: *mut u8,
    len: i64,
    value: *mut i64,
    msg: *mut RawVec,
) -> i32 {
    use std::io::{BufRead, Read, Write};
    if matches!(op, 0 | 1 | 10 | 11 | 13 | 14) {
        let cap = usize::try_from(len).ok().filter(|&n| n > 0).unwrap_or(8192);
        let buf = if op >= 13 {
            // Over a connection, whose descriptor `handle` carries
            // (B-2026-11-10-14); the buffer takes it. A socket a `Network`
            // provider opened is read and written through the provider,
            // and a `TlsStream` through its connection (B-2026-11-10-28).
            let fd = handle as i64;
            let over = |r: Box<dyn std::io::Read>| std::io::BufReader::with_capacity(cap, r);
            if crate::net_provider::is_provided(fd) {
                let s = crate::net_provider::ProvidedSocket(fd);
                if op == 13 {
                    KaracBuf::Reader(over(Box::new(s)))
                } else {
                    KaracBuf::Writer(std::io::BufWriter::with_capacity(cap, Box::new(s)))
                }
            } else {
                #[cfg(all(feature = "net", unix))]
                {
                    let raw = fd as std::os::fd::RawFd;
                    #[cfg(feature = "tls")]
                    let tls = crate::mir_tls::is_tls(fd);
                    #[cfg(not(feature = "tls"))]
                    let tls = false;
                    match (op == 13, tls) {
                        #[cfg(feature = "tls")]
                        (true, true) => {
                            let (r, state) = crate::mir_tls::reader(raw);
                            KaracBuf::SockReader(over(Box::new(r)), state)
                        }
                        #[cfg(feature = "tls")]
                        (false, true) => {
                            KaracBuf::FdWriter(crate::mir_bufsock::FdWriter::tls(raw, cap))
                        }
                        (true, _) => {
                            let (r, state) = crate::mir_bufsock::reader(raw);
                            KaracBuf::SockReader(over(Box::new(r)), state)
                        }
                        // Parks its task while the send buffer is full, as
                        // the connection's own write does (B-2026-12-02-238).
                        (false, _) => {
                            KaracBuf::FdWriter(crate::mir_bufsock::FdWriter::new(raw, cap))
                        }
                    }
                }
                #[cfg(not(all(feature = "net", unix)))]
                {
                    // No sockets in this build to have made `fd`.
                    crate::mir::karac_mir_flush();
                    eprintln!("error: a buffer over a socket in a build without sockets");
                    std::process::exit(101);
                }
            }
        } else if op >= 10 {
            // A pipe's descriptor goes to a buffer that parks its task on
            // it, as a connection's does (B-2026-11-27-76).
            #[cfg(all(feature = "net", unix))]
            // SAFETY: a live pipe from `karac_mir_child`.
            if let Some(fd) = unsafe { crate::mir_process::take_pipe_fd(handle) } {
                let buf = if op == 10 {
                    let (r, state) = crate::mir_bufsock::reader(fd);
                    KaracBuf::SockReader(std::io::BufReader::with_capacity(cap, Box::new(r)), state)
                } else {
                    KaracBuf::FdWriter(crate::mir_bufsock::FdWriter::new(fd, cap))
                };
                // SAFETY: the caller's contract.
                unsafe { value.write(Box::into_raw(Box::new(buf)) as i64) };
                return -1;
            }
            // SAFETY: a live pipe from `karac_mir_child`, which this takes.
            match unsafe { crate::mir_process::take_pipe(handle) } {
                Ok(r) => KaracBuf::Reader(std::io::BufReader::with_capacity(cap, r)),
                Err(w) => KaracBuf::Writer(std::io::BufWriter::with_capacity(cap, w)),
            }
        } else {
            // A provider's file (core semantics §14.11) is read and written
            // through the provider; an OS file is taken.
            let provided = crate::fs_provider::is_provided(handle.cast());
            let p = || crate::fs_provider::ProvidedFile(handle as usize);
            if op == 0 {
                let r: Box<dyn std::io::Read> = if provided {
                    Box::new(p())
                } else {
                    // SAFETY: a live handle from `karac_runtime_file_open`
                    // & co., which this takes.
                    Box::new(unsafe { crate::file::take_file(handle.cast()) })
                };
                KaracBuf::Reader(std::io::BufReader::with_capacity(cap, r))
            } else {
                let w: Box<dyn std::io::Write> = if provided {
                    Box::new(p())
                } else {
                    // SAFETY: as above.
                    Box::new(unsafe { crate::file::take_file(handle.cast()) })
                };
                KaracBuf::Writer(std::io::BufWriter::with_capacity(cap, w))
            }
        };
        // SAFETY: the caller's contract.
        unsafe { value.write(Box::into_raw(Box::new(buf)) as i64) };
        return -1;
    }
    // SAFETY: the caller's contract.
    let buf = unsafe { &mut *handle.cast::<KaracBuf>() };
    let n = usize::try_from(len).unwrap_or(0);
    let res: std::io::Result<i64> = match (op, buf) {
        (2 | 3, KaracBuf::Reader(r) | KaracBuf::SockReader(r, _)) => {
            let mut s = Vec::new();
            let got = if op == 2 {
                r.read_until(b'\n', &mut s)
            } else {
                r.read_to_end(&mut s)
            };
            got.and_then(|k| {
                std::str::from_utf8(&s)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                // SAFETY: the caller's contract.
                unsafe { push_bytes(ptr.cast(), &s) };
                Ok(k as i64)
            })
        }
        (4, KaracBuf::Reader(r) | KaracBuf::SockReader(r, _)) if ptr.is_null() || n == 0 => {
            r.read(&mut []).map(|k| k as i64)
        }
        (4, KaracBuf::Reader(r) | KaracBuf::SockReader(r, _)) => {
            // SAFETY: the caller's contract.
            let out = unsafe { std::slice::from_raw_parts_mut(ptr, n) };
            r.read(out).map(|k| k as i64)
        }
        // A `LinesIter` that has yielded an error ends there.
        (5, _) if lines_ended(handle) => return -2,
        (5, KaracBuf::Reader(r) | KaracBuf::SockReader(r, _)) => {
            let mut s = Vec::new();
            match r.read_until(b'\n', &mut s) {
                Ok(0) => return -2,
                Ok(_) => {
                    if s.last() == Some(&b'\n') {
                        s.pop();
                        if s.last() == Some(&b'\r') {
                            s.pop();
                        }
                    }
                    match std::str::from_utf8(&s) {
                        Ok(_) => {
                            // SAFETY: the caller's contract.
                            unsafe { string_of(msg, &s) };
                            return -1;
                        }
                        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                    }
                }
                Err(e) => Err(e),
            }
        }
        (6, KaracBuf::Writer(w)) => {
            // SAFETY: the caller's contract.
            w.write(unsafe { buf_bytes(ptr, n) }).map(|k| k as i64)
        }
        (7, KaracBuf::Writer(w)) => {
            // SAFETY: the caller's contract.
            w.write_all(unsafe { buf_bytes(ptr, n) }).map(|()| 0)
        }
        (8, KaracBuf::Writer(w)) => w.flush().map(|()| 0),
        #[cfg(all(feature = "net", unix))]
        (6..=8, KaracBuf::FdWriter(w)) => {
            use crate::mir_bufsock::Out;
            let armed = crate::mir_sock::take_armed();
            // SAFETY: the caller's contract.
            let b = unsafe { buf_bytes(ptr, n) };
            let got = match op {
                6 => w.write(b, armed),
                7 => w.write_all(b, armed),
                _ => w.flush(armed),
            };
            match got {
                Ok(Out::Done(k)) => Ok(k as i64),
                Ok(Out::NotReady) => {
                    // SAFETY: the caller's contract.
                    unsafe { value.write(0) };
                    return crate::mir_sock::IO_NOT_READY;
                }
                Err(e) => Err(e),
            }
        }
        (9, KaracBuf::Reader(r) | KaracBuf::SockReader(r, _)) => {
            r.consume(n);
            Ok(0)
        }
        (12, KaracBuf::Reader(r) | KaracBuf::SockReader(r, _)) => match r.fill_buf() {
            Ok(b) => {
                // SAFETY: the caller's contract.
                unsafe {
                    value.write(b.as_ptr() as i64);
                    value.add(1).write(b.len() as i64);
                }
                return -1;
            }
            Err(e) => Err(e),
        },
        _ => Err(std::io::Error::other("a buffered handle of the other kind")),
    };
    match res {
        Ok(v) => {
            // SAFETY: the caller's contract.
            unsafe { value.write(v) };
            -1
        }
        Err(e) => {
            if op == 5 {
                end_lines(handle);
            }
            // SAFETY: the caller's contract.
            unsafe { io_error_code(&e, msg) }
        }
    }
}

/// The buffered readers whose `LinesIter` has yielded an error: its `next`
/// returns `None` from then on, so a `for` over it ends (review-thread
/// ruling 2026-11-16, B-2026-11-16-209). The reader's own reads are
/// unchanged. A handle leaves the list when it is freed.
static LINES_ENDED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

fn lines_ended(handle: *mut std::ffi::c_void) -> bool {
    LINES_ENDED
        .lock()
        .is_ok_and(|v| v.contains(&(handle as usize)))
}

fn end_lines(handle: *mut std::ffi::c_void) {
    if let Ok(mut v) = LINES_ENDED.lock() {
        if !v.contains(&(handle as usize)) {
            v.push(handle as usize);
        }
    }
}

/// `__ready` of a read of the buffered reader at `handle`: over a
/// connection, whether it holds what the read needs (`need` 0 for some
/// bytes, 1 for a line, 2 for the end) or the task waits for the socket
/// (`mir_bufsock.rs`, B-2026-11-10-14); over a file, ready at once.
///
/// # Safety
/// `handle` is a live buffered handle.
#[cfg(all(feature = "net", unix))]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_ready_buf(handle: *mut std::ffi::c_void, need: u8) -> u8 {
    // SAFETY: the caller's contract.
    match unsafe { &*handle.cast::<KaracBuf>() } {
        KaracBuf::SockReader(r, state) => crate::mir_bufsock::ready(&**state, r.buffer(), need),
        _ => crate::mir_task::karac_mir_ready(1),
    }
}

/// `__ready` of a `write` of `len` bytes (`flush` 0) or a `flush`
/// (`flush` 1) of the buffered writer at `handle`: over a child's stdin
/// pipe, ready at once when the call writes nothing to the pipe, and
/// otherwise when the pipe has room (B-2026-11-27-76); over anything
/// else, ready at once.
///
/// # Safety
/// `handle` is a live buffered handle.
#[cfg(all(feature = "net", unix))]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_ready_bufout(
    handle: *mut std::ffi::c_void,
    len: i64,
    flush: u8,
) -> u8 {
    // SAFETY: the caller's contract.
    match unsafe { &*handle.cast::<KaracBuf>() } {
        KaracBuf::FdWriter(w) if !w.needs_no_io(len.max(0) as usize, flush != 0) => {
            // A `TlsStream`'s asks its connection, whose output can be
            // waiting in rustls rather than the socket (B-2026-12-02-239).
            #[cfg(feature = "tls")]
            if w.is_tls() {
                return crate::mir_tls::karac_mir_ready_tls(i64::from(w.fd()), 1);
            }
            crate::mir_task::karac_mir_ready_fd(i64::from(w.fd()), 1)
        }
        _ => crate::mir_task::karac_mir_ready(1),
    }
}

/// The standard streams: `Stdin.read_line` (op 0, the line with its `\n`)
/// and `read_to_string` (1), each a fresh `String` at `msg`; a
/// `StdinLines`'s `next` (2), the line without its `\n` / `\r\n`, or `-2`
/// at the end; `Stdout.flush` (3) and `Stderr.flush` (4). Text that is not
/// UTF-8 is an `InvalidUtf8` (docs/library/io.md § Standard streams).
///
/// # Safety
/// `value` and `msg` as [`io_code`] has them.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_std_stream(op: i32, value: *mut i64, msg: *mut RawVec) -> i32 {
    use std::io::{BufRead, Read, Write};
    // An ended `stdin.lines()` reads nothing more: the line stays for the
    // next `stdin.lines()` (B-2026-11-17-11).
    if op == 2 && STDIN_LINES_ENDED.load(std::sync::atomic::Ordering::Relaxed) {
        return -2;
    }
    let mut s = Vec::new();
    let got = match op {
        0 | 2 => std::io::stdin().lock().read_until(b'\n', &mut s),
        1 => std::io::stdin().lock().read_to_end(&mut s),
        3 => {
            crate::mir::out_flush();
            std::io::stdout().flush().map(|()| 0)
        }
        _ => std::io::stderr().flush().map(|()| 0),
    };
    let res = got.and_then(|n| {
        if op == 2 {
            if n == 0 {
                return Ok(None);
            }
            if s.last() == Some(&b'\n') {
                s.pop();
                if s.last() == Some(&b'\r') {
                    s.pop();
                }
            }
        }
        std::str::from_utf8(&s)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(Some(()))
    });
    match res {
        Ok(None) => -2,
        Ok(Some(())) => {
            // SAFETY: the caller's contract.
            unsafe {
                if op <= 2 {
                    string_of(msg, &s);
                }
                value.write(0);
            }
            -1
        }
        Err(e) => {
            if op == 2 {
                STDIN_LINES_ENDED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            // SAFETY: the caller's contract.
            unsafe { io_error_code(&e, msg) }
        }
    }
}

/// Set when `stdin.lines()`'s `next` yields an error: it ends there, as a
/// `LinesIter`'s does, until the next `stdin.lines()` (B-2026-11-17-11).
static STDIN_LINES_ENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `stdin.lines()`: a new iterator, which reads on past an earlier one's
/// error.
#[no_mangle]
pub extern "C" fn karac_mir_stdin_lines_start() {
    STDIN_LINES_ENDED.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// `Env.var(name)`: 0 with the variable's value as a fresh `String` at
/// `out`, 1 when it is unset, 2 when its value is not UTF-8
/// (`VarError.NotPresent` / `NotUnicode`, docs/library/time-random-env.md).
///
/// # Safety
/// `p` is readable for `n` bytes; `out` is writable for a `String`.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_env_var(out: *mut RawVec, p: *const u8, n: u64) -> i32 {
    let n = n as usize;
    let name = if n == 0 {
        &[][..]
    } else {
        // SAFETY: the caller's contract.
        unsafe { std::slice::from_raw_parts(p, n) }
    };
    let Ok(name) = std::str::from_utf8(name) else {
        return 1;
    };
    match std::env::var(name) {
        Ok(v) => {
            // SAFETY: the caller's contract.
            unsafe { string_of(out, v.as_bytes()) };
            0
        }
        Err(std::env::VarError::NotUnicode(_)) => 2,
        Err(std::env::VarError::NotPresent) => 1,
    }
}

/// `env.temp_dir()`: `TMPDIR` when it is set and not empty, otherwise the
/// platform's default, `/tmp` on Unix and on `wasm_wasi`, `GetTempPath` on
/// Windows, as a fresh `String` at `out` (time-random-env.md §
/// env.temp_dir). Nothing checks that it exists; a value that is not UTF-8
/// is read lossily. The interpreter's `temp_dir_text` is the same rule.
///
/// # Safety
/// `out` is writable for a `String`.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_env_temp_dir(out: *mut RawVec) {
    let dir = match std::env::var_os("TMPDIR") {
        Some(d) if !d.is_empty() => d.to_string_lossy().into_owned(),
        // Rust's `temp_dir` is `GetTempPath2W` there; on `wasm_wasi` it
        // panics, which is why the default is spelled out.
        _ if cfg!(windows) => std::env::temp_dir().to_string_lossy().into_owned(),
        _ => "/tmp".to_string(),
    };
    // SAFETY: the caller's contract.
    unsafe { string_of(out, dir.as_bytes()) };
}

/// `process.id()`: the operating system's id for this process. `wasm_wasi`
/// has no process ids, and a build for it panics at the call without
/// reaching here (time-random-env.md § process.id).
#[no_mangle]
pub extern "C" fn karac_mir_process_id() -> i64 {
    i64::from(std::process::id())
}

/// Drops a `BufReader` or `BufWriter`, closing its file; a writer flushes
/// first and ignores a failure, as io.md has it.
///
/// # Safety
/// `handle` came from [`karac_mir_buf`] and is dropped once.
#[no_mangle]
pub unsafe extern "C" fn karac_mir_buf_free(handle: *mut std::ffi::c_void) {
    if !handle.is_null() {
        if let Ok(mut v) = LINES_ENDED.lock() {
            v.retain(|&h| h != handle as usize);
        }
        // SAFETY: the caller's contract.
        drop(unsafe { Box::from_raw(handle.cast::<KaracBuf>()) });
    }
}

/// The `len` bytes at `p`, or none when `p` is null.
///
/// # Safety
/// `p` is null or describes `len` readable bytes.
unsafe fn buf_bytes<'a>(p: *const u8, len: usize) -> &'a [u8] {
    if p.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: the caller's contract.
        unsafe { std::slice::from_raw_parts(p, len) }
    }
}

/// `TcpListener` / `TcpStream` over the runtime's blocking socket calls
/// (`event_loop.rs`): `op` 0 `bind(ptr, len)`, 1 `connect(ptr, len)`,
/// 2 `accept(fd)`, 3 `try_clone(fd)`, 4 `shutdown_write(fd)`, 5 `read(fd,
/// ptr, len)`, 6 `write(fd, ptr, len)` and 7 `write_all(fd, ptr, len)`.
/// A negative return is success, with the descriptor or byte count in
/// `value`; otherwise it is the `NetError` variant, 0 `Interrupted`, 1
/// `Other` (its `i32` in `value`), 2 `AddrInUse`, 3 `ConnectionRefused`,
/// 4 `PermissionDenied`, 5 `TimedOut` (a read past the timeout
/// `set_read_timeout` set) and 7 `InvalidInput` (an address that does not
/// parse), as the MIR interpreter's `tcp_method` has them.
///
/// # Safety
///
/// A test-harness hook, off unless `KARAC_ANNOUNCE_PORT` is set: a listener
/// bound to port 0 reports `BOUND_PORT=<n>` on stderr, so a driver that
/// cannot ask `local_addr` learns where to connect. A program's own output
/// never carries it (B-2026-10-15-69). The MIR interpreter does the same.
///
/// # Safety
/// `ptr`/`len` describe the address `karac_mir_tcp` was given.
#[cfg(all(feature = "net", unix))]
unsafe fn announce_port(ptr: *mut u8, len: i64, fd: i64) {
    if std::env::var_os("KARAC_ANNOUNCE_PORT").is_none() {
        return;
    }
    // SAFETY: the caller's contract.
    let requested = unsafe { std::str::from_utf8(buf_bytes(ptr, len.max(0) as usize)) }
        .ok()
        .and_then(|t| t.parse::<std::net::SocketAddr>().ok());
    if requested.is_some_and(|a| a.port() == 0) {
        // SAFETY: `fd` is the listener the bind just made.
        if let Ok(local) = unsafe { borrowed::<std::net::TcpListener>(fd) }.local_addr() {
            // A write to stderr: what stdout holds goes first (io.md §
            // Buffering), as the interpreter's does.
            crate::mir::out_flush();
            eprintln!("BOUND_PORT={}", local.port());
        }
    }
}

/// # Safety
///
/// `ptr` and `len` describe the address or buffer the op reads or writes,
/// and `value` is writable.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_tcp(
    op: i32,
    fd: i64,
    ptr: *mut u8,
    len: i64,
    value: *mut i64,
) -> i32 {
    use crate::event_loop as ev;
    if op >= 2 && crate::net_provider::is_provided(fd) {
        #[cfg(unix)]
        crate::mir_sock::take_armed();
        // SAFETY: the caller's contract.
        return unsafe { crate::net_provider::tcp(op, fd, ptr, len, value) };
    }
    #[cfg(unix)]
    {
        // SAFETY: the caller's contract.
        if let Some(code) = unsafe { tcp_unix(op, fd, ptr, len, value) } {
            return code;
        }
    }
    // A construction result: the descriptor, or the runtime's cause code.
    let built = |r: i64| match r {
        r if r >= 0 => (-1, r),
        -2 => (2, 0),
        -3 => (3, 0),
        -4 => (4, 0),
        r => (1, r),
    };
    // A `read` / `write` result: the count, or `-errno`.
    let moved = |n: i64| match n {
        n if n >= 0 => (-1, n),
        -4 => (0, 0),
        n if timed_out(-n) => (5, 0),
        n => (1, -n),
    };
    // An address that does not parse is refused here, before the runtime
    // folds it into its other failures.
    // SAFETY: the caller's contract.
    let parses = || unsafe {
        std::str::from_utf8(buf_bytes(ptr, len.max(0) as usize))
            .is_ok_and(|t| t.parse::<std::net::SocketAddr>().is_ok())
    };
    // SAFETY: the caller's contract, which is each callee's.
    let (code, v) = unsafe {
        match op {
            0 | 1 if !parses() => (7, 0),
            0 => {
                let bound = built(ev::tcp_bind(ptr, len, false));
                #[cfg(unix)]
                if bound.0 == -1 {
                    announce_port(ptr, len, bound.1);
                    if let Err(e) = crate::mir_sock::set_nonblocking(bound.1 as i32) {
                        crate::mir_sock::close(bound.1 as i32);
                        return net_cause(&e).0;
                    }
                }
                bound
            }
            1 => built(ev::karac_runtime_tcp_connect(ptr, len)),
            2 => built(ev::karac_runtime_tcp_accept(fd)),
            3 => match ev::karac_runtime_tcp_try_clone(fd) {
                r if r >= 0 => (-1, r),
                _ => (1, -1),
            },
            4 => match ev::karac_runtime_tcp_shutdown(fd, 1) {
                0 => (-1, 0),
                _ => (1, -1),
            },
            5 => moved(ev::karac_runtime_tcp_read(fd, ptr, len)),
            6 => moved(ev::karac_runtime_tcp_write(fd, ptr, len)),
            _ => {
                // Partial writes go round again, and so does EINTR.
                let mut done = 0;
                loop {
                    if done >= len {
                        break (-1, done);
                    }
                    match ev::karac_runtime_tcp_write(fd, ptr.add(done as usize), len - done) {
                        0 => break (-1, done),
                        n if n > 0 => done += n,
                        -4 => {}
                        n => break (1, -n),
                    }
                }
            }
        }
    };
    // SAFETY: as above.
    unsafe { *value = v };
    code
}

/// [`karac_mir_tcp`]'s calls that can wait, on unix, under the reactor
/// contract (`mir_sock.rs`): `connect` (1), `accept` (2), `read` (5),
/// `write` (6), `write_all` (7) and `connect_finish` (8, `fd` the socket
/// a `connect` answered `IO_IN_PROGRESS` with). An armed call that would
/// block answers `IO_NOT_READY`; `None` leaves the op to the caller.
///
/// # Safety
/// As [`karac_mir_tcp`].
#[cfg(all(feature = "net", unix))]
unsafe fn tcp_unix(op: i32, fd: i64, ptr: *mut u8, len: i64, value: *mut i64) -> Option<i32> {
    use crate::mir_sock::{self as sock, Got};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::IntoRawFd;
    // Taken on every path, so a stale bit never reaches a later call.
    let armed = sock::take_armed();
    if !matches!(op, 1 | 2 | 5..=8) {
        return None;
    }
    let raw = fd as i32;
    // SAFETY: the caller's contract.
    let buf = || unsafe {
        if ptr.is_null() || len <= 0 {
            &mut [][..]
        } else {
            std::slice::from_raw_parts_mut(ptr, len as usize)
        }
    };
    let mut infl = -1;
    let got = match op {
        // The retry of a connect the running task has under way ends it,
        // once the readiness loop saw its socket writable.
        1 => match crate::mir_task::take_inflight() {
            Some(c) => {
                if !armed {
                    sock::karac_mir_io_wait(i64::from(c), 1, -1);
                }
                match sock::connect_finish(c) {
                    Got::Done(c) => (-1, c),
                    Got::NotReady => {
                        crate::mir_task::set_inflight(c);
                        (sock::IO_NOT_READY, 0)
                    }
                    Got::Fail(e) => net_cause(&e),
                }
            }
            None => {
                // SAFETY: the caller's contract.
                let text = unsafe { std::str::from_utf8(buf_bytes(ptr, len.max(0) as usize)) };
                match text
                    .ok()
                    .and_then(|t| t.parse::<std::net::SocketAddr>().ok())
                {
                    None => (7, 0),
                    Some(at) => match sock::connect(at, armed, &mut infl) {
                        Got::Done(c) => (-1, c),
                        Got::NotReady => {
                            crate::mir_task::set_inflight(infl as i32);
                            (sock::IO_IN_PROGRESS, infl)
                        }
                        Got::Fail(e) => net_cause(&e),
                    },
                }
            }
        },
        8 => match sock::connect_finish(raw) {
            Got::Done(c) => (-1, c),
            Got::NotReady => (sock::IO_NOT_READY, 0),
            Got::Fail(e) => net_cause(&e),
        },
        _ => {
            let got = match op {
                // SAFETY: `fd` is a listener (the caller's contract).
                2 => sock::drive(raw, false, armed, || unsafe {
                    let (c, _) = borrowed::<TcpListener>(fd).accept()?;
                    let c = c.into_raw_fd();
                    if let Err(e) = sock::set_nonblocking(c) {
                        sock::close(c);
                        return Err(e);
                    }
                    Ok(i64::from(c))
                }),
                // SAFETY: `fd` is a stream (the caller's contract).
                5 => sock::drive(raw, false, armed, || unsafe {
                    borrowed::<TcpStream>(fd).read(buf()).map(|n| n as i64)
                }),
                // SAFETY: as above.
                6 => sock::drive(raw, true, armed, || unsafe {
                    borrowed::<TcpStream>(fd).write(buf()).map(|n| n as i64)
                }),
                // Every byte, waiting as it must: `write_all` is a library
                // loop over `write` in a task, so this is never armed.
                _ => {
                    let all = buf();
                    let mut done = 0;
                    loop {
                        if done == all.len() {
                            break Got::Done(done as i64);
                        }
                        // SAFETY: as above.
                        let got = sock::drive(raw, true, false, || unsafe {
                            borrowed::<TcpStream>(fd)
                                .write(&all[done..])
                                .map(|n| n as i64)
                        });
                        match got {
                            Got::Done(0) => break Got::Done(done as i64),
                            Got::Done(n) => done += n as usize,
                            Got::Fail(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            other => break other,
                        }
                    }
                }
            };
            match got {
                Got::Done(n) => (-1, n),
                Got::NotReady => (sock::IO_NOT_READY, 0),
                Got::Fail(e) => net_cause(&e),
            }
        }
    };
    // SAFETY: the caller's contract.
    unsafe { *value = got.1 };
    Some(got.0)
}

/// Whether the OS error `errno` is a read timeout expiring (`EAGAIN` from
/// a socket with `SO_RCVTIMEO` set, or `ETIMEDOUT`).
#[cfg(feature = "net")]
fn timed_out(errno: i64) -> bool {
    matches!(
        std::io::Error::from_raw_os_error(errno as i32).kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// The `NetError` code of a socket call's failure, as [`karac_mir_tcp`]
/// numbers them, and the `Other` payload: the OS error code, or -1.
#[cfg(all(feature = "net", unix))]
fn net_cause(e: &std::io::Error) -> (i32, i64) {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::Interrupted => (0, 0),
        K::AddrInUse => (2, 0),
        K::ConnectionRefused => (3, 0),
        K::PermissionDenied => (4, 0),
        K::WouldBlock | K::TimedOut => (5, 0),
        _ => (1, i64::from(e.raw_os_error().unwrap_or(-1))),
    }
}

/// The socket behind the descriptor `fd`, borrowed: it is not closed when
/// the wrapper goes (`karac_runtime_tcp_close` closes it).
///
/// # Safety
/// `fd` is an open socket of type `T`'s kind.
#[cfg(all(feature = "net", unix))]
unsafe fn borrowed<T: std::os::fd::FromRawFd>(fd: i64) -> std::mem::ManuallyDrop<T> {
    // SAFETY: the caller's contract.
    std::mem::ManuallyDrop::new(unsafe { T::from_raw_fd(fd as std::os::fd::RawFd) })
}

/// The sockets' methods beyond [`karac_mir_tcp`]'s, by `op`:
/// 0 `TcpListener.local_addr(fd)`, 1 `TcpStream.set_read_timeout(fd)`,
/// 2 `UdpSocket.bind(ptr, len)`, 3 `send_to(fd, ptr, len, addr)`,
/// 4 `recv_from(fd, ptr, len)`, 5 `connect(fd, addr)`, 6 `send(fd, ptr,
/// len)`, 7 `recv(fd, ptr, len)`, 8 `UdpSocket.local_addr(fd)`,
/// 9 `UdpSocket.set_read_timeout(fd)` and 10 `UdpSocket.try_clone(fd)`.
/// A timeout is `len` milliseconds when `addr_len` is 1, and none when it
/// is 0; one below 1 ms, like an address that does not parse, is
/// `InvalidInput`. Results as `karac_mir_tcp`'s, with an address (`local_addr`,
/// `recv_from`'s sender) as a fresh `String` at `out`.
///
/// # Safety
///
/// `ptr` and `len` describe the address or buffer the op reads or writes,
/// `addr` and `addr_len` an address for `send_to` / `connect`, `fd` is a
/// socket of the op's kind, `value` is writable and `out` is writable for
/// a `String`.
#[cfg(all(feature = "net", unix))]
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn karac_mir_net(
    op: i32,
    fd: i64,
    ptr: *mut u8,
    len: i64,
    addr: *const u8,
    addr_len: i64,
    value: *mut i64,
    out: *mut RawVec,
) -> i32 {
    use crate::mir_sock::{self as sock, Got};
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::os::fd::IntoRawFd;
    let armed = sock::take_armed();
    // A provider's socket (core semantics §14.12) has no address; its
    // read timeout is accepted and never fires.
    if crate::net_provider::is_provided(fd) {
        return match crate::net_provider::other(op, fd, addr_len != 0, len) {
            Ok(()) => {
                // SAFETY: the caller's contract.
                unsafe { *value = 0 };
                -1
            }
            Err(code) => code,
        };
    }
    // A datagram call that can wait, under the reactor contract
    // (`mir_sock.rs`): an armed one that would block is `IO_NOT_READY`.
    let driven = |write: bool, call: &mut dyn FnMut() -> std::io::Result<i64>| match sock::drive(
        fd as i32, write, armed, call,
    ) {
        Got::Done(n) => Ok(n),
        Got::NotReady => Err((sock::IO_NOT_READY, 0)),
        Got::Fail(e) => Err(net_cause(&e)),
    };
    // SAFETY: the caller's contract.
    let text = |p: *const u8, n: i64| unsafe {
        std::str::from_utf8(buf_bytes(p, n.max(0) as usize))
            .ok()
            .and_then(|t| t.parse::<std::net::SocketAddr>().ok())
    };
    // SAFETY: the caller's contract.
    let bytes = || unsafe { buf_bytes(ptr, len.max(0) as usize) };
    // SAFETY: the caller's contract.
    let bytes_mut = || unsafe {
        if ptr.is_null() || len <= 0 {
            &mut [][..]
        } else {
            std::slice::from_raw_parts_mut(ptr, len as usize)
        }
    };
    let timeout = || match (addr_len, len) {
        (0, _) => Ok(None),
        (_, ms) if ms >= 1 => Ok(Some(std::time::Duration::from_millis(ms as u64))),
        _ => Err((7, 0)),
    };
    let addr_out = |a: std::io::Result<std::net::SocketAddr>| match a {
        Ok(a) => {
            // SAFETY: the caller's contract.
            unsafe { string_of(out, a.to_string().as_bytes()) };
            Ok(0)
        }
        Err(e) => Err(net_cause(&e)),
    };
    let unit = |r: std::io::Result<()>| r.map(|()| 0).map_err(|e| net_cause(&e));
    // SAFETY: the caller's contract.
    let res: Result<i64, (i32, i64)> = unsafe {
        match op {
            0 => addr_out(borrowed::<TcpListener>(fd).local_addr()),
            1 => timeout().and_then(|t| unit(borrowed::<TcpStream>(fd).set_read_timeout(t))),
            2 => match text(ptr, len) {
                None => Err((7, 0)),
                Some(at) => match UdpSocket::bind(at).and_then(|s| {
                    s.set_nonblocking(true)?;
                    Ok(s)
                }) {
                    Ok(s) => Ok(i64::from(s.into_raw_fd())),
                    Err(e) => Err(net_cause(&e)),
                },
            },
            3 => match text(addr, addr_len) {
                None => Err((7, 0)),
                Some(at) => driven(true, &mut || {
                    borrowed::<UdpSocket>(fd)
                        .send_to(bytes(), at)
                        .map(|n| n as i64)
                }),
            },
            4 => {
                let mut from = None;
                driven(false, &mut || {
                    let (n, a) = borrowed::<UdpSocket>(fd).recv_from(bytes_mut())?;
                    from = Some(a);
                    Ok(n as i64)
                })
                .and_then(|n| addr_out(Ok(from.expect("recv_from's sender"))).map(|_| n))
            }
            5 => match text(addr, addr_len) {
                None => Err((7, 0)),
                Some(at) => unit(borrowed::<UdpSocket>(fd).connect(at)),
            },
            6 => driven(true, &mut || {
                borrowed::<UdpSocket>(fd).send(bytes()).map(|n| n as i64)
            }),
            7 => driven(false, &mut || {
                borrowed::<UdpSocket>(fd)
                    .recv(bytes_mut())
                    .map(|n| n as i64)
            }),
            8 => addr_out(borrowed::<UdpSocket>(fd).local_addr()),
            9 => timeout().and_then(|t| unit(borrowed::<UdpSocket>(fd).set_read_timeout(t))),
            _ => borrowed::<UdpSocket>(fd)
                .try_clone()
                .map(|s| i64::from(s.into_raw_fd()))
                .map_err(|e| net_cause(&e)),
        }
    };
    let (code, v) = match res {
        Ok(v) => (-1, v),
        Err(c) => c,
    };
    // SAFETY: the caller's contract.
    unsafe { *value = v };
    code
}

/// The headers of each `Response` the MIR backend's client made, by the
/// address of its body's buffer: a MIR `Response` is its status and body
/// only, so the runtime's header handle cannot ride in it. Every body gets
/// a buffer of its own (an empty one is given a byte of capacity), so the
/// address names one live response. Entries stay until exit, as the
/// runtime's own header table does.
#[cfg(feature = "tls")]
static MIR_RESPONSE_HEADERS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, i64>>,
> = std::sync::LazyLock::new(Default::default);

/// The response an `HttpError` for a status of 400 or more keeps
/// (docs/library/io.md § HTTP client, B-2026-11-09-44), by the address of
/// its message's buffer, as `MIR_RESPONSE_HEADERS` keys a `Response`. The
/// message is kept too and compared at each read, so an `HttpError` a
/// program built (a fake provider's) that reuses a freed buffer finds
/// nothing. In both archives: a fake provider's `HttpError` reads
/// `None` from them without pulling in the client.
struct MirErrorResponse {
    message: Vec<u8>,
    status: i64,
    headers: i64,
    body: Vec<u8>,
}

/// The bytes a `Response`'s body came as, when they are not UTF-8, by the
/// address of its `String`'s buffer, as `MIR_RESPONSE_HEADERS` keys a
/// `Response`: `body()` is the body decoded with each invalid sequence
/// replaced by U+FFFD, which a `String` must be, and `bytes()` returns these
/// (docs/library/io.md § HTTP client, B-2026-11-15-8). The decoded text is
/// kept too and compared at each read, so a `Response` a program built (a
/// fake provider's) that reuses a freed buffer finds nothing. A body that is
/// UTF-8 has no entry: its `String` holds its bytes. In both archives, as
/// `bytes()` of a fake provider's `Response` reads the `String`.
type RawBody = (Vec<u8>, Vec<u8>);
static MIR_RESPONSE_RAW: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, RawBody>>,
> = std::sync::LazyLock::new(Default::default);

static MIR_ERROR_RESPONSES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, MirErrorResponse>>,
> = std::sync::LazyLock::new(Default::default);

/// What `f` makes of the response the `HttpError` whose message is the
/// `len` bytes at `msg` keeps, or `None` when it keeps none.
fn mir_error_response<T>(
    msg: *const u8,
    len: u64,
    f: impl FnOnce(&MirErrorResponse) -> T,
) -> Option<T> {
    let t = MIR_ERROR_RESPONSES.lock().ok()?;
    let e = t.get(&(msg as usize))?;
    // SAFETY: the caller's contract: the message's bytes are readable.
    let now = unsafe { buf_bytes(msg, len as usize) };
    (now == e.message.as_slice()).then(|| f(e))
}

/// `Client.get` (`op` 0, `a` the URL), `Client.post` (1, `a` the URL and
/// `b` the body) and `RequestBuilder.send` (2, `handle`). Returns 1 with
/// the status at `status` and the body as a `String` at `out`, or 0 with
/// the error's message as a `String` at `out`; an error for a status of
/// 400 or more keeps its response (`MIR_ERROR_RESPONSES`).
///
/// # Safety
///
/// `a` / `b` describe readable bytes (or are null with a zero length),
/// `status` is writable for an `i64` and `out` for a `String`.
#[cfg(feature = "tls")]
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_client_mir_send(
    op: i32,
    a: *const u8,
    a_len: u64,
    b: *const u8,
    b_len: u64,
    handle: i64,
    status: *mut i64,
    out: *mut RawVec,
) -> i32 {
    let a_len = a_len as usize;
    let b_len = b_len as usize;
    let mut st = 0i64;
    let (mut body, mut body_len) = (std::ptr::null_mut::<u8>(), 0i64);
    let (mut msg, mut msg_len) = (std::ptr::null_mut::<u8>(), 0i64);
    let mut headers = 0i64;
    // Inside a task, the request already went to a helper, which the
    // task's `__ready` waited for (`mir_http.rs`).
    #[cfg(unix)]
    let answered = crate::mir_http::take_answer();
    #[cfg(not(unix))]
    let answered = None;
    // SAFETY: the caller's contract, which is each callee's; the out
    // params are locals.
    unsafe {
        if let Some(res) = answered {
            crate::http_deliver(
                res,
                &mut st,
                &mut body,
                &mut body_len,
                &mut msg,
                &mut msg_len,
                &mut headers,
            );
        } else {
            match op {
                0 => crate::karac_runtime_http_client_get(
                    a,
                    a_len,
                    &mut st,
                    &mut body,
                    &mut body_len,
                    &mut msg,
                    &mut msg_len,
                    &mut headers,
                ),
                1 => crate::karac_runtime_http_client_post(
                    a,
                    a_len,
                    b,
                    b_len,
                    &mut st,
                    &mut body,
                    &mut body_len,
                    &mut msg,
                    &mut msg_len,
                    &mut headers,
                ),
                _ => crate::karac_runtime_http_builder_send(
                    handle,
                    &mut st,
                    &mut body,
                    &mut body_len,
                    &mut msg,
                    &mut msg_len,
                    &mut headers,
                ),
            }
        }
    }
    // Moves a `malloc`'d buffer from the client into a `String`.
    let take = |p: *mut u8, n: i64| -> RawVec {
        let n = usize::try_from(n).unwrap_or(0);
        let cap = n.max(1);
        let q = karac_realloc_or_panic(std::ptr::null_mut(), cap);
        if !p.is_null() {
            // SAFETY: the client wrote `n` bytes at `p` and gave it up.
            unsafe {
                std::ptr::copy_nonoverlapping(p, q, n);
                free(p.cast());
            }
        }
        RawVec::new(q, n, cap)
    };
    // A `String` of `b`, in a buffer of its own as `take` makes one.
    let take_bytes = |b: &[u8]| -> RawVec {
        let q = karac_realloc_or_panic(std::ptr::null_mut(), b.len().max(1));
        // SAFETY: `q` has room for `b.len()` bytes.
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), q, b.len()) };
        RawVec::new(q, b.len(), b.len().max(1))
    };
    let ok = st > 0;
    // A body that is not UTF-8 becomes a `String` of its lossy decoding,
    // its bytes kept for `bytes()` (`MIR_RESPONSE_RAW`, B-2026-11-15-8).
    let raw = if ok && !body.is_null() {
        let n = usize::try_from(body_len).unwrap_or(0);
        // SAFETY: the client wrote `n` bytes at `body`.
        let b = unsafe { std::slice::from_raw_parts(body, n) };
        std::str::from_utf8(b).is_err().then(|| b.to_vec())
    } else {
        None
    };
    let s = match &raw {
        Some(raw) => {
            // SAFETY: `body` came from `malloc`; its bytes are copied above.
            unsafe { free(body.cast()) };
            let text = String::from_utf8_lossy(raw).into_owned().into_bytes();
            take_bytes(&text)
        }
        None if ok => take(body, body_len),
        None => take(msg, msg_len),
    };
    if let Some(raw) = raw {
        // SAFETY: `s` is the body's fresh buffer of `s.len` bytes.
        let text = unsafe { buf_bytes(s.ptr, s.len) }.to_vec();
        if let Ok(mut t) = MIR_RESPONSE_RAW.lock() {
            t.insert(s.ptr as usize, (text, raw));
        }
    }
    if ok {
        if let Ok(mut t) = MIR_RESPONSE_HEADERS.lock() {
            if let Some(old) = t.insert(s.ptr as usize, headers) {
                crate::karac_runtime_http_response_headers_free(old);
            }
        }
    } else if st < 0 {
        let n = usize::try_from(body_len).unwrap_or(0);
        let kept = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: the client wrote `n` bytes at `body` and gave it up.
            let v = unsafe { std::slice::from_raw_parts(body, n) }.to_vec();
            // SAFETY: as above; `body` came from `malloc`.
            unsafe { free(body.cast()) };
            v
        };
        // SAFETY: `s` is the message's fresh buffer of `s.len` bytes.
        let message = unsafe { buf_bytes(s.ptr, s.len) }.to_vec();
        if let Ok(mut t) = MIR_ERROR_RESPONSES.lock() {
            if let Some(old) = t.insert(
                s.ptr as usize,
                MirErrorResponse {
                    message,
                    status: -st,
                    headers,
                    body: kept,
                },
            ) {
                crate::karac_runtime_http_response_headers_free(old.headers);
            }
        }
    }
    // SAFETY: the caller's contract.
    unsafe {
        status.write(st);
        out.write(s);
    }
    i32::from(ok)
}

/// A `Response` or `HttpError` dropping: forget the side-table entries
/// its body/message buffer keys, freeing the header handle, so a request
/// loop does not grow without bound (B-2026-12-04-64). Entries whose
/// kept text no longer matches are another value's and stay.
///
/// # Safety
/// `body` describes `len` readable bytes (or is null with a zero length).
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_mir_forget(body: *const u8, len: u64) {
    // SAFETY: the caller's contract.
    let now = unsafe { buf_bytes(body, len as usize) };
    if let Ok(mut t) = MIR_RESPONSE_RAW.lock() {
        if t.get(&(body as usize))
            .is_some_and(|(text, _)| text.as_slice() == now)
        {
            t.remove(&(body as usize));
        }
    }
    if let Ok(mut t) = MIR_ERROR_RESPONSES.lock() {
        if t.get(&(body as usize))
            .is_some_and(|e| e.message.as_slice() == now)
        {
            if let Some(old) = t.remove(&(body as usize)) {
                crate::karac_runtime_http_response_headers_free(old.headers);
            }
        }
    }
    #[cfg(feature = "tls")]
    if let Ok(mut t) = MIR_RESPONSE_HEADERS.lock() {
        if let Some(h) = t.remove(&(body as usize)) {
            crate::karac_runtime_http_response_headers_free(h);
        }
    }
}

/// The runtime's header handle for the `Response` whose body's buffer is
/// at `body`, or 0.
#[cfg(feature = "tls")]
fn mir_response_headers(body: *const u8) -> i64 {
    MIR_RESPONSE_HEADERS
        .lock()
        .ok()
        .and_then(|t| t.get(&(body as usize)).copied())
        .unwrap_or(0)
}

/// `Response.header(name)` for the response whose body's buffer is at
/// `body`: 1 with the value as a `String` at `out`, or 0 when it has no
/// such header (names compare without case).
///
/// # Safety
///
/// `name` describes `name_len` readable bytes and `out` is writable for a
/// `String`.
#[cfg(feature = "tls")]
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_client_mir_header(
    body: *const u8,
    name: *const u8,
    name_len: u64,
    out: *mut RawVec,
) -> i32 {
    let name_len = name_len as usize;
    let h = mir_response_headers(body);
    // SAFETY: the caller's contract; a hit is a NUL-terminated string the
    // header table keeps until exit.
    unsafe {
        let v = crate::karac_runtime_http_response_header(h, name, name_len);
        if v.is_null() {
            return 0;
        }
        string_of(out, std::ffi::CStr::from_ptr(v).to_bytes());
    }
    1
}

/// `Response.headers()` for the response whose body's buffer is at `body`:
/// a fresh `Vec[(String, String)]` at `out`, in the order they came.
///
/// # Safety
///
/// `out` is writable for a `Vec`.
#[cfg(feature = "tls")]
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_client_mir_headers(body: *const u8, out: *mut RawVec) {
    // SAFETY: the caller's contract.
    unsafe { response_header_pairs(mir_response_headers(body), out) };
}

/// The headers of the runtime's header handle `h` (0 for none) as a fresh
/// `Vec[(String, String)]` at `out`, in the order they came.
///
/// # Safety
///
/// `out` is writable for a `Vec`.
unsafe fn response_header_pairs(h: i64, out: *mut RawVec) {
    let n = if h == 0 {
        0
    } else {
        usize::try_from(crate::karac_runtime_http_response_headers_count(h)).unwrap_or(0)
    };
    let pair = 2 * std::mem::size_of::<RawVec>();
    let items = if n == 0 {
        std::ptr::null_mut()
    } else {
        karac_realloc_or_panic(std::ptr::null_mut(), n * pair)
    };
    for i in 0..n {
        // SAFETY: `items` has room for `n` pairs; each accessor's hit is a
        // NUL-terminated string the header table keeps until exit.
        unsafe {
            let at = items.add(i * pair).cast::<RawVec>();
            for (k, key) in [true, false].into_iter().enumerate() {
                let p = if key {
                    crate::karac_runtime_http_response_header_key_at(h, i as i64)
                } else {
                    crate::karac_runtime_http_response_header_val_at(h, i as i64)
                };
                let b = if p.is_null() {
                    &[][..]
                } else {
                    std::ffi::CStr::from_ptr(p).to_bytes()
                };
                string_of(at.add(k), b);
            }
        }
    }
    // SAFETY: the caller's contract.
    unsafe { out.write(RawVec::new(items, n, n)) };
}

/// `HttpError.status()` for the error whose message is the `len` bytes at
/// `msg`: the status of the response it keeps, or -1 when it keeps none.
///
/// # Safety
///
/// `msg` describes `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_error_mir_status(msg: *const u8, len: u64) -> i64 {
    mir_error_response(msg, len, |e| e.status).unwrap_or(-1)
}

/// `HttpError.header(name)`: 1 with the value as a `String` at `out`, or 0
/// when the error keeps no response or it has no such header (names
/// compare without case).
///
/// # Safety
///
/// `msg` and `name` describe readable bytes, and `out` is writable for a
/// `String`.
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_error_mir_header(
    msg: *const u8,
    len: u64,
    name: *const u8,
    name_len: u64,
    out: *mut RawVec,
) -> i32 {
    let Some(h) = mir_error_response(msg, len, |e| e.headers) else {
        return 0;
    };
    // SAFETY: the caller's contract; a hit is a NUL-terminated string the
    // header table keeps until exit.
    unsafe {
        let v = crate::karac_runtime_http_response_header(h, name, name_len as usize);
        if v.is_null() {
            return 0;
        }
        string_of(out, std::ffi::CStr::from_ptr(v).to_bytes());
    }
    1
}

/// `HttpError.headers()`: the kept response's headers as a fresh
/// `Vec[(String, String)]` at `out`, in the order they came; empty when the
/// error keeps no response.
///
/// # Safety
///
/// `msg` describes `len` readable bytes, and `out` is writable for a `Vec`.
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_error_mir_headers(
    msg: *const u8,
    len: u64,
    out: *mut RawVec,
) {
    let h = mir_error_response(msg, len, |e| e.headers).unwrap_or(0);
    // SAFETY: the caller's contract.
    unsafe { response_header_pairs(h, out) };
}

/// `HttpError.body()`: 1 with the kept response's body as a `String` at
/// `out`, or 0 when the error keeps no response.
///
/// # Safety
///
/// `msg` describes `len` readable bytes, and `out` is writable for a
/// `String`.
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_error_mir_body(
    msg: *const u8,
    len: u64,
    out: *mut RawVec,
) -> i32 {
    match mir_error_response(msg, len, |e| e.body.clone()) {
        Some(b) => {
            // A `String`, so a body that is not UTF-8 is decoded with each
            // invalid sequence replaced (B-2026-11-15-8).
            let text = String::from_utf8_lossy(&b);
            // SAFETY: the caller's contract.
            unsafe { string_of(out, text.as_bytes()) };
            1
        }
        None => 0,
    }
}

/// A client `Response` whose `body` field is a `Vec[u8]` (a program's own
/// `Response`, docs/library/io.md § HTTP client, B-2026-11-23-60): the `String`
/// at `body` the client filled in becomes the bytes the body came as. A
/// body that came as UTF-8 is already those bytes; one that did not is
/// put back from `MIR_RESPONSE_RAW`, in a buffer of its own, and the
/// response's headers follow the buffer to its new address.
///
/// # Safety
///
/// `body` is a live `String` (or `Vec[u8]`) the client just filled.
#[cfg(feature = "tls")]
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_client_mir_raw_body(body: *mut RawVec) {
    // SAFETY: the caller's contract.
    let b = unsafe { &mut *body };
    let old = b.ptr as usize;
    // SAFETY: `b` is a live buffer of `b.len` bytes.
    let now = unsafe { buf_bytes(b.ptr, b.len) }.to_vec();
    let raw = MIR_RESPONSE_RAW
        .lock()
        .ok()
        .and_then(|mut t| match t.get(&old) {
            Some((text, _)) if *text == now => t.remove(&old).map(|(_, raw)| raw),
            _ => None,
        });
    let Some(raw) = raw else {
        return;
    };
    let cap = raw.len().max(1);
    let q = karac_realloc_or_panic(b.ptr, cap);
    // SAFETY: `q` has room for `raw.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(raw.as_ptr(), q, raw.len()) };
    *b = RawVec::new(q, raw.len(), cap);
    if q as usize != old {
        if let Ok(mut t) = MIR_RESPONSE_HEADERS.lock() {
            if let Some(h) = t.remove(&old) {
                t.insert(q as usize, h);
            }
        }
    }
}

/// `Response.bytes()` for the response whose body is the `String` of `len`
/// bytes at `body`: the bytes the body came as (`MIR_RESPONSE_RAW`), or the
/// `String`'s own when it came as UTF-8 or the program built the
/// `Response`; a fresh `Vec[u8]` at `out`.
///
/// # Safety
///
/// `body` describes `len` readable bytes (or is null with a zero length),
/// and `out` is writable for a `Vec`.
#[no_mangle]
pub unsafe extern "C" fn karac_runtime_http_client_mir_bytes(
    body: *const u8,
    len: u64,
    out: *mut RawVec,
) {
    // SAFETY: the caller's contract.
    let now = unsafe { buf_bytes(body, len as usize) };
    let raw = MIR_RESPONSE_RAW.lock().ok().and_then(|t| {
        t.get(&(body as usize))
            .filter(|(text, _)| text.as_slice() == now)
            .map(|(_, raw)| raw.clone())
    });
    // SAFETY: the caller's contract.
    unsafe { string_of(out, raw.as_deref().unwrap_or(now)) };
}

// The WebSocket handshake's accept key, shared with the MIR interpreter
// (`src/ws_frame.rs`, by `#[path]`). The rest of WebSocket is Kāra
// (runtime/stdlib/source/websocket.kara); the frame half serves tests.
#[cfg(feature = "net")]
#[path = "../../src/ws_frame.rs"]
#[allow(dead_code)]
mod ws_frame;

/// `WebSocket.__accept_key(key)`: the `Sec-WebSocket-Accept` value, as a
/// fresh `String` at `out`.
///
/// # Safety
/// `p` and `n` describe the key's bytes, and `out` is writable for a
/// `String`.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_ws_accept_key(p: *const u8, n: i64, out: *mut RawVec) {
    // SAFETY: the caller's contract.
    let key = unsafe { buf_bytes(p, n.max(0) as usize) };
    let accept = ws_frame::accept_key(&String::from_utf8_lossy(key));
    // SAFETY: the caller's contract.
    unsafe { string_of(out, accept.as_bytes()) };
}

// The servers' requests and responses on the MIR backend (`src/http1.rs`,
// shared by `#[path]` with the MIR interpreter).
#[cfg(feature = "net")]
#[path = "../../src/http1.rs"]
#[allow(dead_code)] // the interpreter's half: `body_text`, a bad request's reason
mod http1;

#[cfg(feature = "net")]
crate::mir_task::program_state! {
    /// The request each task's handler is answering, by task id (0 outside
    /// the executor), which `Request`'s methods read: a server answers each
    /// connection in a task of its own (B-2026-10-25-41).
    static MIR_REQUESTS: Option<std::collections::HashMap<u64, http1::Request>> = None;
}

#[cfg(feature = "net")]
crate::mir_task::program_state! {
    /// Each task's connection's progress toward its next request
    /// (`Server.__install`, `__need`, `__wait_ms`), by task id.
    static MIR_PROGRESS: Option<std::collections::HashMap<u64, http1::Progress>> = None;
}

/// `f` of the running task's [`MIR_PROGRESS`] entry.
#[cfg(feature = "net")]
fn with_progress<T>(f: impl FnOnce(&mut http1::Progress) -> T) -> T {
    let key = request_key();
    hook_task_end();
    MIR_PROGRESS.with(|r| {
        f(r.get_or_insert_with(Default::default)
            .entry(key)
            .or_default())
    })
}

/// Forgets a task's request and progress when it ends, once per thread
/// (each executor's own tasks end on its thread).
#[cfg(feature = "net")]
fn hook_task_end() {
    thread_local! {
        static HOOKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if request_key() != 0 && !HOOKED.with(|h| h.replace(true)) {
        crate::mir_task::on_task_end(|task| {
            MIR_REQUESTS.with(|r| r.as_mut().map(|r| r.remove(&task)));
            MIR_PROGRESS.with(|r| r.as_mut().map(|r| r.remove(&task)));
        });
    }
}

/// The running task's key in [`MIR_REQUESTS`].
#[cfg(feature = "net")]
fn request_key() -> u64 {
    crate::mir_task::current_task().unwrap_or(0)
}

/// Makes `req` the running task's request, forgotten when the task ends.
#[cfg(feature = "net")]
fn set_request(req: http1::Request) {
    let key = request_key();
    hook_task_end();
    MIR_REQUESTS.with(|r| r.get_or_insert_with(Default::default).insert(key, req));
}

/// `f` of the running task's request, or of an empty one before it has
/// one.
#[cfg(feature = "net")]
fn with_request<T>(f: impl FnOnce(&http1::Request) -> T) -> T {
    let key = request_key();
    MIR_REQUESTS.with(|r| match r.as_ref().and_then(|r| r.get(&key)) {
        Some(req) => f(req),
        None => f(&http1::Request::default()),
    })
}

/// `f` of the running task's request, mutably, an empty one made first if
/// it has none.
#[cfg(feature = "net")]
fn with_request_mut<T>(f: impl FnOnce(&mut http1::Request) -> T) -> T {
    let key = request_key();
    MIR_REQUESTS.with(|r| {
        f(r.get_or_insert_with(Default::default)
            .entry(key)
            .or_default())
    })
}

/// The requests a program built (`Request.new`, core semantics §14.12),
/// by `__id` - 1: the URL and the request, until the `Request` drops; and
/// the slots dropped ones left, which the next ones take.
#[cfg(feature = "net")]
struct BuiltRequests {
    slots: Vec<Option<(String, http1::Request)>>,
    free: Vec<usize>,
}

#[cfg(feature = "net")]
static BUILT_REQUESTS: std::sync::Mutex<BuiltRequests> = std::sync::Mutex::new(BuiltRequests {
    slots: Vec::new(),
    free: Vec::new(),
});

#[cfg(feature = "net")]
fn built_requests() -> std::sync::MutexGuard<'static, BuiltRequests> {
    BUILT_REQUESTS.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(feature = "net")]
impl BuiltRequests {
    fn get_mut(&mut self, id: i64) -> Option<&mut (String, http1::Request)> {
        let i = usize::try_from(id - 1).ok()?;
        self.slots.get_mut(i)?.as_mut()
    }
}

/// Keeps the request `req` to `url` a program built; its `__id`.
#[cfg(feature = "net")]
fn built_request(url: String, req: http1::Request) -> i64 {
    let mut b = built_requests();
    let i = match b.free.pop() {
        Some(i) => {
            b.slots[i] = Some((url, req));
            i
        }
        None => {
            b.slots.push(Some((url, req)));
            b.slots.len() - 1
        }
    };
    i as i64 + 1
}

/// `Request`'s drop: frees the request `id` a program built.
#[cfg(feature = "net")]
#[no_mangle]
pub extern "C" fn karac_mir_http_request_release(id: i64) {
    if id <= 0 {
        return;
    }
    let mut b = built_requests();
    if b.get_mut(id).is_some() {
        let i = (id - 1) as usize;
        b.slots[i] = None;
        b.free.push(i);
    }
}

/// A `RequestBuilder`'s request (`__request`, core semantics §14.12): its
/// `__id`.
#[cfg(feature = "tls")]
pub(crate) fn request_of_builder(
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> i64 {
    let mut req = http1::Request::built(method, &url);
    req.headers = headers;
    req.body = body;
    built_request(url, req)
}

/// `f` of the request `id` names, with its URL: the served one at 0 (its
/// target), else one built; an unknown id reads as an empty request.
#[cfg(feature = "net")]
fn with_request_id<T>(id: i64, f: impl FnOnce(&str, &http1::Request) -> T) -> T {
    if id == 0 {
        return with_request(|r| f(&r.target, r));
    }
    let mut b = built_requests();
    match b.get_mut(id) {
        Some((url, r)) => f(url, r),
        None => f("", &http1::Request::default()),
    }
}

/// `Request.new(method, url)`: a request a program builds; its `__id`.
///
/// # Safety
///
/// `m`/`m_len` and `u`/`u_len` describe readable bytes.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_request_new(
    m: *const u8,
    m_len: u64,
    u: *const u8,
    u_len: u64,
) -> i64 {
    // SAFETY: the caller's contract.
    let (m, u) = unsafe { (bytes_at(m, m_len as usize), bytes_at(u, u_len as usize)) };
    let url = String::from_utf8_lossy(u).into_owned();
    let req = http1::Request::built(String::from_utf8_lossy(m).into_owned(), &url);
    built_request(url, req)
}

/// `with_header(name, value)` (`op` 0, `a` the name and `b` the value) or
/// `with_body(b)` (1, `a` the body) on the request `id`; the `__id` of the
/// request it makes, a copy of the served one when `id` is 0.
///
/// # Safety
///
/// `a`/`a_len` and `b`/`b_len` describe readable bytes.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_request_set(
    id: i64,
    op: i32,
    a: *const u8,
    a_len: u64,
    b: *const u8,
    b_len: u64,
) -> i64 {
    let id = if id == 0 {
        let (url, req) = with_request(|r| (r.target.clone(), r.clone()));
        built_request(url, req)
    } else {
        id
    };
    // SAFETY: the caller's contract.
    let (a, b) = unsafe { (bytes_at(a, a_len as usize), bytes_at(b, b_len as usize)) };
    let mut all = built_requests();
    if let Some((_, r)) = all.get_mut(id) {
        let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
        match op {
            0 => r.headers.push((text(a), text(b))),
            _ => r.body = a.to_vec(),
        }
    }
    id
}

/// `Server.__install(buf, eof)` for the servers in
/// runtime/stdlib/source/http_server.kara: makes the request at the start
/// of the `n` bytes at `p` the current one, and returns the bytes it took;
/// 0 when they hold no whole request yet and `eof` is 0 (-100 when the
/// client waits for a `100 Continue`), -1 when the connection holds no
/// request, or minus the status of the answer to one the server refuses
/// (`http1::Progress::install`).
///
/// # Safety
///
/// `p` describes `n` readable bytes.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_install(p: *const u8, n: i64, eof: i32) -> i64 {
    // SAFETY: the caller's contract.
    let buf = unsafe { buf_bytes(p, n.max(0) as usize) };
    let (used, req) = with_progress(|p| p.install(buf, eof != 0));
    if let Some(req) = req {
        set_request(req);
    }
    used
}

/// `Server.__need()`: how many bytes the connection's buffer must hold
/// before `__install` is worth calling again (B-2026-11-17-51).
#[cfg(feature = "net")]
#[no_mangle]
pub extern "C" fn karac_mir_http_need() -> i64 {
    with_progress(|p| p.need())
}

/// `Server.__wait_ms()`: how long the connection's next read may wait,
/// negative inside a request (`http1::Progress::wait_ms`).
#[cfg(feature = "net")]
#[no_mangle]
pub extern "C" fn karac_mir_http_wait_ms() -> i64 {
    with_progress(|p| p.wait_ms())
}

/// `Server.__wire(resp)`: the bytes of a response to the current request
/// with `status`, the body's bytes and `headers` pairs of `String`s, which
/// keeps the connection as the request asks, as a `Vec[u8]` at `out`.
///
/// # Safety
///
/// `body` describes `body_len` readable bytes, `headers` holds
/// `headers_len` `(String, String)`s, and `out` is writable for a `Vec`.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_wire(
    status: i64,
    body: *const u8,
    body_len: u64,
    headers: *const RawVec,
    headers_len: u64,
    out: *mut RawVec,
) {
    // SAFETY: the caller's contract.
    let pairs = unsafe { header_pairs(headers, headers_len as usize) };
    // SAFETY: the caller's contract.
    let body = unsafe { bytes_at(body, body_len as usize) };
    let wire = with_request_mut(|req| http1::response_bytes(status, body, &pairs, req));
    // SAFETY: the caller's contract; a `Vec[u8]` is laid out as a `String`.
    unsafe { string_of(out, &wire) };
}

/// `Server.__wire(resp)` for a `Response` whose `body` is a `Vec[u8]`: as
/// [`karac_mir_http_wire`], the body sent as it is and typed
/// `application/octet-stream` when the handler sets no type (B-2026-11-23-60).
///
/// # Safety
///
/// As [`karac_mir_http_wire`].
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_wire_bytes(
    status: i64,
    body: *const u8,
    body_len: u64,
    headers: *const RawVec,
    headers_len: u64,
    out: *mut RawVec,
) {
    // SAFETY: the caller's contract.
    let pairs = unsafe { header_pairs(headers, headers_len as usize) };
    // SAFETY: the caller's contract.
    let body = unsafe { bytes_at(body, body_len as usize) };
    let wire = with_request_mut(|req| http1::response_bytes_raw(status, body, &pairs, req));
    // SAFETY: the caller's contract; a `Vec[u8]` is laid out as a `String`.
    unsafe { string_of(out, &wire) };
}

/// `Server.__keep_alive()`: 1 when the current request keeps its
/// connection open for the next one, else 0.
#[cfg(feature = "net")]
#[no_mangle]
pub extern "C" fn karac_mir_http_keep_alive() -> u8 {
    u8::from(with_request(http1::Request::keep_alive))
}

/// `Server.__report(line)`: `line` and a newline on the process's standard
/// error, as the runtime's own warnings go (a handler's panic,
/// B-2026-11-20-10): no `Stderr` provider and no effect.
///
/// # Safety
///
/// `p` points at `n` bytes of UTF-8, or `n` is 0.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_report(p: *const u8, n: i64) {
    use std::io::Write;
    let bytes = if n <= 0 || p.is_null() {
        &[][..]
    } else {
        // SAFETY: the caller passes `n` readable bytes at `p`.
        unsafe { std::slice::from_raw_parts(p, n as usize) }
    };
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(bytes);
    let _ = err.write_all(b"\n");
}

/// `Server.__served()`: the current request as one the program holds
/// (`built_request`), so a task the handler spawns reads it, as every
/// task reads a request `Request.new` made; its `__id`. Its target,
/// headers and body move; the connection keeps what its response reads
/// (`http1::Request::detach`, B-2026-11-20-54).
#[cfg(feature = "net")]
#[no_mangle]
pub extern "C" fn karac_mir_http_served() -> i64 {
    let req = with_request_mut(http1::Request::detach);
    built_request(req.target.clone(), req)
}

/// The `n` `(String, String)` pairs at `headers`.
///
/// # Safety
///
/// `headers` holds `n` `(String, String)`s, or `n` is 0.
#[cfg(feature = "net")]
unsafe fn header_pairs(headers: *const RawVec, n: usize) -> Vec<(String, String)> {
    let mut pairs = Vec::with_capacity(n);
    for i in 0..n {
        // SAFETY: the caller's contract: two `String`s per pair.
        let (k, v) = unsafe {
            let k = &*headers.add(2 * i);
            let v = &*headers.add(2 * i + 1);
            (bytes_at(k.ptr, k.len), bytes_at(v.ptr, v.len))
        };
        pairs.push((
            String::from_utf8_lossy(k).into_owned(),
            String::from_utf8_lossy(v).into_owned(),
        ));
    }
    pairs
}

/// `Request`'s methods, on the request `id` names (0 the current one):
/// `op` 0 `path`, 1 `method`, 2 `body` and 6 `url`, each a `String` at
/// `out`; 3 `header(name)`, 1 with its value at `out` or 0; 4 `headers`
/// and 5 `query`, a `Vec[(String, String)]` at `out`; 7 `bytes`, the body
/// as sent, a `Vec[u8]` at `out` (B-2026-11-15-25).
///
/// # Safety
///
/// `name` describes `name_len` readable bytes, and `out` is writable for
/// the result.
#[cfg(feature = "net")]
#[no_mangle]
pub unsafe extern "C" fn karac_mir_http_request(
    id: i64,
    op: i32,
    name: *const u8,
    name_len: u64,
    out: *mut RawVec,
) -> i32 {
    let name_len = name_len as usize;
    with_request_id(id, |url, r| {
        // SAFETY: the caller's contract.
        unsafe {
            match op {
                0 => string_of(out, r.path().as_bytes()),
                1 => string_of(out, r.method.as_bytes()),
                // A `String`, so a body that is not UTF-8 is decoded with
                // each invalid sequence replaced (B-2026-11-15-8).
                2 => string_of(out, String::from_utf8_lossy(&r.body).as_bytes()),
                3 => {
                    let name = String::from_utf8_lossy(bytes_at(name, name_len));
                    match r.header(&name) {
                        Some(v) => string_of(out, v.as_bytes()),
                        None => return 0,
                    }
                }
                4 => pairs_of(out, &r.headers),
                // A `Vec[u8]` is laid out as a `String` is.
                7 => string_of(out, &r.body),
                5 => pairs_of(out, &r.query()),
                _ => string_of(out, url.as_bytes()),
            }
        }
        1
    })
}

/// The `len` bytes at `p`, or none when `p` is null.
///
/// # Safety
///
/// `p` is null or describes `len` readable bytes.
#[cfg(feature = "net")]
unsafe fn bytes_at<'a>(p: *const u8, len: usize) -> &'a [u8] {
    if p.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: the caller's contract.
        unsafe { std::slice::from_raw_parts(p, len) }
    }
}

/// Writes a fresh `Vec[(String, String)]` of `pairs` at `out`.
///
/// # Safety
///
/// `out` is writable for a `Vec`.
#[cfg(feature = "net")]
unsafe fn pairs_of(out: *mut RawVec, pairs: &[(String, String)]) {
    let n = pairs.len();
    let items = if n == 0 {
        std::ptr::null_mut()
    } else {
        karac_realloc_or_panic(std::ptr::null_mut(), n * 2 * std::mem::size_of::<RawVec>())
    };
    for (i, (k, v)) in pairs.iter().enumerate() {
        // SAFETY: `items` has room for `n` pairs.
        unsafe {
            let at = items.cast::<RawVec>().add(2 * i);
            string_of(at, k.as_bytes());
            string_of(at.add(1), v.as_bytes());
        }
    }
    // SAFETY: the caller's contract.
    unsafe { out.write(RawVec::new(items, n, n)) };
}
