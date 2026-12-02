//! B-2026-12-04-67 (kata 1882): an unannotated collection whose element is first
//! solved from a pushed tuple holding a `ref` of a `Copy` type,
//! `free.push((w, i))` with `w` an item of `servers.iter()`, held
//! `(ref i32, i64)`: it kept a borrow of `servers`, and of every later
//! tuple's part, so `free.push((k, 5)); k += 1` was refused (E0516), where
//! `free.push(w)` alone holds the value (design.md §8, B-2026-11-08-19). A
//! `PriorityQueue`'s element was not under the rule at all. Both now hold
//! the values; a written `ref` slot and a reference to a non-`Copy` part
//! still keep their borrows.

use std::path::PathBuf;
use std::process::Command;

fn program(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-k1882-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &PathBuf) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn runs(name: &str, src: &str, want: &str) {
    let f = program(name, src);
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}");
    let (ok, out) = karac(&["run", "--interp"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, want);
}

fn refused(name: &str, src: &str) {
    let f = program(name, src);
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "{out}");
    assert!(out.contains("E0516"), "{out}");
}

#[test]
fn a_pushed_tuple_holding_a_for_item_holds_its_value() {
    runs(
        "vec_local",
        "fn main() {
    let servers: Vec[i32] = [3, 1, 2].to_vec();
    let mut free = Vec.new();
    for (i, w) in servers.iter().enumerate() {
        free.push((w, i));
    }
    let mut k: i32 = 7;
    free.push((k, 5));
    k += 1;
    println(f\"{free} {k}\");
}
",
        "[(3, 0), (1, 1), (2, 2), (7, 5)] 8\n",
    );
}

#[test]
fn a_pushed_tuple_holding_a_for_item_leaves_its_list_free() {
    runs(
        "vec_source",
        "fn main() {
    let mut servers: Vec[i32] = [3, 1, 2].to_vec();
    let mut free = Vec.new();
    for w in servers.iter() {
        free.push(((w, 0), w));
    }
    servers.push(9);
    println(f\"{free} {servers}\");
}
",
        "[((3, 0), 3), ((1, 0), 1), ((2, 0), 2)] [3, 1, 2, 9]\n",
    );
}

#[test]
fn a_priority_queues_element_takes_a_copy_references_value() {
    runs(
        "queue_bare",
        "fn main() {
    let mut nums: Vec[i64] = [3, 1, 2].to_vec();
    let mut q = PriorityQueue.new();
    for x in nums.iter() {
        q.push(x);
    }
    nums.push(9);
    println(f\"{q.pop().unwrap()} {nums}\");
}
",
        "1 [3, 1, 2, 9]\n",
    );
    runs(
        "queue_tuple",
        "fn main() {
    let servers: Vec[i32] = [3, 1, 2].to_vec();
    let mut free = PriorityQueue.new();
    for (i, w) in servers.iter().enumerate() {
        free.push((w, i));
    }
    let mut busy = PriorityQueue.new();
    busy.push((4, 9, 1));
    busy.push((5, 8, 2));
    while let Some((at, w, i)) = busy.peek().cloned() {
        if at > 4 {
            break;
        }
        busy.pop();
        free.push((w, i));
    }
    println(f\"{free.pop().unwrap()} {free.len()} {busy.len()}\");
}
",
        "(1, 1) 3 1\n",
    );
}

#[test]
fn a_written_ref_slot_or_a_non_copy_part_keeps_its_borrow() {
    refused(
        "written",
        "fn main() {
    let mut nums: Vec[i64] = [3, 1, 2].to_vec();
    let mut v: Vec[(ref i64, i64)] = Vec.new();
    for x in nums.iter() {
        v.push((x, 1));
    }
    nums.push(9);
    println(f\"{v.len()} {nums}\");
}
",
    );
    refused(
        "string",
        "fn main() {
    let mut names: Vec[String] = [\"a\".to_string(), \"b\".to_string()].to_vec();
    let mut v = Vec.new();
    for s in names.iter() {
        v.push((s, 1));
    }
    names.push(\"c\".to_string());
    println(f\"{v.len()} {names}\");
}
",
    );
}

/// The Rust a LeetCode solution writes, `for (i, &w) in ..enumerate()` into
/// a `BinaryHeap` of `Reverse` tuples, fixes to a program that runs.
#[test]
fn a_rust_heap_of_copied_tuples_fixes_to_a_program_that_runs() {
    let f = program(
        "rust",
        "use std::cmp::Reverse;
use std::collections::BinaryHeap;

fn main() {
    let servers: Vec<i32> = [3, 1, 2].to_vec();
    let mut free = BinaryHeap::new();
    let mut busy = BinaryHeap::new();
    for (i, &w) in servers.iter().enumerate() {
        free.push(Reverse((w, i)));
    }
    let Reverse((w0, i0)) = free.pop().unwrap();
    busy.push(Reverse((4i64, w0, i0)));
    while let Some(&Reverse((at, w, i))) = busy.peek() {
        if at > 4 {
            break;
        }
        busy.pop();
        free.push(Reverse((w, i)));
    }
    let Reverse((w, i)) = free.pop().unwrap();
    println(f\"{w} {i} {free.len()}\");
}
",
    );
    let (_, out) = karac(&["fix"], &f);
    assert!(out.contains("applied"), "{out}");
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}");
    let (ok, out) = karac(&["run", "--interp"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "1 1 2\n");
}
