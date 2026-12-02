//! `BufReader` and `BufWriter` over a connection (docs/library/io.md §
//! Buffered I/O; B-2026-11-10-14). The buffer takes the `TcpStream`'s
//! descriptor and closes it when it drops.
//!
//! A read blocks as the connection's own does ([`crate::mir_sock::drive`]),
//! so a program with no tasks reads as before. Inside a task, the readiness
//! loop first asks [`karac_mir_ready_buf`] whether the read can complete:
//! it reads what the socket holds without waiting into the reader's
//! `pending` bytes until there are some (`read`, `fill_buf`), a line
//! (`read_line`, a `LinesIter`'s `next`) or the end (`read_to_string`), and
//! otherwise parks the task on the descriptor, so the read that follows
//! never blocks the thread.

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Read, Write};
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::mir_sock::{drive, Got};

/// A reader's connection and the bytes read ahead of the buffer.
pub(crate) struct SockState {
    fd: RawFd,
    pending: VecDeque<u8>,
    eof: bool,
    /// A failure a readiness read took off the socket, for the read.
    failed: Option<Error>,
}

impl Drop for SockState {
    fn drop(&mut self) {
        crate::mir_sock::close(self.fd);
    }
}

fn lock(s: &Mutex<SockState>) -> MutexGuard<'_, SockState> {
    s.lock().unwrap_or_else(|p| p.into_inner())
}

/// One `read(2)` of `fd` into `buf`.
fn raw_read(fd: RawFd, buf: &mut [u8]) -> std::io::Result<i64> {
    // SAFETY: `buf` is writable for its length; `fd` is open.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(n as i64)
    }
}

/// The `Read` a socket's `BufReader` reads through.
pub(crate) struct SockRead(Arc<Mutex<SockState>>);

impl Read for SockRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let fd = {
            let mut s = lock(&self.0);
            if !s.pending.is_empty() {
                let n = buf.len().min(s.pending.len());
                for (d, b) in buf.iter_mut().zip(s.pending.drain(..n)) {
                    *d = b;
                }
                return Ok(n);
            }
            if let Some(e) = s.failed.take() {
                return Err(e);
            }
            if s.eof || buf.is_empty() {
                return Ok(0);
            }
            s.fd
        };
        match drive(fd, false, false, || raw_read(fd, buf)) {
            Got::Done(n) => Ok(n as usize),
            Got::Fail(e) => Err(e),
            Got::NotReady => Err(Error::from(ErrorKind::WouldBlock)),
        }
    }
}

/// The `Write` a socket's `BufWriter` writes through; it closes the
/// descriptor when the writer drops, after the writer's last flush.
pub(crate) struct SockWrite(RawFd);

