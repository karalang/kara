//! The standard library's effects audit (scripts/effect-audit.py, review
//! thread 2026-12-02): no library body written in Kāra performs an effect
//! its `with` clause leaves out, the over-declared rows are only the known
//! instrument holes, and the natives the audit fixed stay fixed. Also the
//! two under-reports it found: a clock read through `Clock.monotonic_ns` or
//! `Clock.wall_ns` was charged nothing, and neither was a receiver
//! iterator's `next`.

use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn audit() -> String {
    let o = Command::new("python3")
        .arg(root().join("scripts/effect-audit.py"))
        .args(["--karac", env!("CARGO_BIN_EXE_karac"), "--json"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).to_string()
}

/// The `"key"` values of the list `name` in the audit's JSON.
fn keys(json: &str, name: &str) -> Vec<String> {
    let start = json
        .find(&format!("\"{name}\": ["))
        .unwrap_or_else(|| panic!("{json}"));
    let rest = &json[start..];
    if rest.starts_with(&format!("\"{name}\": []")) {
        return Vec::new();
    }
    let end = rest.find("\n ]").unwrap_or(rest.len());
    rest[..end]
        .split("\"key\": \"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap().to_string())
        .collect()
}

#[test]
fn the_library_effects_audit_finds_nothing_new() {
    let json = audit();
    assert!(keys(&json, "under_declared").is_empty(), "{json}");
    // A body call the checker cannot resolve (a clock read inside the
    // library, `self.acquire()`) reads as no effect: these clauses are right.
    let holes = [
        "IsolatingGroup.with_deadline",
        "Mutex.lock",
        "Receiver.recv_timeout",
        "Sender.send_timeout",
        "TaskGroup.with_deadline",
        "__select_due",
    ];
    for k in keys(&json, "over_declared") {
        assert!(holes.contains(&k.as_str()), "a stale clause: {k}\n{json}");
    }
    let natives = keys(&json, "natives");
    for fixed in [
        "UdpSocket.bind",
        "TlsListener.bind_tls",
        "TlsListener.accept",
    ] {
        assert!(!natives.contains(&fixed.to_string()), "{fixed}\n{json}");
    }
}

fn check(name: &str, src: &str) -> String {
    let d = std::env::temp_dir().join(format!("karac-audit-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("main.kara"), src).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(&d)
        .args(["check", "main.kara"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

#[test]
fn every_clock_read_is_charged_reads_clock() {
    for read in ["monotonic_ns", "wall_ns"] {
        let out = check(
            read,
            &format!(
                "import std.time.{{Clock}};\npub fn t() -> i64 {{ Clock.{read}() }}\nfn main() {{ println(t()); }}\n"
            ),
        );
        assert!(
            out.contains("public function 't' performs effects [reads(Clock)]"),
            "{read}: {out}"
        );
    }
}

#[test]
fn a_receiver_iterators_next_receives_and_suspends() {
    let out = check(
        "rxnext",
        "import std.sync.{channel, Receiver};\npub fn total(rx: own Receiver[i64]) -> i64 {\n    let mut it = rx.into_iter();\n    let mut s = 0;\n    while let Some(x) = it.next() { s += x; }\n    s\n}\nfn main() { let (tx, rx) = channel(4); let _ = tx.send(1); drop(tx); println(total(rx)); }\n",
    );
    assert!(
        out.contains("public function 'total' performs effects [receives(Channel), suspends]"),
        "{out}"
    );
}
