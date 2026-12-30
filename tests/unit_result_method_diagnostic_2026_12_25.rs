//! B-2026-12-25-7: unit, wrong-arity generic method and module call diagnostics.
use std::process::Command;

fn check(tag: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!("karac-unit-method-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, src).expect("write");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&file)
        .output()
        .expect("karac check");
    let _ = std::fs::remove_dir_all(dir);
    out
}

#[test]
fn unit_method_calls_are_diagnosed_before_lowering() {
    for (i, src) in [
        "fn main() { let mut nums = [3, 1, 2]; println(nums.sort().len()); }",
        "fn main() { let mut nums = [3, 1, 2]; let s = nums.sort(); println(s.len()); }",
        "fn noop() {} fn main() { println(noop().len()); }",
        "fn main() { println(\"a\").len(); }",
        "fn main() { ().len(); }",
    ]
    .iter()
    .enumerate()
    {
        let out = check(&format!("bad-{i}"), src);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(
            msg.contains("E0236") && msg.contains("no method 'len' on type '()'"),
            "{src}: {msg}"
        );
        assert!(!msg.contains("E0516"), "{src}: {msg}");
    }
}

#[test]
fn unit_statements_and_method_calls_on_values_still_work() {
    for (i, src) in [
        "fn main() { let mut nums = [3, 1, 2]; nums.sort(); println(nums.len()); }",
        "fn noop() {} fn main() { noop(); let u = (); let _ = u; }",
        "fn main() { let v = [1, 2]; println(v.len()); let _ = v.iter().max().cloned(); }",
    ]
    .iter()
    .enumerate()
    {
        let out = check(&format!("good-{i}"), src);
        assert!(
            out.status.success(),
            "{src}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn wrong_arity_generic_method_does_not_fabricate_an_adaptor_type() {
    for (i, src) in [
        "fn main() { let a = [1,2]; let b = [3,4]; let c = [5,6]; let v: Vec[i64] = a.iter().zip(b.iter(), c.iter()).map(|(x,y,z)| x+y+z).collect(); println(v); }",
        "fn main() { let a = [1,2]; let v: Vec[i64] = a.iter().zip().map(|(x,y)| x+y).collect(); println(v); }",
    ].iter().enumerate() {
        let out = check(&format!("arity-{i}"), src);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(msg.contains("E0202") && msg.contains("method 'zip' expects 1 argument(s)"), "{src}: {msg}");
        assert_eq!(msg.lines().filter(|line| line.starts_with("error[")).count(), 1, "{src}: {msg}");
    }

    // We still diagnose an independent error in an actual argument.
    let src = "fn main() { let a = [1,2]; let b=[3,4]; let v: Vec[i64] = a.iter().zip(b.iter(), true + 1).map(|(x,y,z)| x+y+z).collect(); println(v); }";
    let out = check("arity-independent", src);
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(msg.contains("E0202") && msg.contains("E0208"), "{msg}");
    assert_eq!(
        msg.lines()
            .filter(|line| line.starts_with("error["))
            .count(),
        2,
        "{msg}"
    );

    let src = "fn main() { let a = [1,2]; let b = [3,4]; let v: Vec[i64] = a.iter().zip(b.iter()).map(|(x,y)| x+y).collect(); println(v); }";
    let out = check("good-zip", src);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn resolved_module_call_is_not_callable_before_lowering() {
    for (i, src) in [
        "fn main() { fs(1); }",
        "fn main() { let dfs = |n: i64| { if n == 0 { 0 } else { fs(n - 1) } }; println(dfs(3)); }",
    ]
    .iter()
    .enumerate()
    {
        let out = check(&format!("module-call-{i}"), src);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(
            msg.contains("E0206") && msg.contains("module 'fs' is not callable"),
            "{src}: {msg}"
        );
        assert!(!msg.contains("E0516"), "{src}: {msg}");
        assert_eq!(
            msg.lines()
                .filter(|line| line.starts_with("error["))
                .count(),
            1,
            "{src}: {msg}"
        );
    }

    for (i, src) in [
        "fn main() { let fs = |n: i64| n + 1; println(fs(3)); }",
        "fn main() { println(process.id()); }",
    ]
    .iter()
    .enumerate()
    {
        let out = check(&format!("module-call-good-{i}"), src);
        assert!(
            out.status.success(),
            "{src}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
