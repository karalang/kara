//! B-2026-12-02-15: a `par {}` branch's value and a `par for` iteration's
//! value are returned from a task, so their types must be `CrossTask`
//! (design.md § What may cross a task boundary), as a `TaskGroup` task's
//! result already had to be (B-2026-10-21-71). Check accepted a branch that
//! returned a `shared` handle, alone or inside an `Option`, a tuple slot or
//! a `par for`'s `Vec`; each is E_NOT_CROSS_TASK at the branch now. Branches
//! whose values are plain or `sync` stay accepted and run.

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-par-branch-value-{name}-{}-{}",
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

const HEAD: &str = "import std.sync.{Atomic};
shared struct Count { mut n: i64 }
sync struct Total { n: Atomic[i64] }
fn mk(i: i64) -> Count { Count { n: i } }
";

#[test]
fn par_branch_value_that_holds_a_shared_value_is_e_not_cross_task() {
    // (name, main's body, the position E_NOT_CROSS_TASK points at, its lead)
    for (name, body, at, lead) in [
        (
            "branch",
            "let c = par { Count { n: 1 }, 2 }; println(c.0.n);",
            "5:27",
            "the value of a `par` branch (type `Count`)",
        ),
        (
            "second_branch",
            "let (a, b) = par { 1, mk(2) }; println(a + b.n);",
            "5:35",
            "the value of a `par` branch (type `Count`)",
        ),
        (
            "par_for",
            "let v = par for i in 0..3 { Count { n: i } }; println(v.len());",
            "5:41",
            "the value of a `par for` iteration (type `Count`)",
        ),
        (
            "par_for_option",
            "let v = par for i in 0..3 { Some(mk(i)) }; println(v.len());",
            "5:41",
            "the value of a `par for` iteration (type `Option[Count]`)",
        ),
    ] {
        let src = format!("{HEAD}fn main() {{ {body} }}\n");
        let out = karac(&["check"], name, &src);
        let all = text(&out);
        assert!(!out.status.success(), "{name}: check accepted it:\n{all}");
        assert!(
            all.contains("E_NOT_CROSS_TASK")
                && all.contains(&format!("main.kara:{at}: "))
                && all.contains(lead),
            "{name}: want E_NOT_CROSS_TASK at {at} saying {lead:?}, got:\n{all}"
        );
    }
}

#[test]
fn par_branch_value_of_a_cross_task_type_is_accepted() {
    // (name, main's body, its output)
    for (name, body, want) in [
        (
            "plain",
            "let (a, b) = par { 1 + 1, \"ab\".to_string() }; println(a + b.len());",
            "4",
        ),
        (
            "par_for_plain",
            "let v = par for i in 0..4 { i * i }; println(v[3]);",
            "9",
        ),
        (
            "sync",
            "let (t, n) = par { Total { n: Atomic.new(5) }, 2 }; println(t.n.load() + n);",
            "7",
        ),
    ] {
        let src = format!("{HEAD}fn main() {{ {body} }}\n");
        let out = karac(&["check"], name, &src);
        assert!(
            out.status.success(),
            "{name}: check refused it:\n{}",
            text(&out)
        );
        let out = karac(&["__mir-run"], name, &src);
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim_end() == want,
            "{name}: want {want:?}, the run:\n{}",
            text(&out)
        );
    }
}
