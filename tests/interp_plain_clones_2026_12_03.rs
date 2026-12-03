//! B-2026-12-03-71: the interpreter copies a run of plain (`Copy`) elements in
//! one pass. `Vec.filled`, `clone`, `resize`, `fill`, `extend_from_slice`
//! and a slice's `to_vec` asked the element type whether it was `Copy` once
//! per element, which made them the hottest path of katas that time out
//! under the interpreter. The copies must still be copies: changing one
//! leaves the other as it was, and an element that owns something is still
//! cloned one by one.

use std::process::Command;

fn interp(name: &str, src: &str) -> String {
    let dir =
        std::env::temp_dir().join(format!("karac-plain-clones-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// Plain elements: every copy is its own.
#[test]
fn a_plain_run_is_copied_whole() {
    let out = interp(
        "plain",
        r#"
fn main() {
    let mut grid: Vec[Vec[bool]] = Vec.filled(3, Vec.filled(4, false));
    grid[1][2] = true;
    println(f"{grid}");
    let a: Vec[i64] = Vec.filled(5, 7);
    let mut b = a.clone();
    b[0] = 1;
    println(f"{a} {b}");
    let mut c = a[1..4].to_vec();
    c[0] = 9;
    println(f"{a} {c}");
    let mut d: Vec[i64] = [1, 2, 3].to_vec();
    d.resize(6, 4);
    d.extend_from_slice([5, 6]);
    println(f"{d}");
    d.resize(2, 0);
    d.fill(8);
    println(f"{d}");
    let arr = [(1, 'x'), (2, 'y')];
    let mut copy = arr.clone();
    copy[0] = (3, 'z');
    println(f"{arr} {copy}");
}
"#,
    );
    assert_eq!(
        out,
        "[[false, false, false, false], [false, false, true, false], [false, false, false, false]]\n\
         [7, 7, 7, 7, 7] [1, 7, 7, 7, 7]\n\
         [7, 7, 7, 7, 7] [9, 7, 7]\n\
         [1, 2, 3, 4, 4, 4, 5, 6]\n\
         [8, 8]\n\
         [(1, x), (2, y)] [(3, z), (2, y)]\n"
    );
}

/// Elements that own something are still cloned one by one: each copy
/// has its own text, and dropping one leaves the others whole.
#[test]
fn an_owning_run_is_still_cloned_per_element() {
    let out = interp(
        "owning",
        r#"
fn main() {
    let mut words: Vec[String] = Vec.filled(3, "ab".to_string());
    words[0].push_str("c");
    println(f"{words}");
    let mut more = words.clone();
    more[1].push_str("d");
    println(f"{words} {more}");
    let mut part = words[1..3].to_vec();
    part[0].push_str("e");
    println(f"{words} {part}");
    words.resize(5, "z".to_string());
    words.fill("y".to_string());
    println(f"{words} {more} {part}");
}
"#,
    );
    assert_eq!(
        out,
        "[abc, ab, ab]\n\
         [abc, ab, ab] [abc, abd, ab]\n\
         [abc, ab, ab] [abe, ab]\n\
         [y, y, y, y, y] [abc, abd, ab] [abe, ab]\n"
    );
}
