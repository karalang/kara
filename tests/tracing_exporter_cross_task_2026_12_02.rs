//! B-2026-12-02-13: the tracing exporter `Log.set_exporter` installs is
//! called from every task that logs, so its type must be `CrossTask`
//! (core semantics §6.3), as `log.init`'s backend's is. The bound was
//! `E: Exporter` alone, so an exporter holding a `shared` value was accepted
//! and then written from several tasks. It is `E: Exporter + CrossTask` now:
//! that exporter is E_NOT_CROSS_TASK at the call, and a `sync` one with an
//! `Atomic` inside is accepted and counts every task's event.

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-exporter-cross-task-{name}-{}-{}",
        args[0].trim_start_matches('_'),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn tracing_exporter_that_holds_a_shared_value_is_e_not_cross_task() {
    let out = karac(&["check"], "shared", SHARED);
    let all = text(&out);
    assert!(!out.status.success(), "check accepted it:\n{all}");
    for want in [
        "main.kara:11:5: ",
        "E_NOT_CROSS_TASK",
        "`E: CrossTask` is not satisfied: `Ex` cannot cross a task boundary",
        "reaches `Count` at field 'c'",
    ] {
        assert!(all.contains(want), "want {want:?} in:\n{all}");
    }
}

#[test]
fn tracing_exporter_of_a_sync_type_is_accepted_and_sees_every_task() {
    let out = karac(&["check"], "sync", SYNC);
    assert!(out.status.success(), "check refused it:\n{}", text(&out));
    let out = karac(&["__mir-run"], "sync", SYNC);
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout) == "2\n2\n",
        "the run:\n{}",
        text(&out)
    );
}

const SHARED: &str = r#"import std.sync.{TaskGroup};
import std.tracing.{Log, LogEvent, Span};
shared struct Count { mut n: i64 }
struct Ex { c: Count }
impl Exporter for Ex {
    fn export_span(ref self, span: own Span) { self.c.n += 1; }
    fn export_event(ref self, event: own LogEvent) { self.c.n += 1; println(self.c.n); }
}
fn main() {
    let c = Count { n: 0 };
    Log.set_exporter(Ex { c: c.clone() });
    let g = TaskGroup.new();
    let a = g.spawn(|| { Log.info("a"); 1 });
    let b = g.spawn(|| { Log.info("b"); 1 });
    println(a.join() + b.join());
    println(c.n);
}
"#;

const SYNC: &str = r#"import std.sync.{TaskGroup, Atomic};
import std.tracing.{Log, LogEvent, Span};
sync struct Ex { n: Atomic[i64] }
impl Exporter for Ex {
    fn export_span(ref self, span: own Span) { let _ = self.n.fetch_add(1); }
    fn export_event(ref self, event: own LogEvent) { let _ = self.n.fetch_add(1); }
}
fn main() {
    let ex = Ex { n: Atomic.new(0) };
    Log.set_exporter(ex.clone());
    let g = TaskGroup.new();
    let a = g.spawn(|| { Log.info("a"); 1 });
    let b = g.spawn(|| { Log.info("b"); 1 });
    println(a.join() + b.join());
    println(ex.n.load());
}
"#;