impl Write for SockWrite {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let fd = self.0;
        let call = || {
            // SAFETY: `buf` is readable for its length; `fd` is open.
            let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
            if n < 0 {
                Err(Error::last_os_error())
            } else {
                Ok(n as i64)
            }
        };
        match drive(fd, true, false, call) {
            Got::Done(n) => Ok(n as usize),
            Got::Fail(e) => Err(e),
            Got::NotReady => Err(Error::from(ErrorKind::WouldBlock)),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for SockWrite {
    fn drop(&mut self) {
        crate::mir_sock::close(self.0);
    }
}

/// A reader over the connection `fd`, and the state its readiness reads.
pub(crate) fn reader(fd: RawFd) -> (SockRead, Arc<dyn std::any::Any + Send + Sync>) {
    let s = Arc::new(Mutex::new(SockState {
        fd,
        pending: VecDeque::new(),
        eof: false,
        failed: None,
    }));
    (SockRead(s.clone()), s)
}

/// A writer over the connection `fd`.
pub(crate) fn writer(fd: RawFd) -> SockWrite {
    SockWrite(fd)
}

/// Whether a read of the reader whose state is `state`, with `buffered`
/// bytes in its buffer, can complete now: `need` 0 for some bytes, 1 for a
/// line, 2 for the end. Reads what the socket holds without waiting; the
/// task parks on the descriptor (by its read timeout) when that is not
/// enough.
pub(crate) fn ready(state: &(dyn std::any::Any + Send + Sync), buffered: &[u8], need: u8) -> u8 {
    let Some(state) = state.downcast_ref::<Mutex<SockState>>() else {
        // A reader over a `TlsStream` (B-2026-11-10-28).
        #[cfg(feature = "tls")]
        if let Some(r) = crate::mir_tls::buffered_ready(state, buffered, need) {
            return r;
        }
        return crate::mir_task::karac_mir_ready(1);
    };
    let mut s = lock(state);
    let fd = s.fd;
    let ready = loop {
        let enough = s.eof
            || s.failed.is_some()
            || match need {
                0 => !buffered.is_empty() || !s.pending.is_empty(),
                1 => buffered.contains(&b'\n') || s.pending.contains(&b'\n'),
                _ => false,
            };
        if enough {
            break true;
        }
        let mut chunk = [0u8; 4096];
        match raw_read(fd, &mut chunk) {
            Ok(0) => s.eof = true,
            Ok(n) => s.pending.extend(&chunk[..n as usize]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => s.failed = Some(e),
        }
    };
    drop(s);
    crate::mir_task::ready_read(fd, ready)
}

/// A `BufWriter` over a child's stdin pipe (B-2026-11-27-76): the buffer
/// a standard `BufWriter` keeps, over the pipe's non-blocking descriptor,
/// so that inside a task a write that finds the pipe full parks the task
/// instead of the worker. Armed by its readiness ask
/// ([`karac_mir_ready_bufout`]), a call that would block writes what it
/// can and answers not ready ([`Got::NotReady`]); a `write_all` keeps how
/// far it got for the same call's retry. Unarmed, every call waits for the
/// pipe as a blocking one does. Dropping it writes out what is left, then
/// closes the descriptor.
///
/// [`karac_mir_ready_bufout`]: crate::mir_io::karac_mir_ready_bufout
pub struct FdWriter {
    fd: RawFd,
    buf: Vec<u8>,
    cap: usize,
    /// A `write_all` that answered not ready: its bytes' address and
    /// length, and how many of them it wrote.
    resume: Option<(usize, usize, usize)>,
}

/// One `write(2)` of `b` to `fd`.
fn raw_write(fd: RawFd, b: &[u8]) -> std::io::Result<i64> {
    // SAFETY: `b` is readable for its length; `fd` is open.
    let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
    if n < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(n as i64)
    }
}

/// What an [`FdWriter`] call came to: done with a count, or (armed) not
/// ready, having written nothing a retry would repeat.
pub(crate) enum Out {
    Done(usize),
    NotReady,
}

impl FdWriter {
    pub(crate) fn new(fd: RawFd, cap: usize) -> FdWriter {
        FdWriter {
            fd,
            buf: Vec::with_capacity(cap),
            cap,
            resume: None,
        }
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.fd
    }

    /// Whether a `write` of `n` bytes (`flush` false) or a `flush` can
    /// complete without writing to the pipe.
    pub(crate) fn needs_no_io(&self, n: usize, flush: bool) -> bool {
        if flush {
            self.buf.is_empty()
        } else {
            self.resume.is_none() && self.buf.len() + n <= self.cap && n < self.cap
        }
    }

    /// One write of `b` straight to the pipe, retried on `EINTR`.
    fn put(&self, b: &[u8], armed: bool) -> std::io::Result<Option<usize>> {
        let fd = self.fd;
        match crate::mir_sock::drive_for(fd, true, armed, -1, || loop {
            match raw_write(fd, b) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => return r,
            }
        }) {
            Got::Done(n) => Ok(Some(n as usize)),
            Got::NotReady => Ok(None),
            Got::Fail(e) => Err(e),
        }
    }

    /// Writes the buffer out: `Some` once it is empty, `None` (armed) when
    /// the pipe filled first, the part written gone from the buffer.
    fn drain(&mut self, armed: bool) -> std::io::Result<Option<()>> {
        let mut off = 0;
        let res = loop {
            if off == self.buf.len() {
                break Ok(Some(()));
            }
            match self.put(&self.buf[off..], armed) {
                Ok(Some(0)) => break Err(Error::from(ErrorKind::WriteZero)),
                Ok(Some(n)) => off += n,
                Ok(None) => break Ok(None),
                Err(e) => break Err(e),
            }
        };
        self.buf.drain(..off);
        res
    }

    /// `BufWriter.write`, as the standard library's: the buffer goes out
    /// first when `b` does not fit, and a `b` at least as long as the
    /// buffer goes straight to the pipe.
    pub(crate) fn write(&mut self, b: &[u8], armed: bool) -> std::io::Result<Out> {
        if self.buf.len() + b.len() > self.cap && self.drain(armed)?.is_none() {
            return Ok(Out::NotReady);
        }
        if b.len() >= self.cap {
            return Ok(match self.put(b, armed)? {
                Some(n) => Out::Done(n),
                None => Out::NotReady,
            });
        }
        self.buf.extend_from_slice(b);
        Ok(Out::Done(b.len()))
    }

    /// `BufWriter.write_all`: `write` until none of `b` is left.
    pub(crate) fn write_all(&mut self, b: &[u8], armed: bool) -> std::io::Result<Out> {
        let key = (b.as_ptr() as usize, b.len());
        let mut done = match self.resume.take() {
            Some((p, l, d)) if (p, l) == key => d,
            _ => 0,
        };
        while done < b.len() {
            match self.write(&b[done..], armed) {
                Ok(Out::Done(0)) => return Err(Error::from(ErrorKind::WriteZero)),
                Ok(Out::Done(n)) => done += n,
                Ok(Out::NotReady) => {
                    self.resume = Some((key.0, key.1, done));
                    return Ok(Out::NotReady);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(Out::Done(0))
    }

    /// `BufWriter.flush`: the buffer written out.
    pub(crate) fn flush(&mut self, armed: bool) -> std::io::Result<Out> {
        Ok(match self.drain(armed)? {
            Some(()) => Out::Done(0),
            None => Out::NotReady,
        })
    }
}

impl Drop for FdWriter {
    fn drop(&mut self) {
        let _ = self.drain(false);
        crate::mir_sock::close(self.fd);
    }
}
