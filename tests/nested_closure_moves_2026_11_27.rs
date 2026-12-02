//! B-2026-11-27-66: a closure made inside another closure's body that
//! moves a local of that body (`|| { let s = ..; let k = || take(s);
//! s.len() }`) moves it in when it is made, as a closure made in a function
//! moves the function's local (core semantics §9.3, §9.6). A later use of
//! the local in the outer body is E0500, at the use, as it is in a
//! function. Check used to accept these and the MIR move check stopped the
//! run with no code or span. Each neighbour is pinned, and so are the
//! shapes that move nothing after the move and stay accepted.

use std::path::PathBuf;
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str, src: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "karac-nested-closure-moves-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.kara"), src).unwrap();
        Scratch(dir)
    }

    fn karac(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&self.0)
            .args(args)
            .arg("main.kara")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TAKE: &str = "import std.sync.{TaskGroup};\nfn take(s: own String) -> i64 { s.len() }\n";

#[test]
fn a_local_moved_into_a_nested_closure_then_used_is_e0500() {
    // (name, main's body, the position E0500 points at, a phrase of its text)
    for (name, body, at, says) in [
        (
            "nested",
            "let f = || { let s = \"abc\".to_string(); let k = || take(s); let n = s.len(); k() + n }; println(f());",
            "3:81",
            "was moved into a closure",
        ),
        (
            "two_deep",
            "let f = || { let s = \"abc\".to_string(); let g = || { let k = || take(s); k() }; let n = s.len(); g() + n }; println(f());",
            "3:101",
            "was moved into a closure",
        ),
        (
            "two_deep_inner",
            "let f = || { let g = || { let s = \"abc\".to_string(); let k = || take(s); let n = s.len(); k() + n }; g() }; println(f());",
            "3:94",
            "was moved into a closure",
        ),
        (
            "one_branch",
            "let c = true; let f = || { let s = \"abc\".to_string(); let mut t = 0; if c { let k = || take(s); t = k(); } let n = s.len(); t + n }; println(f());",
            "3:128",
            "was moved into a closure",
        ),
        (
            "task_in_closure",
            "let f = || { let s = \"abc\".to_string(); let g = TaskGroup.new(); let h = g.spawn(|| take(s)); let n = s.len(); h.join() + n }; println(f());",
            "3:115",
            "was moved into a closure",
        ),
        (
            "task_in_task",
            "let g = TaskGroup.new(); let o = g.spawn(|| { let label = \"abc\".to_string(); let h = g.spawn(|| label.len()); let n = label.len(); h.join() + n }); println(o.join());",
            "3:131",
            "was moved into a task of `g`",
        ),
        (
            "called_twice",
            "let f = || { let s = \"abc\".to_string(); let k = || take(s); k() + k() }; println(f());",
            "3:79",
            "an OnceFn is called once",
        ),
    ] {
        let src = format!("{TAKE}fn main() {{ {body} }}\n");
        let s = Scratch::new(name, &src);
        let (ok, out) = s.karac(&["check"]);
        assert!(!ok, "{name}: check accepted it:\n{out}");
        assert!(
            out.contains("E0500") && out.contains(&format!("main.kara:{at}: ")) && out.contains(says),
            "{name}: want E0500 at {at} saying {says:?}, got:\n{out}"
        );
        // The run refuses it too, as it did before check could.
        let (ok, out) = s.karac(&["__mir-run"]);
        assert!(!ok, "{name}: the run accepted it:\n{out}");
    }
}

#[test]
fn a_nested_closure_that_moves_nothing_used_later_stays_accepted() {
    // (name, main's body, its output)
    for (name, body, want) in [
        (
            "use_before_the_move",
            "let f = || { let s = \"abc\".to_string(); let n = s.len(); let k = || take(s); k() + n }; println(f());",
            "6",
        ),
        (
            "read_then_move",
            "let f = || { let s = \"abc\".to_string(); let k = || s.len(); let a = k(); take(s) + a }; println(f());",
            "6",
        ),
        (
            "exclusive_arms",
            "let c = true; let f = || { let s = \"abc\".to_string(); if c { let k = || take(s); k() } else { s.len() } }; println(f());",
            "3",
        ),
        (
            "fresh_each_turn",
            "let f = || { let mut t = 0; for i in 0..2 { let s = \"abc\".to_string(); let k = || take(s); t += k() + i; } t }; println(f());",
            "7",
        ),
        (
            "inner_own_local",
            "let f = || { let k = || { let t = \"ab\".to_string(); take(t) }; k() + k() }; println(f());",
            "4",
        ),
        (
            "task_moves_after_the_use",
            "let f = || { let s = \"abc\".to_string(); let n = s.len(); let g = TaskGroup.new(); let h = g.spawn(|| take(s)); h.join() + n }; println(f());",
            "6",
        ),
        (
            "chain_read_then_move",
            "let f = |t: i64| { let best: Vec[i64] = [1, 2, 3, 4]; let a = (0..3).map(|m| best[m] + t).min().unwrap(); let mut next = best; next.push(a); next.len() }; println(f(2));",
            "5",
        ),
        (
            // kata 818's shape: the chain is an `if` branch's tail.
            "chain_in_an_if_branch_then_move",
            "let f = |t: i64| { let best: Vec[i64] = [1, 2, 3, 4]; let a = if t == 0 { 1 } else { (0..3).map(|m| best[m] + t).min().unwrap() }; let mut next = best; next.push(a); next.len() }; println(f(2));",
            "5",
        ),
        (
            // The same in a function's body, which check refused before.
            "chain_in_an_if_branch_then_move_in_main",
            "let t = 2; let best: Vec[i64] = [1, 2, 3, 4]; let a = if t == 0 { 1 } else { (0..3).map(|m| best[m] + t).min().unwrap() }; let mut next = best; next.push(a); println(next.len());",
            "5",
        ),
        (
            "task_borrows_a_local_made_before_the_group",
            "let f = || { let s = \"abc\".to_string(); let g = TaskGroup.new(); let h = g.spawn(|| s.len()); let n = s.len(); h.join() + n }; println(f());",
            "6",
        ),
    ] {
        let src = format!("{TAKE}fn main() {{ {body} }}\n");
        let s = Scratch::new(name, &src);
        let (ok, out) = s.karac(&["check"]);
        assert!(ok, "{name}: check refused it:\n{out}");
        let (ok, out) = s.karac(&["__mir-run"]);
        assert!(
            ok && out.lines().last() == Some(want),
            "{name}: want {want}, the run:\n{out}"
        );
    }
}
