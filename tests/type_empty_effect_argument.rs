//! B-2026-12-05-9: `with ()` was refused as a type's effect argument, so
//! `Pool[T, E, with ()]` did not parse and a pool whose factory performs
//! nothing could not say so, where a function type spells the empty set
//! `with ()`.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn write(name: &str, src: &str) -> String {
    let path = std::env::temp_dir().join(format!("karac-{name}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path.to_str().unwrap().to_string()
}

const HOST: &str = "import std.pool.{Pool};
import std.time.{Duration};
pub fn host(p: ref Pool[i64, String, with ()]) -> i64 with suspends {
    match p.acquire(Duration.ms(100)) { Ok(c) => c.val, Err(_) => 0 }
}
";

#[test]
fn a_pool_with_a_quiet_factory_fits_the_empty_set() {
    let path = write(
        "type-empty-effect-arg-fits",
        &format!(
            "{HOST}fn main() {{
    let p = Pool.new(|| Ok(7), 1, 4);
    println(f\"{{host(p)}}\");
}}
"
        ),
    );
    let check = karac(&["check", &path]);
    assert!(
        check.status.success(),
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    // The spelled empty set survives formatting.
    let fmt = karac(&["fmt", &path]);
    assert!(fmt.status.success());
    assert!(
        String::from_utf8_lossy(&fmt.stdout).contains("Pool[i64, String, with ()]"),
        "{}",
        String::from_utf8_lossy(&fmt.stdout)
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_pool_with_a_printing_factory_does_not_fit_the_empty_set() {
    let path = write(
        "type-empty-effect-arg-refused",
        &format!(
            "{HOST}fn main() {{
    let p = Pool.new(|| {{ println(\"made\"); Ok(7) }}, 1, 4);
    println(f\"{{host(p)}}\");
}}
"
        ),
    );
    let check = karac(&["check", &path]);
    let out = String::from_utf8_lossy(&check.stdout).to_string()
        + &String::from_utf8_lossy(&check.stderr);
    assert!(!check.status.success(), "{out}");
    assert!(
        out.contains(
            "holds a function value with effect writes(Stdout), not declared in `Pool[.., with ()]`"
        ),
        "{out}"
    );
    let _ = std::fs::remove_file(&path);
}
