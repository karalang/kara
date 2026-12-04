//! B-2026-12-04-59: the interpreter runs the hottest natives of katas that
//! time out under it in place, without looking them up by name:
//! `{int}.max`, `min`, `abs`, `count_ones` and `char.len_utf8` on scalar
//! operands, `Vec[T].len`, and `String.len` and the `chars()` cursor's
//! `char_at_byte` step. The answers are the general call's: a literal past
//! `i64::MAX` is read at the receiver's width, the ones are counted within
//! the width, an `abs` that overflows still stops the program, and a text
//! reached through references or a view reads as itself.

use std::process::Command;

fn interp(name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-scalar-natives-{name}-{}",
        std::process::id()
    ));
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
    out
}

#[test]
fn scalar_natives_answer_as_the_general_call() {
    let out = interp(
        "answers",
        r#"
fn main() {
    let xs: Vec[i64] = [3, -7, 12, 0, -1];
    let mut hi: i64 = i64.MIN;
    let mut lo: i64 = i64.MAX;
    let mut total: i64 = 0;
    for x in xs.iter() {
        hi = hi.max(*x);
        lo = lo.min(*x);
        total = total + x.abs() + x.count_ones();
    }
    println(f"{hi} {lo} {total}");
    let a: i32 = -5;
    let b: i32 = 4;
    println(f"{a.max(b)} {a.min(b)} {a.abs()} {a.count_ones()}");
    let u: u64 = 5;
    println(f"{u.max(18446744073709551615)} {u.min(18446744073709551615)} {u.count_ones()}");
    let m: u8 = 200;
    println(f"{m.max(7)} {m.count_ones()}");
    let mut n = 0;
    for c in "aé€😀".chars() {
        n = n + c.len_utf8();
    }
    println(f"{n}");
    let small: i8 = -128;
    let neg: i64 = -1;
    println(f"{neg.count_ones()} {small.count_ones()}");
}
"#,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "12 -7 153\n\
         4 -5 5 31\n\
         18446744073709551615 5 2\n\
         200 3\n\
         10\n\
         64 1\n"
    );
}

/// The `MIN` of a signed type has no magnitude in its width: the general
/// call reports the overflow, at the call.
#[test]
fn scalar_native_abs_of_min_still_overflows() {
    for (name, src) in [
        (
            "i8",
            "fn main() {\n    let small: i8 = -128;\n    let x = small.abs();\n    println(f\"{x}\");\n}\n",
        ),
        (
            "i64",
            "fn main() {\n    let v: i64 = i64.MIN;\n    println(f\"{v.abs()}\");\n}\n",
        ),
    ] {
        let out = interp(name, src);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(101), "{name}: {err}");
        assert!(err.contains("integer overflow"), "{name}: {err}");
        assert!(out.stdout.is_empty(), "{name}");
    }
}

#[test]
fn len_and_cursor_steps_answer_as_the_general_call() {
    let out = interp(
        "text",
        r#"
fn count(s: ref String) -> i64 {
    let mut n: i64 = 0;
    for c in s.chars() {
        n = n + c.len_utf8();
    }
    n
}

fn main() {
    let s = "añ€😀b".to_string();
    let r = ref s;
    println(f"{s.len()} {r.len()} {count(s)}");
    let view = s[1..6];
    let mut seen: Vec[char] = Vec.new();
    for c in view.chars() {
        seen.push(c);
    }
    println(f"{view.len()} {seen}");
    let grid: Vec[Vec[i64]] = [[1, 2, 3], [], [4]];
    let mut total: i64 = 0;
    for row in grid.iter() {
        total = total * 10 + row.len();
    }
    println(f"{grid.len()} {total}");
}
"#,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "11 11 11\n5 [ñ, €]\n3 301\n"
    );
}
