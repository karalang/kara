//! A `UdpSocket.send_to` whose socket's send buffer is full parks its task
//! until there is room, as a `TcpStream.write` into a full buffer does
//! (design.md §11.8: a socket send `suspends`). It held the worker: the
//! compiled call waited in `poll` inside the send, and the interpreter's
//! socket blocked, so with one worker no other task ran until the burst
//! was out.
//!
//! On Linux/glibc, the compiled regression forces one send to answer
//! EAGAIN and its next readiness probe to answer not ready. The real
//! reactor then wakes the task on a loopback socket; one byte must arrive
//! and the other task must run before the send completes. This does not
//! depend on another socket's earlier readiness or an external route.
//!
//! The original burst probe (other hosts and the interpreter) uses a
//! route that leaves the machine: loopback
//! hands each datagram to its receiver (or drops it) inside the send, so
//! its buffer never fills. The program sends to 192.0.2.1 (TEST-NET-1,
//! RFC 5737, which nothing answers), and the test first asks the host
//! whether a non-blocking burst there ever finds the buffer full; a host
//! with no such route skips, saying so.
#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

fn run(name: &str, mut cmd: Command) -> Output {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if start.elapsed() > DEADLINE {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("{name} hung\n{}", String::from_utf8_lossy(&out.stdout));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn scratch(name: &str, src: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-udp-send-parks-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    (dir, file)
}

fn karac(file: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_karac"));
    c.env("KARAC_MIR_COROUTINES", "1").args(args).arg(file);
    c
}

/// Whether a non-blocking burst to the program's address finds the send
/// buffer full on this host.
fn host_fills_a_udp_send_buffer() -> bool {
    let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") else {
        return false;
    };
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let chunk = vec![7u8; 60000];
    for _ in 0..20000 {
        match s.send_to(&chunk, "192.0.2.1:9") {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
    false
}

// The ticker is spawned first and does not sleep: with one worker it can
// only run when the burst parks, so `tick` before `sent` is the park
// yielding, with no wake-up latency to race the burst's end (a 1 ms
// ticker sleep lost that race on a fast runner). Main sends 8000
// datagrams of 60000 bytes, more than the default 208 KiB send buffer
// holds.
const BURST: &str = r#"
import std.sync.{TaskGroup};
fn ticker() {
    println("tick");
}
fn main() {
    let s = UdpSocket.bind("0.0.0.0:0").unwrap();
    let group = TaskGroup.new();
    let t = group.spawn(|| ticker());
    println("burst");
    let chunk: Vec[u8] = Vec.filled(60000, 7u8);
    let mut sent = 0;
    let mut i = 0;
    while i < 8000 {
        match s.send_to(chunk.as_slice(), "192.0.2.1:9".to_string()) {
            Ok(n) => sent += n,
            Err(_) => {
                println("send failed");
                return;
            }
        }
        i += 1;
    }
    println(f"sent {sent}");
    t.join();
}
"#;

/// With one worker, the ticker runs while the burst waits for room, so it
/// prints before the burst ends. Before the fix it printed after: `burst`,
/// `sent 480000000`, `tick`.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[test]
fn a_udp_send_into_a_full_buffer_parks_and_lets_another_task_run() {
    if !host_fills_a_udp_send_buffer() {
        eprintln!(
            "SKIP: no UDP send to 192.0.2.1 finds its buffer full on this host \
             (no route off it, or one that drains faster than a burst)"
        );
        return;
    }
    let (dir, file) = scratch("built", BURST);
    let exe = dir.join("main");
    let built = karac(&file, &["build", "--mir"])
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&built.stderr).to_string();
    assert!(
        built.status.success() || err.contains("Linker failed"),
        "does not build: {err}"
    );
    if common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(err)
    })
    .is_some()
    {
        let mut cmd = Command::new(&exe);
        cmd.env("KARAC_THREADS", "1");
        let out = run("built", cmd);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "burst\ntick\nsent 480000000\n"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// The socket remains a real, writable UDP socket. Simulate only the
// transient backpressure at the syscall boundary: the first one-byte
// loopback send returns EAGAIN and the retry's poll reports not ready.
// The reactor's real readiness event can then wake the task. The markers
// also ensure neither interposed call was silently bypassed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const FORCE_WOULD_BLOCK: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdatomic.h>
#include <sys/socket.h>
#include <unistd.h>

static _Atomic int blocked_fd = -1;
static _Atomic int reported_not_ready;

ssize_t sendto(int fd, const void *buf, size_t len, int flags,
               const struct sockaddr *addr, socklen_t addrlen) {
    ssize_t (*real_sendto)(int, const void *, size_t, int,
                           const struct sockaddr *, socklen_t)
        = dlsym(RTLD_NEXT, "sendto");
    int expected = -1;
    if (addr && addrlen >= sizeof(struct sockaddr_in)
        && addr->sa_family == AF_INET && len == 1
        && ntohl(((const struct sockaddr_in *)addr)->sin_addr.s_addr) == INADDR_LOOPBACK
        && atomic_compare_exchange_strong(&blocked_fd, &expected, fd)) {
        static const char marker[] = "forced UDP EAGAIN\n";
        write(2, marker, sizeof(marker) - 1);
        errno = EAGAIN;
        return -1;
    }
    return real_sendto(fd, buf, len, flags, addr, addrlen);
}

int poll(struct pollfd *fds, nfds_t n, int timeout) {
    int (*real_poll)(struct pollfd *, nfds_t, int) = dlsym(RTLD_NEXT, "poll");
    if (n == 1 && timeout == 0 && fds[0].events == POLLOUT
        && fds[0].fd == atomic_load(&blocked_fd)
        && !atomic_exchange(&reported_not_ready, 1)) {
        fds[0].revents = 0;
        static const char marker[] = "forced UDP non-readiness\n";
        write(2, marker, sizeof(marker) - 1);
        return 0;
    }
    return real_poll(fds, n, timeout);
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
const LOOPBACK: &str = r#"
import std.sync.{TaskGroup};
fn ticker() {
    println("tick");
}
fn main() {
    let r = UdpSocket.bind("127.0.0.1:0").unwrap();
    let addr = r.local_addr().unwrap();
    let s = UdpSocket.bind("127.0.0.1:0").unwrap();
    let group = TaskGroup.new();
    let t = group.spawn(|| ticker());
    println("burst");
    match s.send_to([7u8].as_slice(), addr) {
        Ok(n) => println(f"sent {n}"),
        Err(_) => println("send failed")
    }
    t.join();
    let mut buf: Array[u8, 1] = [0u8; 1];
    println(r.recv(mut buf).unwrap());
    println(buf[0]);
}
"#;

/// The same task-parking assertion as the live-burst fixture, without
/// relying on a congested external route or a race between two sockets.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_udp_send_into_a_full_buffer_parks_and_lets_another_task_run() {
    let (dir, file) = scratch("built", LOOPBACK);
    let exe = dir.join("main");
    let built = karac(&file, &["build", "--mir"])
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&built.stderr).to_string();
    assert!(
        built.status.success() || err.contains("Linker failed"),
        "does not build: {err}"
    );
    if common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(err)
    })
    .is_some()
    {
        // cc is already needed to link the compiled test above.
        std::fs::write(dir.join("wait.c"), FORCE_WOULD_BLOCK).unwrap();
        let shim = dir.join("wait.so");
        let cc = Command::new("cc")
            .current_dir(&dir)
            .args(["-O2", "-shared", "-fPIC", "-o", "wait.so", "wait.c", "-ldl"])
            .output()
            .unwrap();
        assert!(
            cc.status.success(),
            "{}",
            String::from_utf8_lossy(&cc.stderr)
        );
        let mut cmd = Command::new(&exe);
        cmd.env("KARAC_THREADS", "1").env("LD_PRELOAD", shim);
        let out = run("built", cmd);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stderr).unwrap(),
            "forced UDP EAGAIN\nforced UDP non-readiness\n"
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "burst\ntick\nsent 1\n1\n7\n"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The interpreter sends each datagram through the send's readiness check,
/// and reports what it came to. It produces the bytes far slower than a
/// route drains them, so its buffer never fills and the order of `tick`
/// is the scheduler's; the lines are compared as a set.
#[test]
fn a_udp_burst_through_the_readiness_check_sends_every_datagram_interpreted() {
    if !host_fills_a_udp_send_buffer() {
        eprintln!("SKIP: no UDP route off this host fills a send buffer");
        return;
    }
    let (dir, file) = scratch("interp", BURST);
    let out = run("interp", karac(&file, &["__mir-run"]));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut lines: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    assert_eq!(lines, ["burst", "sent 480000000", "tick"]);
}

/// A bad address is still `send_to`'s to report: the readiness check sends
/// nothing for it, on both backends.
#[test]
fn a_udp_send_to_a_bad_address_still_fails_after_the_readiness_check() {
    let src = r#"
fn main() {
    let s = UdpSocket.bind("127.0.0.1:0").unwrap();
    match s.send_to([1u8].as_slice(), "not an address".to_string()) {
        Ok(_) => println("sent"),
        Err(_) => println("refused"),
    }
}
"#;
    let (dir, file) = scratch("bad-addr", src);
    let out = run("bad-addr", karac(&file, &["__mir-run"]));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "refused\n");
    let exe = dir.join("main");
    let built = karac(&file, &["build", "--mir"])
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&built.stderr).to_string();
    if common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(err)
    })
    .is_some()
    {
        let out = run("bad-addr-built", Command::new(&exe));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "refused\n");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
