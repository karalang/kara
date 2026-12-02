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
    // The instrument's known holes are the script's `ALLOWED`, each with
    // its reason.
    assert!(keys(&json, "over_declared").is_empty(), "{json}");
    // The process natives' rows are Thread C's, fixed in its own commit;
    // once that lands this asserts the list empty.
    for k in keys(&json, "natives") {
        assert!(
            k.starts_with("Child") || k.starts_with("Command."),
            "a native whose checker and MIR effects differ: {k}\n{json}"
        );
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

/// A `for` loop over a receiver calls its iterator's `next`, which receives
/// and suspends, whether or not the program writes a trait impl
/// (B-2026-12-02-227).
#[test]
fn a_for_loop_over_a_receiver_receives_and_suspends() {
    for (name, iterable) in [
        ("forit", "rx.into_iter()"),
        ("forbound", "{ let it = rx.into_iter(); it }"),
    ] {
        let out = check(
            name,
            &format!(
                "import std.sync.{{channel, Receiver}};\npub fn total(rx: own Receiver[i64]) -> i64 {{\n    let mut s = 0;\n    for x in {iterable} {{ s += x; }}\n    s\n}}\nfn main() {{ let (tx, rx) = channel(4); let _ = tx.send(1); drop(tx); println(total(rx)); }}\n"
            ),
        );
        assert!(
            out.contains("public function 'total' performs effects [receives(Channel), suspends]"),
            "{iterable}: {out}"
        );
    }
}

/// A receive with a timeout receives from the channel, and a send with one
/// sends: the library clauses named only the clock and the wait. A program
/// with a trait of its own named `Channel` still reads the library's clause
/// as the channel resource (B-2026-12-03-2).
#[test]
fn a_timed_channel_wait_names_the_channel() {
    for (name, prelude) in [
        ("timed", ""),
        ("timedtrait", "trait Channel { fn id(ref self) -> i64; }\n"),
    ] {
        let out = check(
            name,
            &format!(
                "import std.sync.{{channel, Receiver, Sender}};\nimport std.time.{{Duration}};\n{prelude}pub fn get(rx: ref Receiver[i64]) -> i64 with reads(Clock) suspends {{\n    match rx.recv_timeout(Duration.ms(1)) {{ Ok(v) => v, Err(_) => 0 }}\n}}\npub fn put(tx: ref Sender[i64]) with reads(Clock) suspends {{\n    let _ = tx.send_timeout(1, Duration.ms(1));\n}}\nfn main() {{ let (tx, rx) = channel(4); put(tx); println(get(rx)); }}\n"
            ),
        );
        assert!(
            out.contains(
                "public function 'get' performs receives(Channel) but does not declare it"
            ),
            "{name}: {out}"
        );
        assert!(
            out.contains("public function 'put' performs sends(Channel) but does not declare it"),
            "{name}: {out}"
        );
        assert!(!out.contains("is not an effect resource"), "{name}: {out}");
    }
}

/// A resource a library clause names (`Network`, `Channel`, `Pipe`) is the
/// library's own, resolved in its scope: a program with its own type or
/// trait of that name still runs, and still gets the library's effects
/// (review-thread ruling 2026-12-02, B-2026-12-03-2). It was refused with
/// "'Network' is not an effect resource (it is a struct)" at the library's
/// clause.
#[test]
fn a_program_type_named_like_a_library_resource_shadows_nothing() {
    let types = "struct Network { id: i64 }\nstruct Pipe { id: i64 }\ntrait Channel { fn id(ref self) -> i64; }\n";
    let body = "import std.net.{TcpStream};\nimport std.sync.{channel, Receiver};\nimport std.time.{Duration};\n";
    let run_src = format!(
        "{body}{types}fn dial() -> bool {{\n    match TcpStream.connect(\"127.0.0.1:1\") {{ Ok(_) => true, Err(_) => false }}\n}}\nfn get(rx: ref Receiver[i64]) -> i64 {{\n    match rx.recv_timeout(Duration.ms(1)) {{ Ok(v) => v, Err(_) => 0 }}\n}}\nfn main() {{\n    let (tx, rx) = channel(4);\n    let _ = tx.send(5);\n    println(get(rx));\n    let _ = dial();\n    let n = Network {{ id: 1 }};\n    let p = Pipe {{ id: 2 }};\n    println(n.id + p.id);\n}}\n"
    );
    let d = std::env::temp_dir().join(format!("karac-audit-{}-shadowrun", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("main.kara"), &run_src).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(&d)
        .args(["__mir-run", "main.kara"])
        .output()
        .unwrap();
    let all = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{all}");
    assert_eq!(String::from_utf8_lossy(&o.stdout), "5\n3\n", "{all}");
    let out = check(
        "shadowcheck",
        &format!(
            "{body}{types}pub fn dial() -> bool {{\n    match TcpStream.connect(\"127.0.0.1:1\") {{ Ok(_) => true, Err(_) => false }}\n}}\npub fn get(rx: ref Receiver[i64]) -> i64 {{\n    match rx.recv_timeout(Duration.ms(1)) {{ Ok(v) => v, Err(_) => 0 }}\n}}\nfn main() {{ let (tx, rx) = channel(4); let _ = tx.send(5); println(get(rx)); println(dial()); }}\n"
        ),
    );
    assert!(
        out.contains(
            "public function 'dial' performs effects [receives(Network), sends(Network), suspends]"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "public function 'get' performs effects [reads(Clock), receives(Channel), suspends]"
        ),
        "{out}"
    );
    assert!(!out.contains("is not an effect resource"), "{out}");
}

/// A receiver whose type did not check is no evidence for a library type's
/// method: a `.next()` on a set built from an undefined name was charged a
/// receiver iterator's `receives(Channel) suspends`, and `karac fix` wrote
/// that clause into the program (kata 3161, B-2026-12-03-2).
#[test]
fn an_unchecked_receiver_is_charged_no_library_method() {
    let out = check(
        "unchecked",
        "pub fn first_above(xs: ref Vec[i64], x: i64) -> i64 {\n    let mut set = BTreeSet.new();\n    for v in xs.iter() { set.insert(*v); }\n    match set.range_inclusive(x + 1, i64.MAX).next() {\n        Some(v) => *v,\n        None => -1,\n    }\n}\nfn main() { println(first_above([1, 5, 9], 4)); }\n",
    );
    assert!(out.contains("undefined name 'BTreeSet'"), "{out}");
    assert!(!out.contains("receives(Channel)"), "{out}");
    assert!(!out.contains("suspends"), "{out}");
}
