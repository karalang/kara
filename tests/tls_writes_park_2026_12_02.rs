//! B-2026-12-02-239: a `TlsStream.write`, and a `BufWriter` over a
//! `TlsStream`, park their task while the connection's send buffer is full,
//! as a `TcpStream`'s write does (core-semantics §11.8). They held the
//! worker: the readiness check parked the task only until the socket was
//! writable once, and the write then waited on the worker for the rest.
//!
//! Each program writes 8 MiB (more than loopback buffers, about 4 MB) to a
//! client that reads nothing until a ticker task has printed three times
//! 100 ms apart. A write that holds the only worker (or the interpreter)
//! never lets the ticker run, so the program hangs; one that parks lets the
//! ticks come first.
#![cfg(feature = "llvm")]

mod common;

use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-tls-writes-park-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A certificate for `localhost` made for this run, written as `cert.pem`
/// and `key.pem` in `dir`, and the client config that trusts it.
fn certificate(dir: &Path) -> Arc<rustls::ClientConfig> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), cert.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), cert.signing_key.serialize_pem()).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// The next stderr line the server writes that is `want`, or (`want`
/// empty) its announced port; `None` when none comes in time.
fn expect(lines: &Receiver<String>, want: &str) -> Option<String> {
    loop {
        let line = lines.recv_timeout(DEADLINE).ok()?;
        let line = line.trim().to_string();
        if want.is_empty() {
            if let Some(port) = line.strip_prefix("BOUND_PORT=") {
                return Some(port.to_string());
            }
        } else if line == want {
            return Some(line);
        }
    }
}

/// Runs the server `cmd` against a client that handshakes, reads nothing
/// until the server's ticker is done, then reads to the end: the server's
/// stdout and the byte count the client read.
fn serve(name: &str, mut cmd: Command, tls: &Arc<rustls::ClientConfig>) -> (String, usize) {
    let mut child: Child = cmd
        .env("KARAC_ANNOUNCE_PORT", "1")
        .env("KARAC_MIR_COROUTINES", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = std::io::BufReader::new(child.stderr.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in err.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut out = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let Some(port) = expect(&rx, "") else {
        let _ = child.kill();
        panic!("{name}: the server announced no port");
    };
    let port: u16 = port.parse().unwrap();
    let sock = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    sock.set_read_timeout(Some(DEADLINE)).unwrap();
    let server = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(tls.clone(), server).unwrap();
    let mut s = rustls::StreamOwned::new(conn, sock);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock).unwrap();
    }
    // A write that holds the worker never lets the ticker finish.
    if expect(&rx, "TICKED").is_none() {
        let _ = child.kill();
        panic!("{name}: the ticker never ran: {}", reader.join().unwrap());
    }
    let mut got = Vec::new();
    let _ = s.read_to_end(&mut got);
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > DEADLINE {
            let _ = child.kill();
            panic!("{name}: the server did not end: {}", reader.join().unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(child.wait().unwrap().success(), "{name}: the server failed");
    (reader.join().unwrap(), got.len())
}

const HEAD: &str = r#"
import std.io.{BufWriter};
import std.net.{TlsListener, TlsStream};
import std.sync.{TaskGroup};
fn ticks() {
    let mut i = 0;
    while i < 3 {
        sleep_ms(100);
        println(f"tick {i}");
        i += 1;
    }
    eprintln("TICKED");
}
fn send(s: own TlsStream) -> i64 {
    let chunk: Vec[u8] = Vec.filled(65536, 7u8);
"#;

const TAIL: &str = r#"}
fn main() {
    let cert = fs.read_to_string("DIR/cert.pem").unwrap();
    let key = fs.read_to_string("DIR/key.pem").unwrap();
    let l = TlsListener.bind_tls("127.0.0.1:0", cert, key).unwrap();
    let conn = l.accept().unwrap();
    let group = TaskGroup.new();
    let t = group.spawn(|| ticks());
    let sender = group.spawn(|| send(conn));
    let n = sender.join();
    t.join();
    println(f"wrote {n}");
}
"#;

/// Each way to write and the body that does it: the stream's own `write`;
/// a `BufWriter`'s `write_all` of chunks as long as the buffer and more,
/// then a short one and the `flush` that sends it; its `write` of chunks
/// shorter than the buffer, which go out as the buffer fills.
fn calls() -> Vec<(&'static str, &'static str, usize)> {
    vec![
        (
            "stream_write",
            r#"    let mut n = 0;
    while n < 8388608 {
        n += s.write(chunk.as_slice()).unwrap();
    }
    n
"#,
            8388608,
        ),
        (
            "buffered_write_all_and_flush",
            r#"    let w = BufWriter.new(s);
    let mut i = 0;
    while i < 128 {
        w.write_all(chunk.as_slice()).unwrap();
        i += 1;
    }
    w.write_all("tail".bytes()).unwrap();
    w.flush().unwrap();
    8388612
"#,
            8388612,
        ),
        (
            "buffered_write",
            r#"    let w = BufWriter.new(s);
    let total = 8388612;
    let mut sent = 0;
    while sent < total {
        let want = if total - sent < 5000 { total - sent } else { 5000 };
        sent += w.write(chunk[0..want]).unwrap();
    }
    w.flush().unwrap();
    sent
"#,
            8388612,
        ),
    ]
}

fn want(n: usize) -> String {
    format!("tick 0\ntick 1\ntick 2\nwrote {n}\n")
}

/// The interpreter: each write that finds the connection full parks.
#[test]
fn a_tls_write_parks_its_task_interpreted() {
    let mut wrong = Vec::new();
    for (name, body, n) in calls() {
        let dir = scratch(&format!("interp-{name}"));
        let tls = certificate(&dir);
        let src = format!("{HEAD}{body}{TAIL}").replace("DIR", dir.to_str().unwrap());
        let file = dir.join("main.kara");
        std::fs::write(&file, src).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
        cmd.arg("__mir-run").arg(&file);
        let (out, read) = serve(name, cmd, &tls);
        let _ = std::fs::remove_dir_all(&dir);
        if out != want(n) || read != n {
            wrong.push(format!("{name}: {out:?}, the client read {read}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The compiled build with one worker, where a write that held the worker
/// never let the ticker run.
#[test]
fn a_tls_write_parks_its_task_compiled() {
    let mut wrong = Vec::new();
    for (name, body, n) in calls() {
        let dir = scratch(&format!("built-{name}"));
        let tls = certificate(&dir);
        let src = format!("{HEAD}{body}{TAIL}").replace("DIR", dir.to_str().unwrap());
        let file = dir.join("main.kara");
        std::fs::write(&file, src).unwrap();
        let exe = dir.join("main");
        let built = Command::new(env!("CARGO_BIN_EXE_karac"))
            .env("KARAC_MIR_COROUTINES", "1")
            .args(["build", "--mir"])
            .arg(&file)
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&built.stderr).to_string();
        assert!(
            built.status.success() || err.contains("Linker failed"),
            "{name} does not build: {err}"
        );
        if common::link_or_skip(if built.status.success() {
            Ok(())
        } else {
            Err(err)
        })
        .is_none()
        {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let mut cmd = Command::new(&exe);
        cmd.env("KARAC_THREADS", "1");
        let (out, read) = serve(name, cmd, &tls);
        let _ = std::fs::remove_dir_all(&dir);
        if out != want(n) || read != n {
            wrong.push(format!("{name}: {out:?}, the client read {read}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
